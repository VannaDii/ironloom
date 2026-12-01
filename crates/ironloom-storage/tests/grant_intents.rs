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
    let store = Store::connect(&std::env::var("IRONLOOM_GRANT_INTENTS_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    store
        .initialize(&id("grant-intent-fixture"), b"fixture-token")
        .await
        .unwrap();
    let owner = OperatorId::new("owner").unwrap();
    store
        .register_local(&owner, "owner", "fixture-password-hash")
        .await
        .unwrap();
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
    for (operation, resource) in [("first", "a"), ("second", "a"), ("foreign", "b")] {
        batch
            .grant_intent(
                &id(operation),
                &json!({"resource_kind":"credential","resource_id":resource,"original":operation}),
            )
            .await
            .unwrap();
    }
    batch.commit(&json!({})).await.unwrap();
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
    let guard = store.resource_grants("credential", &id("a")).await.unwrap();
    assert!(guard.admit_intent(&id("foreign")).await.is_err());
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        guard.admit_intent(&id("first")),
    )
    .await
    .unwrap()
    .unwrap();
    drop(guard);
    let mut guard = store.resource_grants("credential", &id("a")).await.unwrap();
    assert_eq!(
        guard
            .intent(&id("first"))
            .await
            .unwrap()
            .unwrap()
            .disposition,
        GrantDisposition::Admitted,
        "pre-send commit survives projection rollback/caller loss"
    );
    assert!(
        guard.admit_intent(&id("first")).await.is_err(),
        "admitted is not permission to retry"
    );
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
    batch
        .grant_intent(
            &id("rolled-back"),
            &json!({"resource_kind":"credential","resource_id":"a"}),
        )
        .await
        .unwrap();
    drop(batch);
    let mut guard = store.resource_grants("credential", &id("a")).await.unwrap();
    assert!(guard.intent(&id("rolled-back")).await.unwrap().is_none());
    drop(guard);
    store.close().await;
}
