use ironloom_core::{
    ActorId, AssignmentId, CommandId, ConversationId, Counter, CredentialId, DeviceId, HostId,
    InstallationId, NodeId, OperatorId, ProjectId,
};
use ironloom_storage::factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData};
use ironloom_storage::postgres::changes::CHANGE_PAGE_LIMIT;
use ironloom_storage::postgres::{
    DatabaseError, Operation, Store,
    changes::{Change, ChangeCursor, ChangeDelivery, ChangeInput, ChangeScope},
};
use ironloom_test_support::TestDatabase;
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(10);
fn input(scope: &ChangeScope) -> ChangeInput {
    ChangeInput {
        scope: scope.clone(),
        change: Change::StateChanged {},
    }
}
fn cursor(scope: &ChangeScope) -> ChangeCursor {
    ChangeCursor {
        scope: scope.clone(),
        sequence: 0,
    }
}
async fn batch(store: &Store, operator: &OperatorId) -> Box<ironloom_storage::postgres::Batch> {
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
        Operation::Replay(_) => panic!("new command must own write"),
    }
}
async fn commit_changes(
    mut owning: Box<ironloom_storage::postgres::Batch>,
    changes: &[ChangeInput],
) -> Result<(), DatabaseError> {
    owning.append_changes(changes).await?;
    owning.commit(&json!({})).await
}
async fn write(store: &Store, operator: &OperatorId, changes: &[ChangeInput]) {
    commit_changes(batch(store, operator).await, changes)
        .await
        .unwrap();
}
async fn delivered(
    subscription: &mut ironloom_storage::postgres::changes::ChangeSubscription,
) -> ironloom_storage::postgres::changes::StateChange {
    loop {
        match tokio::time::timeout(WAIT, subscription.next())
            .await
            .unwrap()
            .unwrap()
        {
            ChangeDelivery::Change(change) => return change,
            ChangeDelivery::ResyncRequired(_) => {}
        }
    }
}

