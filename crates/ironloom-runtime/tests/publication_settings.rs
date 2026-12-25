use ironloom_core::*;
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome, Permission},
    live::{Authority, AuthorizationError, Relationship},
};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    backend::{BackendInfrastructure, FactoryBackend},
    http::{auth::AuthTransport, factory::FactoryTransport},
};
use ironloom_service::factory::Authentication;
use ironloom_storage::{
    postgres::{
        Operation, Store,
        changes::{ChangeCursor, ChangeScope},
    },
    secrets::SecretCipher,
};
use ironloom_test_support::TestDatabase;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Default)]
struct Grants {
    deny_manage: AtomicBool,
    deny_destination: AtomicBool,
}
impl Authority for Grants {
    fn check(&self, request: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async move {
            if (request.permission == Permission::Manage && self.deny_manage.load(Ordering::SeqCst))
                || (request.permission == Permission::ReplaceCredential
                    && self.deny_destination.load(Ordering::SeqCst))
            {
                AuthorizationOutcome::Denied
            } else {
                AuthorizationOutcome::Allowed
            }
        })
    }
    fn write(
        &self,
        _: Vec<Relationship>,
        _: Vec<Relationship>,
    ) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async { Ok(()) })
    }
    fn bootstrap(&self, _: OperatorId) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async { Ok(()) })
    }
}
fn id(text: &str) -> ActorId {
    ActorId::new(text).unwrap()
}
fn command(name: &str, revision: u64, changes: Value) -> Value {
    json!({"command_id":name,"project_id":"publication-project","expected_revision":revision.to_string(),"changes":changes})
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn project_publication_http_persists_exact_selection_replay_conflicts_clear_and_current_authority()
 {
    let database = TestDatabase::create().await;
    let store = Store::connect(&database.url()).await.unwrap();
    store
        .initialize(&id("publication-fixture"), b"fixture-token")
        .await
        .unwrap();
    let grants = Arc::new(Grants::default());
    let auth = Arc::new(
        AuthenticationBackend::new(
            store.clone(),
            grants.clone(),
            SecretCipher::new(&[7; 32]),
            BTreeMap::new(),
        )
        .await
        .unwrap(),
    );
    let login = auth
        .register(
            serde_json::from_value(
                json!({"username":"publication-owner","password":"fixture-password-only"}),
            )
            .unwrap(),
            None,
            Some("fixture-token"),
        )
        .await
        .unwrap();
    auth.bootstrap(
        login.session.clone(),
        serde_json::from_value(json!({"token":"fixture-token"})).unwrap(),
    )
    .await
    .unwrap();
    let Operation::Write(mut batch) = store
        .begin(
            &login.session.operator_id,
            &CommandId::new("project-seed").unwrap(),
            &json!({}),
            &id("seed"),
        )
        .await
        .unwrap()
    else {
        panic!("fresh seed")
    };
    batch
        .create_project(
            &ProjectId::new("publication-project").unwrap(),
            "Publication fixture",
            None,
        )
        .await
        .unwrap();
    batch.commit(&json!({})).await.unwrap();
    let backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        grants.clone(),
        BackendInfrastructure {
            node_id: NodeId::new("publication-node").unwrap(),
            providers: BTreeSet::new(),
            engines: vec![],
            devices: vec![],
            sandbox_available: false,
            projects_root: "/fixture/projects".into(),
        },
    )
    .await
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let routes = ironloom_runtime::http::factory::router(FactoryTransport::new(
        Arc::new(backend),
        AuthTransport::new(auth, &base).unwrap(),
    ));
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let client = reqwest::Client::new();
    let endpoint = format!("{base}/api/v1/configuration");
    let cookie = format!("ironloom_session={}", login.cookie_token());
    let request = |value: Value| {
        client
            .post(&endpoint)
            .header("cookie", &cookie)
            .header("origin", &base)
            .header("x-ironloom-csrf", login.csrf_token())
            .json(&value)
    };
    let initial: Value = client
        .get(&endpoint)
        .query(&[("project_id", "publication-project")])
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        initial["publication"].is_null(),
        "an unconfigured project has no implicit publication target"
    );
    let destination = json!({"destination":{"repository":"owner/output","credential_id":"publication-credential","branch":"delivery/task","base_branch":"main"}});
    let save = command("select-publication", 1, json!({"publication":destination}));
    grants.deny_manage.store(true, Ordering::SeqCst);
    assert_eq!(request(save.clone()).send().await.unwrap().status(), 403);
    grants.deny_manage.store(false, Ordering::SeqCst);
    grants.deny_destination.store(true, Ordering::SeqCst);
    assert_eq!(request(save.clone()).send().await.unwrap().status(), 403);
    grants.deny_destination.store(false, Ordering::SeqCst);
    let saved: Value = request(save.clone())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved["publication"], destination);
    assert_eq!(saved["revision"], "2");
    let replay: Value = request(save.clone())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved, replay);
    let mut changed = save.clone();
    changed["changes"]["publication"]["destination"]["repository"] = json!("other/output");
    assert_eq!(request(changed).send().await.unwrap().status(), 409);
    assert_eq!(
        request(command("stale", 1, json!({"publication":destination})))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    grants.deny_manage.store(true, Ordering::SeqCst);
    assert_eq!(
        request(save).send().await.unwrap().status(),
        403,
        "replay checks current Manage"
    );
    grants.deny_manage.store(false, Ordering::SeqCst);
    grants.deny_destination.store(true, Ordering::SeqCst);
    let mut redirected = destination.clone();
    redirected["destination"]["repository"] = json!("different/output");
    assert_eq!(
        request(command("redirect", 2, json!({"publication":redirected})))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    grants.deny_destination.store(false, Ordering::SeqCst);
    let retained: Value = request(command("unrelated", 2, json!({"device_preferences":[]})))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(retained["publication"], destination);
    let cleared: Value = request(command(
        "clear",
        3,
        json!({"publication":{"destination":null}}),
    ))
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    assert!(cleared["publication"]["destination"].is_null());
    let changes = store
        .changes(
            &ChangeCursor {
                scope: ChangeScope::Project(ProjectId::new("publication-project").unwrap()),
                sequence: 0,
            },
            100,
        )
        .await
        .unwrap();
    assert_eq!(
        changes.len(),
        3,
        "denial/conflict/replay cannot publish config events"
    );
    server.abort();
    let _ = server.await;
    store.close().await;
}
