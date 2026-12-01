//! Explicit installation policy persistence; scripted discovery never executes a device or engine.
use super::*;
use ironloom_storage::postgres::changes::{CHANGE_PAGE_LIMIT, ChangeScope};

const HEAD_WAIT: Duration = Duration::from_millis(100);
const ACTION_BOUND: Duration = Duration::from_secs(5);
fn policy(pool: &str) -> Value {
    json!({"pool_id":pool,"headroom_bytes":"0","concurrency":"3","observation_max_age_ms":"900"})
}
fn command(name: &str, revision: u64, policies: Value) -> ConfigurationCommand {
    decode(
        json!({"command_id":name,"project_id":null,"expected_revision":revision.to_string(),"changes":{"pool_policies":policies}}),
    )
}
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; scripted discovery and actual configuration HTTP only"]
async fn shared_pool_policy_http_persists_only_canonical_installation_values_and_replays() {
    let (fixture, database) = fresh_fixture(120_000).await;
    let grant = database
        .auth
        .login(decode(
            json!({"username":"resource-owner","password":"fixture-password-only"}),
        ))
        .await
        .unwrap();
    let transport = ironloom_runtime::http::auth::AuthTransport::new(
        database.auth.clone(),
        "http://localhost/factory/",
    )
    .unwrap();
    let router = axum::Router::new().nest(
        "/factory",
        ironloom_runtime::http::factory::router(
            ironloom_runtime::http::factory::FactoryTransport::new(
                fixture.backend.clone(),
                transport,
            ),
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/factory/api/v1/configuration",
        listener.local_addr().unwrap()
    );
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let http = reqwest::Client::new();
    let cookie = format!("ironloom_session={}", grant.cookie_token());
    let post = |body: Value| {
        http.post(&endpoint)
            .header("cookie", &cookie)
            .header("x-ironloom-csrf", grant.csrf_token())
            .json(&body)
            .send()
    };
    let catalog = catalog_state(&fixture.store).await;
    let applied = serde_json::to_value(command("pool-install", 2, json!([policy("gpu")]))).unwrap();
    let response = post(applied.clone()).await.unwrap();
    assert_eq!(response.status(), 200);
    let saved: ConfigurationSnapshot = response.json().await.unwrap();
    assert_eq!(saved.revision, Counter::new(3));
    assert_eq!(
        serde_json::to_value(&saved.pool_policies).unwrap(),
        json!([policy("gpu")])
    );
    assert_eq!(
        catalog_state(&fixture.store).await,
        catalog,
        "saving policy cannot change capacity or ownership"
    );
    let installed = http
        .get(&endpoint)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json::<ConfigurationSnapshot>()
        .await
        .unwrap();
    assert_eq!(installed.pool_policies, saved.pool_policies);
    let scope = ChangeScope::Installation(InstallationId::new("installation").unwrap());
    let cursor = catalog_events::cursor(&fixture.store, scope).await;
    assert_eq!(
        post(applied.clone())
            .await
            .unwrap()
            .json::<ConfigurationSnapshot>()
            .await
            .unwrap(),
        saved
    );
    assert!(
        fixture
            .store
            .changes(&cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .is_empty()
    );
    for policies in [
        json!([policy("unknown")]),
        json!([policy("gpu"), policy("gpu")]),
    ] {
        let response = post(json!({"command_id":"invalid-pool","project_id":null,"expected_revision":"3","changes":{"pool_policies":policies}})).await.unwrap();
        assert_eq!(response.status(), 400);
    }
    assert_eq!(post(json!({"command_id":"project-policy","project_id":"unrelated","expected_revision":"1","changes":{"pool_policies":[policy("gpu")]}})).await.unwrap().status(), 400);
    assert_eq!(
        post(serde_json::to_value(command("stale-policy", 2, json!([]))).unwrap())
            .await
            .unwrap()
            .status(),
        409
    );
    assert!(
        fixture
            .store
            .changes(&cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .is_empty()
    );
    // Discovery aliases/partitions are valid metadata but never independent policy authorities.
    let mut aliases = catalog.1.clone();
    let mut alias = aliases["ledger"]["devices"][0].clone();
    alias["evidence"]["view_id"] = json!("alias");
    aliases["ledger"]["devices"]
        .as_array_mut()
        .unwrap()
        .push(alias);
    let mut partition = aliases["ledger"]["devices"][0].clone();
    partition["evidence"]["view_id"] = json!("partition");
    partition["evidence"]["hardware_key"] = json!("nvidia:partition");
    partition["evidence"]["parent_id"] = json!("gpu");
    aliases["ledger"]["devices"]
        .as_array_mut()
        .unwrap()
        .push(partition);
    save_resource_fixture(&fixture.store, &aliases).await;
    for pool in ["alias", "partition"] {
        assert_eq!(
            post(serde_json::to_value(command(pool, 3, json!([policy(pool)]))).unwrap())
                .await
                .unwrap()
                .status(),
            400
        );
    }
    // An already applied command is replay, not rediscovery or revalidation of the old selection.
    let mut absent = aliases.clone();
    absent["ledger"]["devices"] = json!([]);
    absent["ledger"]["pools"] = json!([]);
    save_resource_fixture(&fixture.store, &absent).await;
    assert_eq!(
        post(applied)
            .await
            .unwrap()
            .json::<ConfigurationSnapshot>()
            .await
            .unwrap(),
        saved
    );
    let removed = post(serde_json::to_value(command("remove-pool", 3, json!([]))).unwrap())
        .await
        .unwrap();
    assert_eq!(removed.status(), 200);
    assert!(
        removed
            .json::<ConfigurationSnapshot>()
            .await
            .unwrap()
            .pool_policies
            .is_empty()
    );
    assert_eq!(catalog_state(&fixture.store).await.1, absent);
    stop.send(()).unwrap();
    server.await.unwrap();
    database.cleanup(fixture).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual held event head and authority/session loss"]
async fn shared_pool_policy_head_wait_rechecks_manage_and_session_without_catalog_mutation() {
    let (fixture, database) = fresh_fixture(120_000).await;
    for expired_session in [false, true] {
        let before = fixture
            .backend
            .configuration(fixture.session.clone(), None)
            .await
            .unwrap();
        let catalog = catalog_state(&fixture.store).await;
        let scope = ChangeScope::Installation(InstallationId::new("installation").unwrap());
        let cursor = catalog_events::cursor(&fixture.store, scope.clone()).await;
        let session = if expired_session {
            let session_id = id("pool-policy-expiry");
            let expiry = fixture
                .store
                .save_session(
                    &session_id,
                    &fixture.session.operator_id,
                    b"pool-policy-session",
                    b"pool-policy-csrf",
                    "local",
                    2,
                )
                .await
                .unwrap();
            AuthenticatedSession::new(AuthenticatedSessionData {
                operator_id: fixture.session.operator_id.clone(),
                session_id,
                method: LoginMethod::Local,
                expires_at_ms: Counter::new(expiry),
            })
            .unwrap()
        } else {
            fixture.session.clone()
        };
        let mut held = database.pool.begin().await.unwrap();
        let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *held)
            .await
            .unwrap();
        sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
            .bind(serde_json::to_string(&scope).unwrap())
            .fetch_one(&mut *held)
            .await
            .unwrap();
        let action = fixture.backend.configure(
            session.clone(),
            command(
                if expired_session {
                    "session-loss"
                } else {
                    "manage-loss"
                },
                before.revision.get(),
                json!([policy("gpu")]),
            ),
        );
        let revoke = async {
            if expired_session {
                sqlx::query("SELECT pg_sleep(GREATEST(EXTRACT(EPOCH FROM expires_at-clock_timestamp())+0.05,0)::double precision) FROM ironloom.sessions WHERE session_id=$1").bind(session.session_id.as_str()).execute(&mut *held).await.unwrap();
            } else {
                sqlx::query("SELECT pg_sleep($1)")
                    .bind(HEAD_WAIT.as_secs_f64())
                    .execute(&mut *held)
                    .await
                    .unwrap();
            }
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND query LIKE '%ironloom.change_heads%')").bind(blocker).fetch_one(&mut *held).await.unwrap();
            assert!(
                blocked,
                "the configuration action must actually wait at its owning event head"
            );
            if !expired_session {
                fixture.grants.deny_manage.store(true, Ordering::SeqCst);
            }
            held.commit().await.unwrap();
        };
        let (result, ()) =
            tokio::time::timeout(ACTION_BOUND, async { tokio::join!(action, revoke) })
                .await
                .unwrap();
        assert!(
            matches!(result, Err(ServiceError::Authentication(_))),
            "post-wait authority loss must roll back: {result:?}"
        );
        fixture.grants.deny_manage.store(false, Ordering::SeqCst);
        assert!(
            fixture
                .store
                .changes(&cursor, CHANGE_PAGE_LIMIT)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(catalog_state(&fixture.store).await, catalog);
        if !expired_session {
            assert_eq!(
                fixture
                    .backend
                    .configuration(fixture.session.clone(), None)
                    .await
                    .unwrap(),
                before
            );
        }
    }
    database.cleanup(fixture).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; metadata reservations only, no model load"]
async fn shared_pool_policy_save_and_removal_preserve_original_uncertain_reservations() {
    let (fixture, database) = fresh_fixture(120_000).await;
    let binding = fixture.case("policy-reservation", "4096").await;
    let admission = fixture
        .backend
        .reserve_engine(&binding, &requirements())
        .await
        .unwrap();
    fixture.backend.engine_uncertain(&admission).await.unwrap();
    let catalog = catalog_state(&fixture.store).await;
    assert!(
        !catalog.1["ledger"]["reservations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(catalog.1["ledger"]["residents"][0]["state"], "uncertain");
    let current = fixture
        .backend
        .configuration(fixture.session.clone(), None)
        .await
        .unwrap();
    let saved = fixture
        .backend
        .configure(
            fixture.session.clone(),
            command(
                "policy-with-uncertain",
                current.revision.get(),
                json!([policy("gpu")]),
            ),
        )
        .await
        .unwrap();
    assert_eq!(catalog_state(&fixture.store).await, catalog);
    let project = fixture
        .backend
        .configuration(
            fixture.session.clone(),
            Some(binding.claim.project_id.clone()),
        )
        .await
        .unwrap();
    assert_eq!(project.pool_policies, saved.pool_policies);
    let removed = fixture
        .backend
        .configure(
            fixture.session.clone(),
            command("remove-with-uncertain", saved.revision.get(), json!([])),
        )
        .await
        .unwrap();
    assert!(removed.pool_policies.is_empty());
    assert_eq!(catalog_state(&fixture.store).await, catalog);
    database.cleanup(fixture).await;
}