async fn blocked_resource_commit_rechecks_expiry(
    store: &Store,
    pool: &sqlx::PgPool,
    operator: &OperatorId,
) {
    let node = NodeId::new("resource-node").unwrap();
    let project = ProjectId::new("resource-project").unwrap();
    let conversation = ConversationId::new("resource-conversation").unwrap();
    store
        .enroll_node(
            NodeEnrollment::new(NodeEnrollmentData {
                installation_id: InstallationId::new("installation").unwrap(),
                node_id: node.clone(),
                host_id: HostId::new("fixture-host").unwrap(),
                approved_by: operator.clone(),
                public_key: ActorId::new("fixture-key").unwrap(),
                key_access_ref: CredentialId::new("fixture-key-ref").unwrap(),
                protocol_revision: Counter::new(1),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let mut setup = batch(store, operator).await;
    setup
        .create_project(&project, "Resources", None)
        .await
        .unwrap();
    setup
        .create_conversation(&conversation, &project)
        .await
        .unwrap();
    setup
        .put(
            "conversation",
            &ActorId::new(conversation.as_str()).unwrap(),
            Some(&project),
            None,
            None,
            &json!({}),
        )
        .await
        .unwrap();
    setup.commit(&json!({})).await.unwrap();
    let mut initial = store.resource_observation().await.unwrap();
    initial
        .save(None, &json!({"admitted":false}))
        .await
        .unwrap();
    initial.commit().await.unwrap();
    let scope = ChangeScope::ResourcePool(DeviceId::new("canonical-fixture-pool").unwrap());
    // The claim and the session have to be live on entry and end during the wait, so they last long
    // enough for the steps before it on a busy machine.
    for (name, claim_ms, session_seconds, wait_ms, expected_live) in [
        ("claim-expired", 3_000, 30, 3_050, false),
        ("session-expired", 30_000, 3, 3_050, false),
        ("still-live", 30_000, 30, 30, true),
    ] {
        let assignment = AssignmentId::new(name).unwrap();
        let session = ActorId::new(format!("session-{name}")).unwrap();
        store
            .save_session(
                &session,
                operator,
                name.as_bytes(),
                b"fixture-csrf",
                "local",
                session_seconds,
            )
            .await
            .unwrap();
        let mut queued = batch(store, operator).await;
        queued
            .put(
                "assignment",
                &ActorId::new(name).unwrap(),
                Some(&project),
                None,
                None,
                &json!({}),
            )
            .await
            .unwrap();
        queued
            .enqueue_dispatch(&assignment, &project, &node, &json!({}))
            .await
            .unwrap();
        queued.commit(&json!({})).await.unwrap();
        let claim = store
            .claim_next(
                &node,
                &ActorId::new(format!("instance-{name}")).unwrap(),
                Duration::from_millis(claim_ms),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.assignment_id, assignment);
        let mut blocker = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO ironloom.change_heads(scope) VALUES($1) ON CONFLICT DO NOTHING")
            .bind(serde_json::to_string(&scope).unwrap())
            .execute(&mut *blocker)
            .await
            .unwrap();
        sqlx::query("SELECT scope FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
            .bind(serde_json::to_string(&scope).unwrap())
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
        let mut admission = store
            .resource_admission(&conversation, &claim)
            .await
            .unwrap();
        assert!(admission.session_active(operator, &session).await.unwrap());
        admission
            .save(Some(1), &json!({"admitted":true}))
            .await
            .unwrap();
        let change = input(&scope);
        let mut commit =
            tokio::spawn(async move { admission.commit_with_changes(&[change]).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(wait_ms), &mut commit)
                .await
                .is_err(),
            "the real resource commit must remain held at the scope head"
        );
        blocker.rollback().await.unwrap();
        let result = tokio::time::timeout(WAIT, commit).await.unwrap().unwrap();
        if expected_live {
            assert!(result.is_ok(), "unexpired resource admission still commits");
        } else {
            assert!(
                matches!(result, Err(DatabaseError::Conflict)),
                "{name}: scope-head wait must not commit an expired admission: {result:?}"
            );
        }
        let mut observed = store.resource_observation().await.unwrap();
        assert_eq!(
            observed.state().await.unwrap().unwrap().body,
            json!({"admitted":expected_live})
        );
        observed.commit().await.unwrap();
        assert_eq!(
            store
                .changes(&cursor(&scope), CHANGE_PAGE_LIMIT)
                .await
                .unwrap()
                .len(),
            usize::from(expected_live),
            "denial rolls back both resource state and appended change"
        );
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn owning_writes_scoped_commit_order_replay_reconnect_and_bounded_resync() {
    let database = TestDatabase::create().await;
    // Outside the test's own database, which stops taking connections further down.
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(database.server_url())
        .await
        .unwrap();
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
    let scope = ChangeScope::Operator(operator.clone());
    let other = ChangeScope::Download(ActorId::new("download").unwrap());
    let record = ActorId::new("state").unwrap();
    let mut subscribed = store.subscribe_changes(cursor(&scope)).await.unwrap();
    let mut same_store = store
        .clone()
        .subscribe_changes(cursor(&other))
        .await
        .unwrap();
    let listeners:i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname=$1 AND application_name='ironloom-state-events'").bind(database.name()).fetch_one(&admin).await.unwrap();
    assert_eq!(
        listeners, 1,
        "clones and scopes share one dedicated listener"
    );

    // Actual owning state and change rollback together, including any sequence allocation.
    let mut rolled_back = batch(&store, &operator).await;
    rolled_back
        .put(
            "fixture",
            &record,
            None,
            None,
            None,
            &json!({"value":"rolled-back"}),
        )
        .await
        .unwrap();
    drop(rolled_back);
    assert!(store.get("fixture", &record).await.unwrap().is_none());
    assert!(
        store
            .changes(&cursor(&scope), 100)
            .await
            .unwrap()
            .is_empty()
    );
    let mut owning = batch(&store, &operator).await;
    owning
        .put(
            "fixture",
            &record,
            None,
            None,
            None,
            &json!({"value":"committed"}),
        )
        .await
        .unwrap();
    assert!(
        store
            .changes(&cursor(&scope), 100)
            .await
            .unwrap()
            .is_empty(),
        "uncommitted owner write is invisible"
    );
    commit_changes(owning, &[input(&scope)]).await.unwrap();
    assert_eq!(
        delivered(&mut subscribed).await.cursor.sequence,
        1,
        "listen-before-replay retains raced commit"
    );
    let (current, watermark) = store
        .get_with_change_cursor("fixture", &record, &scope)
        .await
        .unwrap();
    assert_eq!(watermark.sequence, 1);
    assert_eq!(current.unwrap().body, json!({"value":"committed"}));

    // A deferred failure occurs AFTER scope allocation/append, rolling the owner state,
    // change rows and cursor back together rather than leaving a skipped global sequence.
    sqlx::raw_sql("CREATE FUNCTION ironloom.reject_fixture_change() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.scope LIKE '%rollback-event%' THEN RAISE EXCEPTION 'fixture commit rejected'; END IF; RETURN NEW; END $$; CREATE CONSTRAINT TRIGGER reject_fixture_change AFTER INSERT ON ironloom.state_changes DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION ironloom.reject_fixture_change()")
        .execute(&pool).await.unwrap();
    let rollback_scope = ChangeScope::Download(ActorId::new("rollback-event").unwrap());
    let rollback_record = ActorId::new("rollback-record").unwrap();
    let mut rollback = batch(&store, &operator).await;
    rollback
        .put(
            "fixture",
            &rollback_record,
            None,
            None,
            None,
            &json!({"value":"never committed"}),
        )
        .await
        .unwrap();
    assert!(
        commit_changes(rollback, &[input(&rollback_scope)])
            .await
            .is_err()
    );
    assert!(
        store
            .get("fixture", &rollback_record)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .changes(&cursor(&rollback_scope), 100)
            .await
            .unwrap()
            .is_empty()
    );
    sqlx::query("DROP TRIGGER reject_fixture_change ON ironloom.state_changes")
        .execute(&pool)
        .await
        .unwrap();
    write(&store, &operator, &[input(&rollback_scope)]).await;
    assert_eq!(
        store.changes(&cursor(&rollback_scope), 100).await.unwrap()[0]
            .cursor
            .sequence,
        1
    );

    // Opposite input order cannot deadlock scope heads. Each committed transaction occupies
    // one consistent scope order; no global bigserial or uncommitted cursor can skip a row.
    let a = [input(&scope), input(&other)];
    let b = [input(&other), input(&scope)];
    tokio::time::timeout(WAIT, async {
        tokio::join!(write(&store, &operator, &a), write(&store, &operator, &b));
    })
    .await
    .unwrap();
    let first = store.changes(&cursor(&scope), 100).await.unwrap();
    assert_eq!(
        first.iter().map(|c| c.cursor.sequence).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(store.changes(&cursor(&other), 100).await.unwrap().len(), 2);
    assert!(matches!(
        store
            .changes(
                &ChangeCursor {
                    scope: scope.clone(),
                    sequence: 4
                },
                100
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert_eq!(delivered(&mut same_store).await.cursor.sequence, 1);

    // The receiver is registered BEFORE a caller's snapshot; a commit after that snapshot
    // is still delivered without another write or timer.
    let race_scope = ChangeScope::Download(ActorId::new("race").unwrap());
    let mut race = store.subscribe_changes(cursor(&race_scope)).await.unwrap();
    assert_eq!(
        store
            .get_with_change_cursor("fixture", &record, &race_scope)
            .await
            .unwrap()
            .1
            .sequence,
        0
    );
    write(&store, &operator, &[input(&race_scope)]).await;
    assert_eq!(delivered(&mut race).await.cursor.sequence, 1);

    blocked_resource_commit_rechecks_expiry(&store, &pool, &operator).await;

    // Establish a waiting receiver, then overflow OUR bounded fanout, not SQLx's buffer.
    let lag_scope = ChangeScope::Download(ActorId::new("lag").unwrap());
    let mut lag = store.subscribe_changes(cursor(&lag_scope)).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), lag.next())
            .await
            .is_err()
    );
    let flood: Vec<_> = (0..128)
        .map(|i| {
            input(&ChangeScope::Download(
                ActorId::new(format!("flood-{i}")).unwrap(),
            ))
        })
        .collect();
    write(&store, &operator, &flood).await;
    let end = ChangeScope::Download(ActorId::new("sentinel").unwrap());
    let mut sentinel = store.subscribe_changes(cursor(&end)).await.unwrap();
    write(&store, &operator, &[input(&lag_scope), input(&end)]).await;
    assert_eq!(delivered(&mut sentinel).await.cursor.sequence, 1);
    // A pushed sentinel confirms listener progress; it does not query another aggregate's state.
    // The lagging receiver's first catch-up may still be open, and then it delivers the stored
    // change first. Either way it must say that it missed notifications, and deliver the change.
    let (mut resynced, mut change) = (false, None);
    while !resynced || change.is_none() {
        match tokio::time::timeout(WAIT, lag.next())
            .await
            .unwrap()
            .unwrap()
        {
            ChangeDelivery::ResyncRequired(_) => resynced = true,
            ChangeDelivery::Change(event) => {
                assert!(change.replace(event.cursor.sequence).is_none());
            }
        }
    }
    assert_eq!(change, Some(1));

    // Lose the actual dedicated connection. Durable catchup/re-subscription must deliver the
    // committed change even when there is NO subsequent notification to rescue it.
    let reconnect_scope = ChangeScope::Download(ActorId::new("reconnect").unwrap());
    let mut reconnect = store
        .subscribe_changes(cursor(&reconnect_scope))
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), reconnect.next())
            .await
            .is_err()
    );
    // Hold an existing owning transaction while NEW connections to ONLY this disposable
    // database are disallowed. The terminated listener cannot reconnect before the event.
    let reconnect_record = ActorId::new("reconnect-record").unwrap();
    let mut blind_write = batch(&store, &operator).await;
    blind_write
        .put(
            "fixture",
            &reconnect_record,
            None,
            None,
            None,
            &json!({"value":"committed while listener absent"}),
        )
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "ALTER DATABASE {} ALLOW_CONNECTIONS false",
        database.name()
    )))
    .execute(&admin)
    .await
    .unwrap();
    let terminated:Vec<bool>=sqlx::query_scalar("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname=$1 AND application_name='ironloom-state-events'").bind(database.name()).fetch_all(&admin).await.unwrap();
    assert_eq!(
        terminated,
        vec![true],
        "the single actual listener was disconnected"
    );
    assert!(
        matches!(
            tokio::time::timeout(WAIT, reconnect.next()).await.unwrap(),
            Err(DatabaseError::Unavailable)
        ),
        "disconnection must surface while re-LISTEN is impossible"
    );
    commit_changes(blind_write, &[input(&reconnect_scope)])
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "ALTER DATABASE {} ALLOW_CONNECTIONS true",
        database.name()
    )))
    .execute(&admin)
    .await
    .unwrap();
    let mut resumed = store
        .subscribe_changes(reconnect.cursor().clone())
        .await
        .unwrap();
    assert_eq!(
        delivered(&mut resumed).await.cursor.sequence,
        1,
        "re-LISTEN then durable catchup needs no subsequent event"
    );
    let (record, watermark) = store
        .get_with_change_cursor("fixture", &reconnect_record, &reconnect_scope)
        .await
        .unwrap();
    assert_eq!(watermark.sequence, 1);
    assert_eq!(
        record.unwrap().body,
        json!({"value":"committed while listener absent"})
    );
    // Explicit Store close must release ALL clients even while clones/subscriptions stay live.
    let clone = store.clone();
    tokio::time::timeout(WAIT, store.close()).await.unwrap();
    // PostgreSQL ends a connection's process shortly after the client has closed the connection.
    tokio::time::timeout(WAIT, async {
        while sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pg_stat_activity WHERE datname=$1")
            .bind(database.name())
            .fetch_one(&admin)
            .await
            .unwrap()
            > 0
        {
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .expect("the dedicated listener must not outlive Store.close");
    assert!(matches!(
        resumed.next().await,
        Err(DatabaseError::Unavailable)
    ));
    assert!(matches!(
        clone.subscribe_changes(cursor(&scope)).await,
        Err(DatabaseError::Unavailable)
    ));
    drop(clone);
    drop(resumed);
    drop((
        subscribed, same_store, race, lag, sentinel, reconnect, store,
    ));
    pool.close().await;
    admin.close().await;
}
