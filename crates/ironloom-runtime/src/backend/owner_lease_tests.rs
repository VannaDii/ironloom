use super::*;
use ironloom_storage::factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData};
use sqlx::{ConnectOptions, postgres::PgPoolOptions};
use std::str::FromStr;

struct Fixture {
    store: Store,
    pool: sqlx::PgPool,
    admin: sqlx::PgPool,
    name: String,
    operator: OperatorId,
    claim: DispatchLease,
}
impl Fixture {
    async fn open() -> Self {
        let options = sqlx::postgres::PgConnectOptions::from_str(
            &std::env::var("IRONLOOM_TEST_DATABASE_URL")
                .expect("explicit disposable fixture server"),
        )
        .unwrap()
        .disable_statement_logging();
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .unwrap();
        let name = format!("ironloom_owner_lease_{}", uuid::Uuid::new_v4().simple());
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .connect_with(options.database(&name))
            .await
            .unwrap();
        let store = Store::from_pool(pool.clone());
        store
            .initialize(&actor("installation").unwrap(), b"fixture-bootstrap")
            .await
            .unwrap();
        let operator = OperatorId::new("owner").unwrap();
        store
            .register_local(&operator, "owner", "fixture-password-hash")
            .await
            .unwrap();
        let node = NodeId::new("node").unwrap();
        store
            .enroll_node(
                NodeEnrollment::new(NodeEnrollmentData {
                    installation_id: InstallationId::new("installation").unwrap(),
                    node_id: node.clone(),
                    host_id: HostId::new("host").unwrap(),
                    approved_by: operator.clone(),
                    public_key: actor("key").unwrap(),
                    key_access_ref: CredentialId::new("key-ref").unwrap(),
                    protocol_revision: Counter::new(1),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let mut batch = Self::write(&store, &operator).await;
        let project = ProjectId::new("project").unwrap();
        batch
            .create_project(&project, "Project", None)
            .await
            .unwrap();
        let assignment = AssignmentId::new("assignment").unwrap();
        batch
            .enqueue_dispatch(&assignment, &project, &node, &serde_json::json!({}))
            .await
            .unwrap();
        let changes = batch.dispatch_changes(&assignment).await.unwrap();
        batch.append_changes(&changes).await.unwrap();
        batch.commit(&serde_json::json!({})).await.unwrap();
        // An existing short claim is deliberately retained: manager admission must first prove
        // its canonical duration, rather than inherit a claim that misses the required margin.
        let claim = store
            .claim_next(&node, &actor("instance").unwrap(), Duration::from_secs(12))
            .await
            .unwrap()
            .unwrap();
        Self {
            store,
            pool,
            admin,
            name,
            operator,
            claim,
        }
    }
    async fn write(store: &Store, operator: &OperatorId) -> Box<Batch> {
        let id = actor(&uuid::Uuid::new_v4().to_string()).unwrap();
        match store
            .begin(
                operator,
                &CommandId::new(id.as_str()).unwrap(),
                &serde_json::json!({}),
                &id,
            )
            .await
            .unwrap()
        {
            Operation::Write(batch) => batch,
            Operation::Replay(_) => panic!("fresh fixture operation"),
        }
    }
    async fn renewals(&self) -> Vec<StateChange> {
        self.store
            .changes(
                &ironloom_storage::postgres::changes::ChangeCursor {
                    scope: ChangeScope::Assignment(self.claim.assignment_id.clone()),
                    sequence: 0,
                },
                100,
            )
            .await
            .unwrap()
            .into_iter()
            .filter(|event| {
                matches!(
                    event.change,
                    Change::LeaseChanged {
                        transition: LeaseTransition::Renewed,
                        ..
                    }
                )
            })
            .collect()
    }
    async fn close(self) {
        self.store.close().await;
        self.pool.close().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {}", self.name)))
            .execute(&self.admin)
            .await
            .unwrap();
        self.admin.close().await;
    }
}
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; no model or native process execution"]
async fn actual_siblings_share_one_owner_and_finish_without_releasing_another_participant() {
    let fixture = Fixture::open().await;
    let registry = OwnerLeases::default();
    let first = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let second = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&first.owner, &second.owner));
    assert_eq!(
        fixture.renewals().await.len(),
        1,
        "one startup renewal across both actual participants"
    );
    let current = fixture.store.observe_claim(&fixture.claim).await.unwrap();
    assert!(current.claim.expires_at_ms.get() > fixture.claim.expires_at_ms.get() + 60_000);
    let inert = first.watch();
    first.finish().await;
    second.require_active().unwrap();
    assert_eq!(second.owner.users.load(Ordering::Acquire), 1);
    second.finish().await;
    assert!(inert.require_active().is_err());
    assert_eq!(fixture.renewals().await.len(), 1);
    assert!(
        fixture.store.observe_claim(&fixture.claim).await.is_ok(),
        "participant finish cannot fabricate assignment completion/release"
    );
    drop(inert);
    fixture.close().await;
}
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual known 45-second renewal deadline"]
async fn owned_result_wait_renews_once_while_sibling_and_caller_handles_end() {
    let fixture = Fixture::open().await;
    let registry = OwnerLeases::default();
    let first = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let second = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let cursor = first.owner.deadline.borrow().observation.cursor().clone();
    let mut changes = fixture.store.subscribe_changes(cursor).await.unwrap();
    first.finish().await;
    sqlx::raw_sql("CREATE FUNCTION ironloom.hold_owner_result() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_advisory_xact_lock(77123); RETURN NEW; END $$; CREATE TRIGGER hold_owner_result BEFORE UPDATE OF receipt ON ironloom.commands FOR EACH ROW EXECUTE FUNCTION ironloom.hold_owner_result()")
        .execute(&fixture.pool).await.unwrap();
    let result = Fixture::write(&fixture.store, &fixture.operator).await;
    let mut blocker = fixture.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(77123)")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let (started, writing) = tokio::sync::oneshot::channel();
    let (completed, done) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        // The real receipt UPDATE blocks in the owning disposable DB. Dropping this viewer
        // does not end the task's lease participation or let the write block renewal.
        let _ = started.send(());
        result
            .commit(&serde_json::json!({"completed":true}))
            .await
            .unwrap();
        second.require_active().unwrap();
        second.finish().await;
        let _ = completed.send(());
    });
    drop(task);
    writing.await.unwrap();
    // One observation proves the barrier holds only the result write, not dispatch renewal.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event='advisory' AND query LIKE 'UPDATE ironloom.commands SET receipt%')").fetch_one(&fixture.pool).await.unwrap();
    assert!(
        blocked,
        "actual result persistence must be held before the renewal deadline"
    );
    let event = tokio::time::timeout(OWNER_TTL, async {
        loop {
            match changes.next().await.unwrap() {
                ChangeDelivery::Change(event)
                    if matches!(
                        event.change,
                        Change::LeaseChanged {
                            transition: LeaseTransition::Renewed,
                            ..
                        }
                    ) =>
                {
                    break event;
                }
                ChangeDelivery::Change(_) => {}
                ChangeDelivery::ResyncRequired(_) => panic!("unexpected lag"),
            }
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(event.change,Change::LeaseChanged {claim,transition:LeaseTransition::Renewed} if claim.fence==fixture.claim.fence)
    );
    assert_eq!(
        fixture.renewals().await.len(),
        2,
        "exactly one deadline renewal, no child duplicate writes"
    );
    blocker.rollback().await.unwrap();
    done.await.unwrap();
    drop(changes);
    fixture.close().await;
}
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual known 60-second confirmation cutoff"]
async fn blocked_renewal_latches_loss_before_expiry_and_late_unblock_cannot_revive_or_release() {
    let fixture = Fixture::open().await;
    let registry = OwnerLeases::default();
    let participant = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let watch = participant.watch();
    let original = participant.owner.deadline.borrow().clone();
    let mut held = Fixture::write(&fixture.store, &fixture.operator).await;
    held.require_claim(&fixture.claim).await.unwrap();
    tokio::time::timeout(OWNER_TTL, watch.lost()).await.unwrap();
    assert!(Instant::now() >= original.cutoff());
    assert!(
        Instant::now() < original.expires,
        "loss must precede actual lease expiry by the confirmed margin"
    );
    assert!(watch.require_active().is_err());
    assert_eq!(
        fixture.renewals().await.len(),
        1,
        "blocked renewal never commits a false confirmation"
    );
    drop(held);
    participant.finish().await;
    assert!(
        registry
            .acquire(&fixture.store, &fixture.claim)
            .await
            .is_err()
    );
    assert!(watch.require_active().is_err());
    assert!(
        fixture.store.observe_claim(&fixture.claim).await.is_err(),
        "original uncertainty is fenced for reconciliation"
    );
    drop(watch);
    fixture.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; exact original fence ownership"]
async fn stale_participant_cannot_renew_or_release_a_reconciled_new_owner() {
    let fixture = Fixture::open().await;
    let registry = OwnerLeases::default();
    let old = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let inert = old.watch();
    fixture.store.uncertain_claim(&fixture.claim).await.unwrap();
    let mut batch = Fixture::write(&fixture.store, &fixture.operator).await;
    let released = batch.reconcile_claim(&fixture.claim, true).await.unwrap();
    batch
        .append_changes(&[released.change(LeaseTransition::Released)])
        .await
        .unwrap();
    batch
        .commit(&serde_json::json!({"reconciled":true}))
        .await
        .unwrap();
    let next = fixture
        .store
        .claim_next(
            &fixture.claim.node_id,
            &actor("next-instance").unwrap(),
            OWNER_TTL,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(next.fence > fixture.claim.fence);
    tokio::time::timeout(Duration::from_secs(5), inert.lost())
        .await
        .unwrap();
    old.finish().await;
    assert!(
        fixture
            .store
            .renew_claim(&fixture.claim, OWNER_TTL)
            .await
            .is_err()
    );
    let current = fixture.store.observe_claim(&next).await.unwrap();
    assert_eq!(current.claim.instance, next.instance);
    assert_eq!(current.claim.fence, next.fence);
    assert_eq!(current.claim.expires_at_ms, next.expires_at_ms);
    drop(inert);
    fixture.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual task participation loss"]
async fn lost_actual_participant_stops_siblings_but_not_a_dropped_caller_handle() {
    let fixture = Fixture::open().await;
    let registry = OwnerLeases::default();
    let first = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let second = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let watch = second.watch();
    drop(first);
    tokio::time::timeout(Duration::from_secs(5), watch.lost())
        .await
        .unwrap();
    assert!(second.require_active().is_err());
    second.finish().await;
    assert!(fixture.store.observe_claim(&fixture.claim).await.is_err());
    assert_eq!(fixture.renewals().await.len(), 1);
    drop(watch);
    fixture.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18 via IRONLOOM_TEST_DATABASE_URL"]
async fn observer_uses_common_runner_deadline_facts_and_latches_loss_without_dispatch_revival() {
    use ironloom_storage::postgres::resource_observers::ObserverBinding;
    let fixture = Fixture::open().await;
    let binding = ObserverBinding {
        node_id: fixture.claim.node_id.clone(),
        instance: actor("observer-instance").unwrap(),
        configuration: actor("scripted-observer-config").unwrap(),
        target: ironloom_storage::postgres::resource_observers::ObserverTarget::Mapped {
            pools: vec![DeviceId::new("pool").unwrap()],
        },
    };
    let original = fixture
        .store
        .claim_resource_observer(
            &HostId::new("host").unwrap(),
            &binding,
            Duration::from_secs(12),
        )
        .await
        .unwrap()
        .claim;
    let manager = OwnerLeases::default();
    let first = manager
        .acquire_observer(&fixture.store, &original)
        .await
        .unwrap();
    let second = manager
        .acquire_observer(&fixture.store, &original)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&first.owner, &second.owner));
    assert!(first.owner.deadline.borrow().expires - Instant::now() > RENEW_BEFORE);
    let mut updated = first.owner.deadline.subscribe();
    let renewed = fixture
        .store
        .renew_resource_observer(&original, OWNER_TTL)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if updated.borrow_and_update().observation.cursor().sequence >= renewed.cursor.sequence
            {
                break;
            }
            updated.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    first.require_active().unwrap();
    fixture
        .store
        .release_resource_observer(&original)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), first.lost())
        .await
        .unwrap();
    assert!(second.require_active().is_err());
    assert!(
        manager
            .acquire_observer(&fixture.store, &original)
            .await
            .is_err()
    );
    let fresh = fixture
        .store
        .claim_resource_observer(&original.host_id, &binding, OWNER_TTL)
        .await
        .unwrap()
        .claim;
    assert!(fresh.fence > original.fence);
    assert!(
        second.require_active().is_err(),
        "new host fence cannot revive an old participant"
    );
    let replacement = manager
        .acquire_observer(&fixture.store, &fresh)
        .await
        .unwrap();
    replacement.require_active().unwrap();
    replacement.finish().await;
    first.finish().await;
    second.finish().await;
    assert!(
        fixture.store.observe_claim(&fixture.claim).await.is_ok(),
        "observer loss is not assignment uncertainty or physical allocation release"
    );
    fixture.close().await;
}
