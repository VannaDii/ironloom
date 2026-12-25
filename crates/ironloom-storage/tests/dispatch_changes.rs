use ironloom_core::{
    ActorId, AssignmentId, CommandId, Counter, CredentialId, HostId, InstallationId, NodeId,
    OperatorId, ProjectId,
};
use ironloom_storage::factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData};
use ironloom_storage::postgres::{
    Batch, DatabaseError, Operation, Store,
    changes::{Change, ChangeCursor, ChangeScope, LeaseTransition},
    dispatch::DispatchLease,
};
use ironloom_test_support::TestDatabase;
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;

const LIVE: Duration = Duration::from_secs(30);
/// For a lease that has to end while a transaction holds its row, so that no other statement can end
/// it: long enough for the steps before that on a busy machine.
const ENDS_WHILE_HELD: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(10);

/// Runs an operation until PostgreSQL reports that it waits for a lock.
async fn until_blocked<T>(pool: &sqlx::PgPool, operation: &mut (impl Future<Output = T> + Unpin)) {
    let blocked = async {
        while !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND cardinality(pg_blocking_pids(pid))>0)")
            .fetch_one(pool)
            .await
            .unwrap()
        {
            tokio::time::sleep(POLL).await;
        }
    };
    tokio::select! {
        _ = operation => panic!("the operation ended without waiting"),
        blocked = tokio::time::timeout(LIVE, blocked) => blocked.expect("the operation should wait"),
    }
}
/// Ends a lease now and returns it with its new deadline.
async fn expire(pool: &sqlx::PgPool, claim: &DispatchLease) -> DispatchLease {
    let deadline: String = sqlx::query_scalar("UPDATE ironloom.dispatch SET lease_expires_at=clock_timestamp()-interval '1 second' WHERE assignment_id=$1 AND state='claimed' RETURNING floor(extract(epoch from lease_expires_at)*1000)::text")
        .bind(claim.assignment_id.as_str())
        .fetch_one(pool)
        .await
        .unwrap();
    let mut expired = claim.clone();
    expired.expires_at_ms = Counter::new(deadline.parse().unwrap());
    expired
}

