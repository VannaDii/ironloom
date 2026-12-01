//! Real producer commits, independent pool admission rejection and owned recovery settlement.
use super::*;
use ironloom_storage::postgres::GrantDisposition;
use ironloom_storage::postgres::changes::{Change, ChangeDelivery, ChangeScope};
use sqlx::ConnectOptions;

const BOUND: std::time::Duration = std::time::Duration::from_secs(5);

async fn applied(store: &Store, worker: &str) {
    let mut events = store
        .subscribe_current_changes(ChangeScope::Installation(
            InstallationId::new(store.installation().await.unwrap().0.as_str()).unwrap(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(BOUND, async {
        loop {
            let mut guard = store
                .resource_grants("role_worker", &id(worker))
                .await
                .unwrap();
            let current = guard
                .intent(&id(worker))
                .await
                .unwrap()
                .unwrap()
                .disposition;
            drop(guard);
            if current == GrantDisposition::Applied {
                return;
            }
            match events.next().await.unwrap() {
                ChangeDelivery::Change(event) => assert!(matches!(
                    event.change,
                    Change::GrantIntentChanged { .. } | Change::StateChanged {}
                )),
                ChangeDelivery::ResyncRequired(_) => {}
            }
        }
    })
    .await
    .expect("actual original receipt must wake without status timers");
}

// Root fixture supplies the same current configuration/authentication and real scoped worker path.
// The second pool is identifiable only to a disposable database trigger; production is unchanged.
pub(super) async fn run(
    backend: &FactoryBackend,
    store: &Store,
    authority: &Arc<FileGrantFixture>,
    auth: &Arc<AuthenticationBackend>,
    session: &AuthenticatedSession,
    project: &ProjectId,
    infrastructure: BackendInfrastructure,
) {
    let url = std::env::var("IRONLOOM_WORKFLOW_TEST_DATABASE_URL").unwrap();
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::query("CREATE FUNCTION ironloom.reject_direct_maintenance_admission() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF current_setting('application_name')='maintenance-direct-caller' THEN RAISE EXCEPTION 'fixture direct admission rejected'; END IF; RETURN NEW; END $$").execute(&admin).await.unwrap();
    sqlx::query("CREATE TRIGGER reject_direct_maintenance_admission BEFORE UPDATE OF admitted_at ON ironloom.authorization_outbox FOR EACH ROW WHEN (NEW.body->>'resource_kind'='role_worker' AND OLD.admitted_at IS NULL AND NEW.admitted_at IS NOT NULL) EXECUTE FUNCTION ironloom.reject_direct_maintenance_admission()").execute(&admin).await.unwrap();
    let options = url
        .parse::<sqlx::postgres::PgConnectOptions>()
        .unwrap()
        .application_name("maintenance-direct-caller")
        .disable_statement_logging();
    let caller_store = Store::from_pool(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(8)
            .connect_with(options)
            .await
            .unwrap(),
    );
    let caller = FactoryBackend::new(
        caller_store.clone(),
        auth.clone(),
        authority.clone(),
        infrastructure.clone(),
    )
    .await
    .unwrap();
    let conversation = backend
        .create_conversation(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":"maintenance-conversation","project_id":project}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    backend.command(session.clone(),serde_json::from_value(json!({"command_id":"maintenance-input","project_id":project,"expected_revision":conversation.revision,"action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Observe committed permission effects"}}})).unwrap()).await.unwrap();
    let claim = store
        .claim_next(
            &infrastructure.node_id,
            &id("maintenance-instance"),
            std::time::Duration::from_secs(90),
        )
        .await
        .unwrap()
        .unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let launch = |worker: &str| {
        Arc::new(caller.clone()).start_role_response(
            claim.clone(),
            WorkerId::new(worker).unwrap(),
            id("product-manager"),
            "Original maintenance grant".into(),
            BTreeMap::from([(
                id("fixture"),
                Arc::new(ScriptedResponse(calls.clone()))
                    as Arc<dyn ironloom_models::providers::Provider>,
            )]),
        )
    };
    assert!(launch("maintenance-startup-worker").await.unwrap().is_err());
    let maintenance = backend.start_maintenance().await.unwrap();
    applied(store, "maintenance-startup-worker").await;
    // The same actual enqueue after registration is recovered by its event. The original caller
    // cannot perform the FGA write because its distinct pool always fails durable admission.
    let _ = launch("maintenance-event-worker").await.unwrap();
    applied(store, "maintenance-event-worker").await;
    // Disconnect the existing shared listener. Its reconnect catches up without another outbox
    // event; no maintenance status timer or new health monitor is involved.
    sqlx::query("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname=current_database() AND application_name='ironloom-state-events'").execute(&admin).await.unwrap();
    let _ = launch("maintenance-reconnect-worker").await.unwrap();
    applied(store, "maintenance-reconnect-worker").await;

    let original = launch("maintenance-held-worker");
    tokio::time::timeout(BOUND, authority.scheduler_gate.entered.notified())
        .await
        .unwrap();
    // The actual stock-FGA effect is applied, but its owner still holds the result before receipt.
    backend.close_subscriptions();
    assert!(
        !maintenance.is_finished(),
        "shutdown cannot abort the admitted original write/receipt"
    );
    authority.scheduler_gate.release.notify_one();
    tokio::time::timeout(BOUND, maintenance)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let _ = tokio::time::timeout(BOUND, original)
        .await
        .unwrap()
        .unwrap();
    let mut guard = store
        .resource_grants("role_worker", &id("maintenance-held-worker"))
        .await
        .unwrap();
    assert_eq!(
        guard
            .intent(&id("maintenance-held-worker"))
            .await
            .unwrap()
            .unwrap()
            .disposition,
        GrantDisposition::Applied,
        "actual original receipt settles even after stop admission"
    );
    drop(guard);
    sqlx::query(
        "DROP TRIGGER reject_direct_maintenance_admission ON ironloom.authorization_outbox",
    )
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query("DROP FUNCTION ironloom.reject_direct_maintenance_admission()")
        .execute(&admin)
        .await
        .unwrap();
    caller_store.close().await;
    admin.close().await;
}
