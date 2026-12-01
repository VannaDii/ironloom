//! Actual original delegation writes, receipt replay and applied-but-lost transport handling.
use super::*;
use ironloom_storage::postgres::{GrantDisposition, dispatch::DispatchLease};

async fn response(
    backend: &FactoryBackend,
    claim: &DispatchLease,
    worker: &str,
    calls: &Arc<std::sync::atomic::AtomicUsize>,
) -> Result<ironloom_supervisor::response::CompletedResponse, ServiceError> {
    Arc::new(backend.clone())
        .start_role_response(
            claim.clone(),
            WorkerId::new(worker).unwrap(),
            id("product-manager"),
            "Exact worker grant original brief".into(),
            BTreeMap::from([(
                id("fixture"),
                Arc::new(ScriptedResponse(calls.clone()))
                    as Arc<dyn ironloom_models::providers::Provider>,
            )]),
        )
        .await
        .unwrap()
}

async fn disposition(store: &Store, worker: &str) -> GrantDisposition {
    let mut scope = store
        .resource_grants("role_worker", &id(worker))
        .await
        .unwrap();
    scope
        .intent(&id(worker))
        .await
        .unwrap()
        .unwrap()
        .disposition
}

pub(super) async fn run(
    backend: &FactoryBackend,
    store: &Store,
    authority: &FileGrantFixture,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
) {
    let conversation = backend
        .create_conversation(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":"worker-grant-conversation","project_id":project}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    backend.command(session.clone(), serde_json::from_value(json!({"command_id":"worker-grant-input","project_id":project,"expected_revision":conversation.revision,"action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Verify original worker delegation"}}})).unwrap()).await.unwrap();
    let claim = store
        .claim_next(
            node,
            &id("worker-grant-instance"),
            std::time::Duration::from_secs(90),
        )
        .await
        .unwrap()
        .unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    response(backend, &claim, "grant-applied-worker", &calls)
        .await
        .unwrap();
    assert_eq!(
        disposition(store, "grant-applied-worker").await,
        GrantDisposition::Applied
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let tuple = |worker: &str| {
        Relationship::new(
            format!("worker:{worker}"),
            "delegated",
            format!("assignment:{}", claim.assignment_id.as_str()),
        )
        .unwrap()
    };
    authority
        .authority
        .write(vec![], vec![tuple("grant-applied-worker")])
        .await
        .unwrap();
    backend.recover_grants().await.unwrap();
    assert!(matches!(
        response(backend, &claim, "grant-applied-worker", &calls).await,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "receipt replay cannot reopen a revoked worker"
    );

    // This fixture forwards the actual write to stock FGA, then loses its response.
    assert!(matches!(
        response(backend, &claim, "grant-unknown-worker", &calls).await,
        Err(ServiceError::Unavailable)
    ));
    authority
        .authority
        .write(vec![], vec![tuple("grant-unknown-worker")])
        .await
        .unwrap();
    for _ in 0..2 {
        assert!(matches!(
            backend.recover_grants().await,
            Err(ServiceError::Unavailable)
        ));
        assert!(matches!(
            response(backend, &claim, "grant-unknown-worker", &calls).await,
            Err(ServiceError::Unavailable)
        ));
        assert!(
            matches!(
                backend
                    .assignment_workspace(&claim, &WorkerId::new("grant-unknown-worker").unwrap())
                    .await,
                Err(ServiceError::Authentication(AuthenticationError::Forbidden))
            ),
            "unknown replay must not regrant the revoked tuple"
        );
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    // Reject only the admission transaction: no HTTP write was allowed to start.
    let pool =
        sqlx::PgPool::connect(&std::env::var("IRONLOOM_WORKFLOW_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
    sqlx::query("CREATE FUNCTION ironloom.reject_worker_admission() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture never-admitted worker'; END $$").execute(&pool).await.unwrap();
    sqlx::query("CREATE TRIGGER reject_worker_admission BEFORE UPDATE OF admitted_at ON ironloom.authorization_outbox FOR EACH ROW WHEN (NEW.operation_id='grant-prepared-worker' AND OLD.admitted_at IS NULL AND NEW.admitted_at IS NOT NULL) EXECUTE FUNCTION ironloom.reject_worker_admission()").execute(&pool).await.unwrap();
    assert!(
        response(backend, &claim, "grant-prepared-worker", &calls)
            .await
            .is_err()
    );
    assert_eq!(
        disposition(store, "grant-prepared-worker").await,
        GrantDisposition::Prepared
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    sqlx::query("DROP TRIGGER reject_worker_admission ON ironloom.authorization_outbox")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DROP FUNCTION ironloom.reject_worker_admission()")
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        backend.recover_grants().await,
        Err(ServiceError::Unavailable)
    ));
    assert_eq!(
        disposition(store, "grant-prepared-worker").await,
        GrantDisposition::Applied
    );
    response(backend, &claim, "grant-prepared-worker", &calls)
        .await
        .unwrap();

    let mut stale = claim.clone();
    stale.fence = Counter::new(claim.fence.get() + 1);
    assert!(matches!(
        response(backend, &stale, "grant-independent-worker", &calls).await,
        Err(ServiceError::Conflict)
    ));
    assert!(
        store
            .get("role_worker", &id("grant-independent-worker"))
            .await
            .unwrap()
            .is_none()
    );
    response(backend, &claim, "grant-independent-worker", &calls)
        .await
        .unwrap();
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "an unrelated worker still progresses while the original unknown stays parked"
    );
    assert_eq!(
        disposition(store, "grant-unknown-worker").await,
        GrantDisposition::Admitted
    );
    pool.close().await;
}