async fn batch(store: &Store, operator: &OperatorId) -> Box<Batch> {
    let command = CommandId::new(uuid::Uuid::new_v4().to_string()).unwrap();
    match store
        .begin(
            operator,
            &command,
            &json!({}),
            &ActorId::new(command.as_str()).unwrap(),
        )
        .await
        .unwrap()
    {
        Operation::Write(batch) => batch,
        Operation::Replay(_) => panic!("fresh fixture command"),
    }
}
fn cursor(scope: ChangeScope) -> ChangeCursor {
    ChangeCursor { scope, sequence: 0 }
}
async fn events(store: &Store, assignment: &AssignmentId) -> Vec<Change> {
    store
        .changes(&cursor(ChangeScope::Assignment(assignment.clone())), 100)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.change)
        .collect()
}
async fn enqueue(
    store: &Store,
    operator: &OperatorId,
    assignment: &AssignmentId,
    project: &ProjectId,
    node: &NodeId,
) {
    let mut owning = batch(store, operator).await;
    owning
        .enqueue_dispatch(
            assignment,
            project,
            node,
            &json!({"fixture":"original job"}),
        )
        .await
        .unwrap();
    let changes = owning.dispatch_changes(assignment).await.unwrap();
    owning.append_changes(&changes).await.unwrap();
    owning.commit(&json!({})).await.unwrap();
}
async fn after_deadline(pool: &sqlx::PgPool, claim: &DispatchLease) {
    let now: String =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp())*1000)::text")
            .fetch_one(pool)
            .await
            .unwrap();
    let remaining = claim
        .expires_at_ms
        .get()
        .saturating_sub(now.parse::<u64>().unwrap());
    tokio::time::sleep(Duration::from_millis(remaining + 10)).await;
}
async fn release(store: &Store, operator: &OperatorId, claim: &DispatchLease) -> DispatchLease {
    let mut owning = batch(store, operator).await;
    owning
        .set_dispatch_control(&claim.assignment_id, &claim.project_id, true, false)
        .await
        .unwrap();
    let released = owning.yield_suspended_claim(claim).await.unwrap();
    let mut changes = owning.dispatch_changes(&claim.assignment_id).await.unwrap();
    changes.push(released.change(LeaseTransition::Released));
    owning.append_changes(&changes).await.unwrap();
    owning.require_released_claim(&released).await.unwrap();
    owning.commit(&json!({})).await.unwrap();
    released
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn dispatch_writes_deadlines_controls_and_expiry_publish_atomically() {
    let database = TestDatabase::create().await;
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(database.options())
        .await
        .unwrap();
    let store = Store::from_pool(pool.clone());
    store
        .initialize(&ActorId::new("installation").unwrap(), b"fixture-bootstrap")
        .await
        .unwrap();
    let operator = OperatorId::new("human").unwrap();
    store
        .register_local(&operator, "human", "fixture-password-hash")
        .await
        .unwrap();
    let project = ProjectId::new("project").unwrap();
    let node = NodeId::new("node").unwrap();
    store
        .enroll_node(
            NodeEnrollment::new(NodeEnrollmentData {
                installation_id: InstallationId::new("installation").unwrap(),
                node_id: node.clone(),
                host_id: HostId::new("host").unwrap(),
                approved_by: operator.clone(),
                public_key: ActorId::new("key").unwrap(),
                key_access_ref: CredentialId::new("key-ref").unwrap(),
                protocol_revision: Counter::new(1),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let mut setup = batch(&store, &operator).await;
    setup
        .create_project(&project, "Project", None)
        .await
        .unwrap();
    setup.commit(&json!({})).await.unwrap();

    let assignment = AssignmentId::new("first").unwrap();
    let mut owning = batch(&store, &operator).await;
    owning
        .enqueue_dispatch(&assignment, &project, &node, &json!({}))
        .await
        .unwrap();
    let changes = owning.dispatch_changes(&assignment).await.unwrap();
    owning.append_changes(&changes).await.unwrap();
    assert!(events(&store, &assignment).await.is_empty());
    assert!(
        store
            .claim_next(&node, &ActorId::new("before-commit").unwrap(), LIVE)
            .await
            .unwrap()
            .is_none()
    );
    drop(owning);
    assert!(events(&store, &assignment).await.is_empty());
    enqueue(&store, &operator, &assignment, &project, &node).await;
    assert_eq!(
        events(&store, &assignment).await,
        vec![Change::StateChanged {}]
    );
    let node_count = store
        .changes(&cursor(ChangeScope::Node(node.clone())), 100)
        .await
        .unwrap()
        .len();
    assert_eq!(node_count, 1, "rolled-back enqueue notifies neither scope");
    let instance_a = ActorId::new("a").unwrap();
    let instance_b = ActorId::new("b").unwrap();
    let (a, b) = tokio::join!(
        store.claim_next(&node, &instance_a, LIVE),
        store.claim_next(&node, &instance_b, LIVE)
    );
    let claim = match (a.unwrap(), b.unwrap()) {
        (Some(claim), None) | (None, Some(claim)) => claim,
        _ => panic!("exactly one claimant"),
    };
    let initial = events(&store, &assignment).await;
    assert_eq!(initial[1], claim.change(LeaseTransition::Claimed).change);
    let count_before_renewal = store
        .changes(&cursor(ChangeScope::Node(node.clone())), 100)
        .await
        .unwrap()
        .len();
    let renewed = store.renew_claim(&claim, LIVE).await.unwrap();
    assert_eq!(
        events(&store, &assignment).await.last(),
        Some(&renewed.change(LeaseTransition::Renewed).change)
    );
    assert_eq!(
        store
            .changes(&cursor(ChangeScope::Node(node.clone())), 100)
            .await
            .unwrap()
            .len(),
        count_before_renewal,
        "renewal does not wake queue/status consumers"
    );
    assert!(
        !store.expire_claim(&claim).await.unwrap(),
        "old deadline cannot expire a renewed claim"
    );
    let released = release(&store, &operator, &claim).await;
    assert_eq!(
        released.expires_at_ms, renewed.expires_at_ms,
        "release uses actual renewed DB deadline, not old caller snapshot"
    );
    assert_eq!(
        events(&store, &assignment).await.last(),
        Some(&renewed.change(LeaseTransition::Released).change)
    );
    assert!(!store.expire_claim(&renewed).await.unwrap());
    let mut resume = batch(&store, &operator).await;
    assert!(
        resume
            .set_dispatch_control(&assignment, &project, false, false)
            .await
            .unwrap()
    );
    let changes = resume.dispatch_changes(&assignment).await.unwrap();
    resume.append_changes(&changes).await.unwrap();
    resume.commit(&json!({})).await.unwrap();
    let replacement = store
        .claim_next(&node, &instance_b, LIVE)
        .await
        .unwrap()
        .unwrap();
    assert!(replacement.fence.get() > claim.fence.get());
    assert!(
        !store.expire_claim(&claim).await.unwrap(),
        "replaced fence cannot expire"
    );
    let mut finished = batch(&store, &operator).await;
    let actual = finished.finish_claim(&replacement).await.unwrap();
    let mut changes = finished.dispatch_changes(&assignment).await.unwrap();
    changes.push(actual.change(LeaseTransition::Released));
    finished.append_changes(&changes).await.unwrap();
    finished.require_released_claim(&actual).await.unwrap();
    finished.commit(&json!({"terminal":true})).await.unwrap();
    assert_eq!(
        events(&store, &assignment).await.last(),
        Some(&actual.change(LeaseTransition::Released).change)
    );
    assert!(
        store
            .claim_next(&node, &instance_a, LIVE)
            .await
            .unwrap()
            .is_none()
    );

    // A real unresolved mutation survives exact deadline expiry. No claim is released or stolen.
    let blocked = AssignmentId::new("effects-still-owned").unwrap();
    enqueue(&store, &operator, &blocked, &project, &node).await;
    let short = store
        .claim_next(&node, &instance_a, LIVE)
        .await
        .unwrap()
        .unwrap();
    let mutation = ActorId::new("pending-original-effect").unwrap();
    let mut pending = batch(&store, &operator).await;
    assert!(
        pending
            .prepare_mutation(
                &short,
                &mutation,
                &ActorId::new("file-write").unwrap(),
                &json!({})
            )
            .await
            .unwrap()
    );
    pending.commit(&json!({})).await.unwrap();
    assert!(
        !store.expire_claim(&short).await.unwrap(),
        "a future deadline cannot expire"
    );
    let short = expire(&pool, &short).await;
    assert!(store.expire_claim(&short).await.unwrap());
    let expired = events(&store, &blocked).await;
    assert_eq!(
        expired.last(),
        Some(&short.change(LeaseTransition::Expired).change)
    );
    assert!(!store.expire_claim(&short).await.unwrap());
    assert_eq!(
        events(&store, &blocked).await,
        expired,
        "duplicate expiry produces no extra event"
    );
    let retained: bool = sqlx::query_scalar(
        "SELECT state='pending' FROM ironloom.external_mutations WHERE mutation_id=$1",
    )
    .bind(mutation.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(retained);
    assert!(
        store
            .claim_next(&node, &instance_b, LIVE)
            .await
            .unwrap()
            .is_none()
    );
    let mut recovery = batch(&store, &operator).await;
    assert!(matches!(
        recovery.reconcile_claim(&short, true).await,
        Err(DatabaseError::Conflict)
    ));
    drop(recovery);

    // A feed-head wait cannot commit a claim that expires during that newly introduced wait.
    let held = AssignmentId::new("held-admission").unwrap();
    enqueue(&store, &operator, &held, &project, &node).await;
    let held_scope = serde_json::to_string(&ChangeScope::Assignment(held.clone())).unwrap();
    let before = events(&store, &held).await;
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
        .bind(&held_scope)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let admitting = store.claim_next(&node, &instance_a, Duration::from_millis(120));
    tokio::pin!(admitting);
    until_blocked(&pool, &mut admitting).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    blocker.commit().await.unwrap();
    assert!(matches!(admitting.await, Err(DatabaseError::Conflict)));
    assert_eq!(events(&store, &held).await, before);
    let still_queued: bool = sqlx::query_scalar("SELECT state='queued' AND claim_node_id IS NULL AND fence=0 FROM ironloom.dispatch WHERE assignment_id=$1").bind(held.as_str()).fetch_one(&pool).await.unwrap();
    assert!(
        still_queued,
        "state, fence and notification rolled back together"
    );
    // The refused claim's rollback reaches PostgreSQL shortly after its error. Until then a new
    // claim skips the row, so wait for its lock.
    sqlx::query("SELECT 1 FROM ironloom.dispatch WHERE assignment_id=$1 FOR UPDATE")
        .bind(held.as_str())
        .execute(&pool)
        .await
        .unwrap();
    let original = store
        .claim_next(&node, &instance_a, ENDS_WHILE_HELD)
        .await
        .unwrap()
        .unwrap();
    let before = events(&store, &held).await;
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
        .bind(&held_scope)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let renewing = store.renew_claim(&original, LIVE);
    tokio::pin!(renewing);
    until_blocked(&pool, &mut renewing).await;
    after_deadline(&pool, &original).await;
    blocker.commit().await.unwrap();
    assert!(matches!(renewing.await, Err(DatabaseError::Conflict)));
    assert_eq!(
        events(&store, &held).await,
        before,
        "blocked renewal cannot revive elapsed original ownership"
    );
    assert!(store.expire_claim(&original).await.unwrap());
    let mut reconciled = batch(&store, &operator).await;
    let released = reconciled.reconcile_claim(&original, true).await.unwrap();
    let mut changes = reconciled.dispatch_changes(&held).await.unwrap();
    changes.push(released.change(LeaseTransition::Released));
    reconciled.append_changes(&changes).await.unwrap();
    reconciled
        .commit(&json!({"reconciled":true}))
        .await
        .unwrap();
    let live = store
        .claim_next(&node, &instance_b, LIVE)
        .await
        .unwrap()
        .unwrap();
    assert!(live.fence.get() > original.fence.get());

    // The same wait with an unexpired owner succeeds, using the actual current deadline.
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
        .bind(&held_scope)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let renewing = store.renew_claim(&live, LIVE);
    tokio::pin!(renewing);
    until_blocked(&pool, &mut renewing).await;
    blocker.commit().await.unwrap();
    let latest = renewing.await.unwrap();
    assert_eq!(
        events(&store, &held).await.last(),
        Some(&latest.change(LeaseTransition::Renewed).change)
    );

    // Owning control commits append before the existing session and released-owner checks.
    for (name, lease, session_seconds, succeeds) in [
        ("expired-control-owner", ENDS_WHILE_HELD, 30, false),
        ("expired-controller-session", LIVE, 1, false),
        ("live-control", LIVE, 30, true),
    ] {
        let controlled = AssignmentId::new(name).unwrap();
        let session = ActorId::new(format!("session-{name}")).unwrap();
        store
            .save_session(
                &session,
                &operator,
                name.as_bytes(),
                b"fixture-csrf",
                "local",
                session_seconds,
            )
            .await
            .unwrap();
        enqueue(&store, &operator, &controlled, &project, &node).await;
        let owner = store
            .claim_next(&node, &instance_a, lease)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(owner.assignment_id, controlled);
        let before = events(&store, &controlled).await;
        let scope = serde_json::to_string(&ChangeScope::Assignment(controlled.clone())).unwrap();
        let mut blocker = pool.begin().await.unwrap();
        sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
            .bind(&scope)
            .execute(&mut *blocker)
            .await
            .unwrap();
        let control = async {
            let mut owning = batch(&store, &operator).await;
            owning
                .set_dispatch_control(&controlled, &project, true, false)
                .await?;
            let released = owning.yield_suspended_claim(&owner).await?;
            let mut changes = owning.dispatch_changes(&controlled).await?;
            changes.push(released.change(LeaseTransition::Released));
            owning.append_changes(&changes).await?;
            if !owning.session_active_for(&session, &operator).await? {
                return Err(DatabaseError::Conflict);
            }
            owning.require_released_claim(&released).await?;
            owning.commit(&json!({"paused":true})).await
        };
        tokio::pin!(control);
        until_blocked(&pool, &mut control).await;
        if lease == ENDS_WHILE_HELD {
            after_deadline(&pool, &owner).await;
        }
        if session_seconds == 1 {
            tokio::time::sleep(Duration::from_millis(1100)).await;
        }
        blocker.commit().await.unwrap();
        let result = control.await;
        assert_eq!(result.is_ok(), succeeds, "{name}");
        let after = events(&store, &controlled).await;
        if succeeds {
            assert_eq!(after.len(), before.len() + 2);
            assert_eq!(
                after.last(),
                Some(&owner.change(LeaseTransition::Released).change)
            );
        } else {
            assert_eq!(
                after, before,
                "denied control rolls back both state and events"
            );
            let unchanged: bool = sqlx::query_scalar("SELECT state='claimed' AND NOT suspended FROM ironloom.dispatch WHERE assignment_id=$1").bind(controlled.as_str()).fetch_one(&pool).await.unwrap();
            assert!(unchanged);
        }
    }

    store.close().await;
    pool.close().await;
}
