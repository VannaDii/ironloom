use ironloom_core::*;
use ironloom_policy::live::OpenFga;
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    authorization::LiveAuthority,
    backend::{BackendInfrastructure, FactoryBackend},
    http::{auth::AuthTransport, factory::FactoryTransport},
};
use ironloom_service::factory::*;
use ironloom_storage::{postgres::Store, secrets::SecretCipher};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

#[tokio::test]
#[ignore = "requires fresh IRONLOOM_ENROLLMENT_TEST_DATABASE_URL and stock IRONLOOM_TEST_OPENFGA_URL"]
async fn first_authenticated_setup_enrolls_only_its_configured_node_before_first_project() {
    let store = Store::connect(&std::env::var("IRONLOOM_ENROLLMENT_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let installation = ActorId::new(format!("enrollment-{}", uuid::Uuid::new_v4())).unwrap();
    store
        .initialize(&installation, b"initial-enrollment-token")
        .await
        .unwrap();
    let authority = Arc::new(
        LiveAuthority::open(
            store.clone(),
            OpenFga::new(std::env::var("IRONLOOM_TEST_OPENFGA_URL").unwrap(), None).unwrap(),
        )
        .await
        .unwrap(),
    );
    let auth = Arc::new(
        AuthenticationBackend::new(
            store.clone(),
            authority.clone(),
            SecretCipher::new(&[9; 32]),
            BTreeMap::new(),
        )
        .await
        .unwrap(),
    );
    let root = tempfile::tempdir().unwrap();
    let node = NodeId::new("configured-service").unwrap();
    let backend = Arc::new(
        FactoryBackend::new(
            store.clone(),
            auth.clone(),
            authority,
            BackendInfrastructure {
                node_id: node.clone(),
                projects_root: root.path().into(),
                providers: Default::default(),
                engines: vec![],
                devices: vec![],
                sandbox_available: false,
            },
        )
        .await
        .unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let transport = AuthTransport::new(auth, &base).unwrap();
    let routes = ironloom_runtime::http::auth::router(transport.clone()).merge(
        ironloom_runtime::http::factory::router(FactoryTransport::new(backend, transport)),
    );
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, routes)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let client = Client::new();
    let registration = client
        .post(format!("{base}/api/v1/auth/register"))
        .header("x-ironloom-setup-token", "initial-enrollment-token")
        .json(&json!({"username":"first-owner","password":"fixture-password-only"}))
        .send()
        .await
        .unwrap();
    assert_eq!(registration.status(), StatusCode::OK);
    let cookie = registration
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap())
        .collect::<Vec<_>>()
        .join("; ");
    let csrf = registration.headers()["x-ironloom-csrf"]
        .to_str()
        .unwrap()
        .to_owned();
    let owner: AuthenticatedSession = registration.json().await.unwrap();
    let post = |path: &str, body: &Value| {
        client
            .post(format!("{base}{path}"))
            .header("cookie", &cookie)
            .header("x-ironloom-csrf", &csrf)
            .json(body)
    };
    assert_eq!(
        post(
            "/api/v1/auth/bootstrap",
            &json!({"token":"initial-enrollment-token"})
        )
        .send()
        .await
        .unwrap()
        .status(),
        StatusCode::OK
    );
    let setup = json!({"command_id":"explicit-setup","project_id":null,"expected_revision":"1","changes":{"setup":{"git_identity":{"name":"Provisioned Operator","email":"operator@example.invalid"},"lesson_handling":"project_only","delivery_confirmed":true,"publish_branch":false,"merge":false,"deploy":false}}});
    assert_eq!(
        post("/api/v1/configuration", &setup)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let project = json!({"command_id":"first-project","name":"First project","repository":null,"source_credential_id":null});
    assert_eq!(
        post("/api/v1/projects", &project)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(store.node_enrollment(&node).await.unwrap().is_none());
    let enrollment = json!({"command_id":"enroll-current","node_id":node,"host_id":"provisioned-host","public_key":"provisioned-public-key","key_access_ref":"wrapped-key-reference","protocol_revision":"1"});
    assert_eq!(
        client
            .post(format!("{base}/api/v1/nodes"))
            .json(&enrollment)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .post(format!("{base}/api/v1/nodes"))
            .header("cookie", &cookie)
            .json(&enrollment)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let mut other = enrollment.clone();
    other["node_id"] = json!("remote-node");
    assert_eq!(
        post("/api/v1/nodes", &other).send().await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let other_user = post(
        "/api/v1/auth/register",
        &json!({"username":"ordinary-member","password":"fixture-password-only"}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(other_user.status(), StatusCode::OK);
    let other_cookie = other_user
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap())
        .collect::<Vec<_>>()
        .join("; ");
    let other_csrf = other_user.headers()["x-ironloom-csrf"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        client
            .post(format!("{base}/api/v1/nodes"))
            .header("cookie", other_cookie)
            .header("x-ironloom-csrf", other_csrf)
            .json(&enrollment)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let response = post("/api/v1/nodes", &enrollment).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let enrolled: ironloom_storage::factory::NodeEnrollment = response.json().await.unwrap();
    assert_eq!(enrolled.node_id, node);
    assert_eq!(enrolled.installation_id.as_str(), installation.as_str());
    assert_eq!(enrolled.approved_by, owner.operator_id);
    assert_eq!(enrolled.public_key.as_str(), "provisioned-public-key");
    assert_eq!(
        post("/api/v1/nodes", &enrollment)
            .send()
            .await
            .unwrap()
            .json::<ironloom_storage::factory::NodeEnrollment>()
            .await
            .unwrap(),
        enrolled
    );
    let mut changed = enrollment.clone();
    changed["host_id"] = json!("other-host");
    assert_eq!(
        post("/api/v1/nodes", &changed)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    changed["command_id"] = json!("replace-node");
    assert_eq!(
        post("/api/v1/nodes", &changed)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        store.node_enrollment(&node).await.unwrap().unwrap(),
        enrolled
    );
    let response = post("/api/v1/projects", &project).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let created: ProjectSummary = response.json().await.unwrap();
    assert_eq!(created.owner_node, node);
    assert_eq!(created.storage, ProjectStorageState::Available);
    let current = client
        .get(format!(
            "{base}/api/v1/native/connections/{}",
            node.as_str()
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(current.status(), StatusCode::OK);
    assert_eq!(
        current
            .json::<NativeConnectionState>()
            .await
            .unwrap()
            .status,
        NativeConnectionStatus::Disconnected
    );
    assert_eq!(
        client
            .get(format!("{base}/api/v1/native/connections/remote-node"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    stop.send(()).unwrap();
    server.await.unwrap();
    store.close().await;
}
