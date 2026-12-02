use ironloom_core::{ActorId, CommandId, OperatorId};
use ironloom_storage::postgres::{DatabaseError, GrantDisposition, Operation, Store};
use serde_json::json;
fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
#[tokio::test]
#[ignore = "requires fresh disposable IRONLOOM_GRANT_INTENTS_TEST_DATABASE_URL"]
async fn original_grant_scope_prepared_admission_survives_guard_loss_and_only_exact_receipt_completes()
 {
    let options = std::env::var("IRONLOOM_GRANT_INTENTS_TEST_DATABASE_URL")
        .unwrap()
        .parse::<sqlx::postgres::PgConnectOptions>()
        .unwrap();
    let store = Store::from_pool(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(2))
            .connect_with(options)
            .await
            .unwrap(),
    );
    store
        .initialize(&id("grant-intent-fixture"), b"fixture-token")
        .await
        .unwrap();
    let owner = OperatorId::new("owner").unwrap();
    store
        .register_local(&owner, "owner", "fixture-password-hash")
        .await
        .unwrap();
    use ironloom_storage::postgres::changes::{
        CHANGE_PAGE_LIMIT, Change, ChangeCursor, ChangeDelivery, ChangeScope,
    };
    let cursor = ChangeCursor {
        scope: ChangeScope::Installation(
            ironloom_core::InstallationId::new("grant-intent-fixture").unwrap(),
        ),
        sequence: 0,
    };
    let mut events = store.subscribe_changes(cursor.clone()).await.unwrap();
    let Operation::Write(mut batch) = store
        .begin(
            &owner,
            &CommandId::new("seed").unwrap(),
            &json!({}),
            &id("fixture"),
        )
        .await
        .unwrap()
    else {
        panic!("new command")
    };
    let mut enqueue_changes = Vec::new();
    for (operation, resource) in [("first", "a"), ("second", "a"), ("foreign", "b")] {
        enqueue_changes.extend(batch
            .grant_intent(
                &id(operation),
                &json!({"resource_kind":"credential","resource_id":resource,"original":operation}),
            )
            .await
            .unwrap());
    }
    batch.append_changes(&enqueue_changes).await.unwrap();
    batch.commit(&json!({})).await.unwrap();
    for expected in ["first", "second", "foreign"] {
        let delivered = tokio::time::timeout(std::time::Duration::from_secs(2), events.next())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(delivered, ChangeDelivery::Change(event) if event.change == Change::GrantIntentChanged { operation: id(expected) })
        );
    }
    assert!(
        store
            .pending_grant_intent(&id("first"))
            .await
            .unwrap()
            .is_some()
    );
    let mut guard = store.resource_grants("credential", &id("a")).await.unwrap();
    assert!(guard.intent(&id("foreign")).await.unwrap().is_none());
    assert_eq!(guard.pending_intents().await.unwrap().len(), 2);
    assert_eq!(
        guard
            .intent(&id("first"))
            .await
            .unwrap()
            .unwrap()
            .disposition,
        GrantDisposition::Prepared
    );
    assert!(
        matches!(
            guard.complete_intent(&id("first")).await,
            Err(DatabaseError::Conflict)
        ),
        "no receipt before admission"
    );
    let mut guard = store.resource_grants("credential", &id("a")).await.unwrap();
    assert!(guard.prepare_admission(&id("foreign")).await.is_err());
    drop(guard);
    let mut prepared = store.resource_grants("credential", &id("a")).await.unwrap();
    assert_eq!(
        prepared
            .intent(&id("first"))
            .await
            .unwrap()
            .unwrap()
            .disposition,
        GrantDisposition::Prepared,
        "scope loss before admission remains safe to resume"
    );
    prepared.prepare_admission(&id("first")).await.unwrap();
    drop(prepared);
    let mut guard = store.resource_grants("credential", &id("a")).await.unwrap();
    assert_eq!(
        guard
            .intent(&id("first"))
            .await
            .unwrap()
            .unwrap()
            .disposition,
        GrantDisposition::Prepared,
        "denied post-head checks roll back tentative admission"
    );
    drop(guard);
    assert_eq!(
        store
            .changes(&cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .len(),
        3,
        "dropping a prepared admission also rolls back its event"
    );
    let mut guard = store.resource_grants("credential", &id("a")).await.unwrap();
    let waiter_store = store.clone();
    let waiter = tokio::spawn(async move {
        let mut guard = waiter_store
            .resource_grants("credential", &id("a"))
            .await
            .unwrap();
        guard
            .intent(&id("first"))
            .await
            .unwrap()
            .unwrap()
            .disposition
    });
    tokio::task::yield_now().await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        guard.prepare_admission(&id("first")).await?;
        guard.commit_admission().await
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .unwrap()
            .unwrap(),
        GrantDisposition::Admitted,
        "queued same-resource caller sees committed admission without starving its owner"
    );
    let mut guard = store.resource_grants("credential", &id("a")).await.unwrap();
    assert_eq!(
        guard
            .intent(&id("first"))
            .await
            .unwrap()
            .unwrap()
            .disposition,
        GrantDisposition::Admitted,
        "pre-send commit survives caller loss; this does not inject a lost COMMIT acknowledgement"
    );
    assert!(
        guard.prepare_admission(&id("first")).await.is_err(),
        "admitted is not permission to retry"
    );
    drop(guard);
    let guard = store.resource_grants("credential", &id("a")).await.unwrap();
    guard.complete_intent(&id("first")).await.unwrap();
    let mut guard = store.resource_grants("credential", &id("a")).await.unwrap();
    assert_eq!(
        guard
            .intent(&id("first"))
            .await
            .unwrap()
            .unwrap()
            .disposition,
        GrantDisposition::Applied
    );
    let pending = guard.pending_intents().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].operation, id("second"));
    assert_eq!(pending[0].disposition, GrantDisposition::Prepared);
    drop(guard);
    let before_rollback = store.changes(&cursor, CHANGE_PAGE_LIMIT).await.unwrap();
    let Operation::Write(mut batch) = store
        .begin(
            &owner,
            &CommandId::new("rollback").unwrap(),
            &json!({}),
            &id("fixture"),
        )
        .await
        .unwrap()
    else {
        panic!("new command")
    };
    let rollback_change = batch
        .grant_intent(
            &id("rolled-back"),
            &json!({"resource_kind":"credential","resource_id":"a"}),
        )
        .await
        .unwrap();
    batch
        .append_changes(&rollback_change.into_iter().collect::<Vec<_>>())
        .await
        .unwrap();
    drop(batch);
    let mut guard = store.resource_grants("credential", &id("a")).await.unwrap();
    assert!(guard.intent(&id("rolled-back")).await.unwrap().is_none());
    drop(guard);
    let after_rollback = store.changes(&cursor, CHANGE_PAGE_LIMIT).await.unwrap();
    assert_eq!(
        after_rollback.len(),
        before_rollback.len(),
        "rollback removes both owning intent and its durable notification"
    );
    assert!(
        store
            .pending_grant_intent(&id("first"))
            .await
            .unwrap()
            .is_none()
    );
    let changes = after_rollback
        .into_iter()
        .map(|event| event.change)
        .collect::<Vec<_>>();
    assert_eq!(
        changes
            .iter()
            .filter(|change| **change
                == Change::GrantIntentChanged {
                    operation: id("first")
                })
            .count(),
        3,
        "enqueue, durable admission and exact receipt commit once each; replay is silent"
    );
    store.close().await;
}
