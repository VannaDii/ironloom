//! Real producer commits, independent pool admission rejection and owned recovery settlement.
use super::*;
use ironloom_storage::postgres::GrantDisposition;
use ironloom_storage::postgres::changes::{
    CHANGE_PAGE_LIMIT, Change, ChangeCursor, ChangeDelivery, ChangeScope,
};
use sqlx::ConnectOptions;

const LOCK_OBSERVATION_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

/// The connections that hear about committed changes in this database.
async fn listeners(admin: &sqlx::PgPool) -> Vec<i32> {
    sqlx::query_scalar("SELECT pid FROM pg_stat_activity WHERE datname=current_database() AND application_name='ironloom-state-events'")
        .fetch_all(admin)
        .await
        .unwrap()
}

async fn disconnect_listeners_except(admin: &sqlx::PgPool, kept: &[i32]) {
    let ended: Vec<bool> = sqlx::query_scalar("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname=current_database() AND application_name='ironloom-state-events' AND pid<>ALL($1)")
        .bind(kept)
        .fetch_all(admin)
        .await
        .unwrap();
    assert_eq!(ended, [true]);
}

async fn applied(store: &Store, worker: &str) {
    let mut events = store
        .subscribe_current_changes(ChangeScope::Installation(
            InstallationId::new(store.installation().await.unwrap().0.as_str()).unwrap(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(HUNG, async {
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
    let admin = authority.scheduler_gate.connect().await.unwrap();
    sqlx::query("CREATE FUNCTION ironloom.reject_direct_maintenance_admission() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF current_setting('application_name')='maintenance-direct-caller' THEN RAISE EXCEPTION 'fixture direct admission rejected'; END IF; RETURN NEW; END $$").execute(&admin).await.unwrap();
    sqlx::query("CREATE TRIGGER reject_direct_maintenance_admission BEFORE UPDATE OF admitted_at ON ironloom.authorization_outbox FOR EACH ROW WHEN (NEW.body->>'resource_kind'='role_worker' AND OLD.admitted_at IS NULL AND NEW.admitted_at IS NOT NULL) EXECUTE FUNCTION ironloom.reject_direct_maintenance_admission()").execute(&admin).await.unwrap();
    let service_listeners = listeners(&admin).await;
    let options = sqlx::postgres::PgConnectOptions::clone(&admin.connect_options())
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
    let input: Command = serde_json::from_value(json!({"command_id":"maintenance-input","project_id":project,"expected_revision":conversation.revision,"action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Observe committed permission effects"}}})).unwrap();
    let installation_scope = ChangeScope::Installation(
        InstallationId::new(store.installation().await.unwrap().0.as_str()).unwrap(),
    );
    let before = store
        .get_with_change_cursor(
            "conversation",
            &id(conversation.session.conversation_id.as_str()),
            &installation_scope,
        )
        .await
        .unwrap();
    let mut blocker = admin.begin().await.unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
        .bind(serde_json::to_string(&installation_scope).unwrap())
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let blocked = tokio::spawn({
        let backend = backend.clone();
        let session = session.clone();
        let input = input.clone();
        async move { backend.command(session, input).await }
    });
    tokio::time::timeout(HUNG, async { loop {
        let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)) AND query LIKE '%ironloom.change_heads%')").bind(blocker_pid).fetch_one(&admin).await.unwrap();
        if waiting { break; }
        tokio::time::sleep(LOCK_OBSERVATION_INTERVAL).await;
    }}).await.expect("actual Input enqueue waits on its new Installation head");
    let owner = Relationship::new(
        format!("operator:{}", session.operator_id.as_str()),
        "owner",
        format!("project:{}", project.as_str()),
    )
    .unwrap();
    authority
        .authority
        .write(vec![], vec![owner.clone()])
        .await
        .unwrap();
    blocker.commit().await.unwrap();
    assert!(
        matches!(
            tokio::time::timeout(HUNG, blocked).await.unwrap().unwrap(),
            Err(ServiceError::Authentication(AuthenticationError::Forbidden))
        ),
        "current Operate revoked during event-head wait must roll back Input and its outbox event"
    );
    let after = store
        .get_with_change_cursor(
            "conversation",
            &id(conversation.session.conversation_id.as_str()),
            &installation_scope,
        )
        .await
        .unwrap();
    assert_eq!(after.0.unwrap().body, before.0.unwrap().body);
    assert_eq!(
        after.1, before.1,
        "denied Input rolls back the complete feed scope set"
    );
    authority
        .authority
        .write(vec![owner], vec![])
        .await
        .unwrap();
    backend.command(session.clone(), input).await.unwrap();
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
    // The caller gives up its claim when it loses its own listener, so only the service's
    // listener is disconnected below.
    let mut caller_listener = listeners(&admin).await;
    caller_listener.retain(|pid| !service_listeners.contains(pid));
    assert_eq!(caller_listener.len(), 1);
    // Hold the real initial pending-page SELECT, then cancel that actual PG statement. No
    // application hook or transport timeout substitutes for the failed durable read.
    let mut blocked_page = admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE ironloom.authorization_outbox IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocked_page)
        .await
        .unwrap();
    let page_blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocked_page)
        .await
        .unwrap();
    let maintenance = backend.start_maintenance().await.unwrap();
    let page_reader = tokio::time::timeout(HUNG, async { loop {
        let reader: Option<i32> = sqlx::query_scalar("SELECT pid FROM pg_stat_activity WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)) AND query LIKE 'SELECT operation_id,body FROM ironloom.authorization_outbox%' LIMIT 1").bind(page_blocker).fetch_optional(&admin).await.unwrap();
        if let Some(reader) = reader { break reader; }
        tokio::time::sleep(LOCK_OBSERVATION_INTERVAL).await;
    }}).await.expect("the actual startup finite read must be blocked before cancellation");
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT pg_cancel_backend($1)")
            .bind(page_reader)
            .fetch_one(&admin)
            .await
            .unwrap()
    );
    tokio::time::timeout(HUNG, async {
        loop {
            let active: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid=$1 AND state='active')",
            )
            .bind(page_reader)
            .fetch_one(&admin)
            .await
            .unwrap();
            if !active {
                break;
            }
            tokio::time::sleep(LOCK_OBSERVATION_INTERVAL).await;
        }
    })
    .await
    .expect("PG confirms the canceled statement stopped while its table is still held");
    blocked_page.rollback().await.unwrap();
    // Real shared-listener reconnection is the only recovery wake. No outbox row/change is
    // committed between the failed read and this wake; receipt events come from recovery itself.
    disconnect_listeners_except(&admin, &caller_listener).await;
    applied(store, "maintenance-startup-worker").await;
    assert!(
        !maintenance.is_finished(),
        "a failed finite read must recover on the shared wake, not terminate or run a timer"
    );
    // The same actual enqueue after registration is recovered by its event. The original caller
    // cannot perform the FGA write because its distinct pool always fails durable admission.
    assert!(launch("maintenance-event-worker").await.unwrap().is_err());
    applied(store, "maintenance-event-worker").await;
    // Disconnect the existing shared listener. Its reconnect catches up without another outbox
    // event; no maintenance status timer or new health monitor is involved.
    disconnect_listeners_except(&admin, &caller_listener).await;
    assert!(
        launch("maintenance-reconnect-worker")
            .await
            .unwrap()
            .is_err()
    );
    applied(store, "maintenance-reconnect-worker").await;

    let original = launch("maintenance-held-worker");
    tokio::time::timeout(HUNG, authority.scheduler_gate.entered.notified())
        .await
        .unwrap();
    // The actual stock-FGA effect is applied, but its owner still holds the result before receipt.
    backend.close_subscriptions();
    assert!(
        !maintenance.is_finished(),
        "shutdown cannot abort the admitted original write/receipt"
    );
    authority.scheduler_gate.release.notify_one();
    tokio::time::timeout(HUNG, maintenance)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let _ = tokio::time::timeout(HUNG, original).await.unwrap().unwrap();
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
    let cursor = ChangeCursor {
        scope: ChangeScope::Installation(
            InstallationId::new(store.installation().await.unwrap().0.as_str()).unwrap(),
        ),
        sequence: 0,
    };
    let committed = store.changes(&cursor, CHANGE_PAGE_LIMIT).await.unwrap();
    let count = |operation: &str| {
        committed.iter().filter(|event| matches!(&event.change, Change::GrantIntentChanged { operation: actual } if actual.as_str() == operation)).count()
    };
    assert_eq!(
        count(conversation.session.conversation_id.as_str()),
        2,
        "actual conversation parent enqueue and completion, no receipt replay writes"
    );
    assert_eq!(
        count(claim.assignment_id.as_str()),
        2,
        "actual assignment parent enqueue and completion"
    );
    for worker in [
        "maintenance-startup-worker",
        "maintenance-event-worker",
        "maintenance-reconnect-worker",
        "maintenance-held-worker",
    ] {
        assert_eq!(
            count(worker),
            3,
            "one actual worker enqueue, admission and confirmed receipt"
        );
    }
    assert_eq!(committed.iter().filter(|event| matches!(&event.change, Change::GrantIntentChanged {operation} if operation.as_str().starts_with("credential:"))).count(), 3, "fixture public credential creation commits its exact enqueue/admission/receipt events");
    assert_eq!(
        backend.recover_grants().await.unwrap(),
        0,
        "completed originals are not admitted again"
    );
    assert_eq!(
        store
            .changes(&cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .len(),
        committed.len(),
        "completed replay emits no phantom change"
    );
    // A new original is positively never admitted by the direct caller. Hold the actual event
    // head during recovery admission, then stop/revoke before releasing that same SQL wait.
    let blocked_worker = "maintenance-admission-guard-worker";
    assert!(launch(blocked_worker).await.unwrap().is_err());
    let mut original = store
        .resource_grants("role_worker", &id(blocked_worker))
        .await
        .unwrap();
    assert_eq!(
        original
            .intent(&id(blocked_worker))
            .await
            .unwrap()
            .unwrap()
            .disposition,
        GrantDisposition::Prepared,
        "the actual original enqueue must exist before admission is blocked"
    );
    drop(original);
    for stop_during_wait in [false, true] {
        let recovering = FactoryBackend::new(
            store.clone(),
            auth.clone(),
            authority.clone(),
            infrastructure.clone(),
        )
        .await
        .unwrap();
        let mut head = admin.begin().await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *head)
            .await
            .unwrap();
        sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
            .bind(serde_json::to_string(&installation_scope).unwrap())
            .fetch_one(&mut *head)
            .await
            .unwrap();
        let recovery = tokio::spawn({
            let recovering = recovering.clone();
            async move { recovering.recover_grants().await }
        });
        tokio::time::timeout(HUNG, async { loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)) AND query LIKE '%ironloom.change_heads%')")
                .bind(pid).fetch_one(&admin).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(LOCK_OBSERVATION_INTERVAL).await;
        }}).await.expect("actual original admission must reach the blocked event head");
        let owner = Relationship::new(
            format!("operator:{}", session.operator_id.as_str()),
            "owner",
            format!("project:{}", project.as_str()),
        )
        .unwrap();
        if stop_during_wait {
            recovering.close_subscriptions();
        } else {
            authority
                .authority
                .write(vec![], vec![owner.clone()])
                .await
                .unwrap();
        }
        head.commit().await.unwrap();
        let recovery_result = tokio::time::timeout(HUNG, recovery).await.unwrap().unwrap();
        let mut original = store
            .resource_grants("role_worker", &id(blocked_worker))
            .await
            .unwrap();
        let disposition = original
            .intent(&id(blocked_worker))
            .await
            .unwrap()
            .unwrap()
            .disposition;
        drop(original);
        let tuple = Relationship::new(
            format!("worker:{blocked_worker}"),
            "delegated",
            format!("assignment:{}", claim.assignment_id.as_str()),
        )
        .unwrap();
        let fga = reqwest::Client::new()
            .post(format!(
                "{}/stores/{}/read",
                authority.openfga,
                store
                    .get("authorization", &id("binding"))
                    .await
                    .unwrap()
                    .unwrap()
                    .body["store"]
                    .as_str()
                    .unwrap()
            ))
            .json(&json!({"tuple_key":serde_json::to_value(tuple).unwrap()}))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = fga.error_for_status().unwrap().json().await.unwrap();
        assert!(
            body["tuples"].as_array().unwrap().is_empty(),
            "no transport grant may follow the denied admission"
        );
        assert!(recovery_result.is_err());
        assert_eq!(
            disposition,
            GrantDisposition::Prepared,
            "post-head stop or revoked authority must roll back tentative admission"
        );
        let events = store.changes(&cursor, CHANGE_PAGE_LIMIT).await.unwrap();
        assert_eq!(events.iter().filter(|event| matches!(&event.change, Change::GrantIntentChanged {operation} if operation.as_str()==blocked_worker)).count(), 1,
            "denied admission rolls back its event; only original enqueue remains");
        if !stop_during_wait {
            authority
                .authority
                .write(vec![owner], vec![])
                .await
                .unwrap();
        }
    }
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
