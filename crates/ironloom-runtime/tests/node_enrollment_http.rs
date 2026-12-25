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
use ironloom_test_support::{GrantHook, TestDatabase, TestOpenFga};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
async fn first_authenticated_setup_enrolls_only_its_configured_node_before_first_project() {
    let database = TestDatabase::create().await;
    let openfga = TestOpenFga::start(GrantHook::Installed).await;
    let store = Store::connect(&database.url()).await.unwrap();
    let installation = ActorId::new(format!("enrollment-{}", uuid::Uuid::new_v4())).unwrap();
    store
        .initialize(&installation, b"initial-enrollment-token")
        .await
        .unwrap();
    let authority = Arc::new(
        LiveAuthority::open(store.clone(), OpenFga::new(openfga.url(), None).unwrap())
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
    let backend = FactoryBackend::new(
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
    .unwrap();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let reader = Arc::new(EnrollmentMetadata::default());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let composition = backend
        .start_local_resources_deferred(root.path().into(), vec![], reader.clone())
        .await
        .unwrap();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let backend = composition.backend();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let backend = Arc::new(backend);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let before_enrollment_clone = backend.clone();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut discovery = store
        .subscribe_current_changes(
            ironloom_storage::postgres::changes::ChangeScope::ResourceObserver(
                HostId::new("provisioned-host").unwrap(),
            ),
        )
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let transport = AuthTransport::new(auth, &base).unwrap();
    let routes = ironloom_runtime::http::auth::router(transport.clone()).merge(
        ironloom_runtime::http::factory::router(FactoryTransport::new(backend.clone(), transport)),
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        assert_eq!(reader.bindings.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(reader.captures.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            backend
                .configuration(owner.clone(), None)
                .await
                .unwrap()
                .discovered_devices
                .is_empty()
        );
    }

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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let devices = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                discovery.next().await.unwrap();
                let current = before_enrollment_clone
                    .configuration(owner.clone(), None)
                    .await
                    .unwrap();
                if !current.discovered_devices.is_empty() {
                    break current.discovered_devices.clone();
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(reader.bindings.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(reader.captures.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            backend
                .configuration(owner.clone(), None)
                .await
                .unwrap()
                .discovered_devices,
            devices
        );
    }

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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    tokio::time::timeout(std::time::Duration::from_secs(5), composition.finish())
        .await
        .unwrap()
        .unwrap();
    store.close().await;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Default)]
struct EnrollmentMetadata {
    bindings: Arc<std::sync::atomic::AtomicUsize>,
    captures: Arc<std::sync::atomic::AtomicUsize>,
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ironloom_runtime::backend::LocalDeviceFactory for EnrollmentMetadata {
    fn bind(
        &self,
        enrollment: ironloom_storage::factory::NodeEnrollment,
    ) -> BoxFuture<'_, Result<Arc<ironloom_models::devices::native::NativeDevices>, ServiceError>>
    {
        Box::pin(async move {
            self.bindings
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(enrollment.node_id.as_str(), "configured-service");
            assert_eq!(enrollment.host_id.as_str(), "provisioned-host");
            Ok(Arc::new(
                ironloom_models::devices::native::NativeDevices::new(
                    enrollment.host_id.clone(),
                    ironloom_models::devices::native::Probe::Metal,
                    Arc::new(self.clone()),
                ),
            ))
        })
    }
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ironloom_models::devices::native::ProbeRunner for EnrollmentMetadata {
    fn configuration_binding(&self, probe: ironloom_models::devices::native::Probe) -> ActorId {
        assert_eq!(probe, ironloom_models::devices::native::Probe::Metal);
        ActorId::new("scripted-first-enrollment-metadata").unwrap()
    }
    fn read(
        &self,
        probe: ironloom_models::devices::native::Probe,
    ) -> BoxFuture<'_, Result<Vec<u8>, ironloom_models::providers::AdapterError>> {
        Box::pin(async move {
            assert_eq!(probe, ironloom_models::devices::native::Probe::Metal);
            self.captures
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(
                serde_json::to_vec(&json!({"devices":[{"registry_id":"17","ordinal":"0",
                "system_default":true,"has_unified_memory":false}],"host_memory":null}))
                .unwrap(),
            )
        })
    }
}
