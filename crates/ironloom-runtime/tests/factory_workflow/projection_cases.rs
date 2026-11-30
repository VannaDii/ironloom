//! Genuine instruction admission denied after an existing scoped head lock wait.
use super::*;
use ironloom_storage::postgres::changes::ChangeScope;
use sqlx::Connection;

const HEAD_WAIT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);
const LOCK_OBSERVATION_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

/// Existing fixture switch for current Operate denial after the proven scoped wait.
pub(super) const ACK_OPERATE_REVOKED: u8 = 9;

/// Holds the actual event head, revokes current permission and verifies atomic admission rollback.
pub(super) async fn held_ack_revocation(
    backend: &FactoryBackend,
    store: &Store,
    claim: &ironloom_storage::postgres::dispatch::DispatchLease,
    child: &WorkerId,
    gate: &Arc<SchedulerGate>,
    failure: &Arc<std::sync::atomic::AtomicU8>,
) {
    let copy_id = id(&format!("{}:product-manager", claim.assignment_id.as_str()));
    let scope = ChangeScope::Assignment(claim.assignment_id.clone());
    let (before, cursor) = store
        .get_with_change_cursor("instruction_copy", &copy_id, &scope)
        .await
        .unwrap();
    let before = before.unwrap();
    let mut connection =
        sqlx::PgConnection::connect(&std::env::var("IRONLOOM_WORKFLOW_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut connection)
        .await
        .unwrap();
    let mut held = connection.begin().await.unwrap();
    sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
        .bind(serde_json::to_string(&scope).unwrap())
        .fetch_one(&mut *held)
        .await
        .unwrap();
    let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempt = Arc::new(backend.clone()).start_role_response(
        claim.clone(),
        child.clone(),
        id("instruction-alias"),
        "Inspect using the configured shared template".into(),
        BTreeMap::from([(
            id("fixture"),
            Arc::new(ScriptedResponse(opened.clone()))
                as Arc<dyn ironloom_models::providers::Provider>,
        )]),
    );
    // Test-only bounded SQL lock observation, matching the existing head-wait fixtures.
    // This is not a product status fallback or a condition that substitutes for the actual wait.
    tokio::time::timeout(HEAD_WAIT_DEADLINE, async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)) AND query LIKE '%ironloom.change_heads%')").bind(blocker).fetch_one(&gate.pool).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(LOCK_OBSERVATION_INTERVAL).await;
        }
    }).await.expect("actual ACK admission must wait on the held scoped head");
    failure.store(ACK_OPERATE_REVOKED, std::sync::atomic::Ordering::SeqCst);
    held.commit().await.unwrap();
    let result = attempt.await.unwrap();
    failure.store(0, std::sync::atomic::Ordering::SeqCst);
    assert!(
        matches!(
            result,
            Err(ServiceError::Authentication(AuthenticationError::Forbidden))
        ),
        "current Operate loss must deny the actual admission"
    );
    assert_eq!(opened.load(std::sync::atomic::Ordering::SeqCst), 0);
    let (after, after_cursor) = store
        .get_with_change_cursor("instruction_copy", &copy_id, &scope)
        .await
        .unwrap();
    let after = after.unwrap();
    assert_eq!(
        after.revision, before.revision,
        "denial rolls back durable ACK revision"
    );
    assert_eq!(
        after.body, before.body,
        "denial never acknowledges unseen instructions"
    );
    let changes = store
        .changes(
            &cursor,
            ironloom_storage::postgres::changes::CHANGE_PAGE_LIMIT,
        )
        .await
        .unwrap();
    assert!(
        changes.iter().all(|change| matches!(
            &change.change,
            ironloom_storage::postgres::changes::Change::LeaseChanged {
                claim: renewed,
                transition: ironloom_storage::postgres::changes::LeaseTransition::Renewed,
            } if renewed.assignment_id == claim.assignment_id
                && renewed.project_id == claim.project_id
                && renewed.node_id == claim.node_id
                && renewed.instance == claim.instance
                && renewed.fence == claim.fence
        )),
        "denial rolls back every state event; only independent same-owner renewals may commit"
    );
    assert_eq!(
        after_cursor.sequence - cursor.sequence,
        u64::try_from(changes.len()).unwrap(),
        "the bounded replay covers every committed event during the denial"
    );
    let dialog = store
        .get("role_dialog", &id(child.as_str()))
        .await
        .unwrap()
        .unwrap();
    let inference: InferenceId =
        serde_json::from_value(dialog.body["request"]["inference_id"].clone()).unwrap();
    assert!(
        store.inference_record(&inference).await.unwrap().is_none(),
        "denial rolls back inference admission/Running"
    );
}
