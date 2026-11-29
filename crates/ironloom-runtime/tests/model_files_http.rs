use ironloom_core::*;
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome},
    live::{Authority, AuthorizationError, Relationship},
};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    backend::{BackendInfrastructure, FactoryBackend},
    http::{auth::AuthTransport, factory::FactoryTransport},
};
use ironloom_service::factory::*;
use ironloom_storage::{
    postgres::{Operation, Store},
    secrets::SecretCipher,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

struct Grants(AtomicBool);
impl Authority for Grants {
    fn check(&self, _: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async {
            if self.0.load(Ordering::SeqCst) {
                AuthorizationOutcome::Allowed
            } else {
                AuthorizationOutcome::Denied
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
fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
fn inventory() -> Value {
    json!({"inventory_id":"inventory", "model":{
        "repository_id":"huggingface:publisher/model","model_id":"publisher/model",
        "source":{"publisher":"publisher","host":"huggingface",
            "repository_url":"https://huggingface.co/publisher/model","revision":"exact-revision",
            "checksum":null,"access":"accessible","license":null},
        "architecture":null,"format":"gguf","quantization":null,"weight_bytes":"84","context_tokens":null},
        "download_id":"download","transfer_complete":true,"verification":"verified",
        "verified_manifest_hash":"manifest","verified_at_ms":"1","storage_available":true})
}
fn manifest(inventory: &Value) -> Value {
    json!({"inventory_id":inventory["inventory_id"],"source":inventory["model"]["source"],
        "manifest_hash":"manifest","files":[
            {"path":"b\nweights.gguf","bytes":"42","sha256":"b".repeat(64),"checksum_provenance":"computed"},
            {"path":"a weights.gguf","bytes":"42","sha256":"a".repeat(64),"checksum_provenance":"publisher_verified"}]})
}
async fn save(store: &Store, operator: &OperatorId, inventory: &Value, files: &Value) {
    let command = CommandId::new(uuid::Uuid::new_v4().to_string()).unwrap();
    let Operation::Write(mut batch) = store
        .begin(operator, &command, &json!({}), &id(command.as_str()))
        .await
        .unwrap()
    else {
        panic!("fresh fixture command")
    };
    for (kind, value) in [("inventory", inventory), ("inventory_files", files)] {
        let expected = store
            .get(kind, &id("inventory"))
            .await
            .unwrap()
            .map(|record| record.revision);
        batch
            .put(kind, &id("inventory"), None, None, expected, value)
            .await
            .unwrap();
    }
    batch.commit(&json!({})).await.unwrap();
}
async fn serve(
    backend: FactoryBackend,
    auth: Arc<AuthenticationBackend>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let routes = ironloom_runtime::http::factory::router(FactoryTransport::new(
        Arc::new(backend),
        AuthTransport::new(auth, &base).unwrap(),
    ));
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    (format!("{base}/api/v1/models/files"), server)
}
#[tokio::test]
#[ignore = "requires fresh PostgreSQL IRONLOOM_MODEL_FILES_TEST_DATABASE_URL; scripted authority and inventory only"]
async fn file_metadata_http_restarts_and_rechecks_current_scope_without_source_transfer() {
    let store = Store::connect(&std::env::var("IRONLOOM_MODEL_FILES_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    store
        .initialize(&id("model-files-fixture"), b"fixture-token")
        .await
        .unwrap();
    let grants = Arc::new(Grants(AtomicBool::new(true)));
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
                json!({"username":"files-owner","password":"fixture-password-only"}),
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
    let infrastructure = BackendInfrastructure {
        node_id: NodeId::new("files-node").unwrap(),
        providers: BTreeSet::new(),
        engines: vec![],
        devices: vec![],
        sandbox_available: false,
        projects_root: "/fixture/projects".into(),
    };
    let backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        grants.clone(),
        infrastructure.clone(),
    )
    .await
    .unwrap();
    backend
        .configure(
            login.session.clone(),
            serde_json::from_value(json!({
                "command_id":"explicit-source-account","project_id":null,"expected_revision":"1",
                "changes":{"source_accounts":[{"host":"huggingface","access":{"type":"anonymous"}}]}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let inventory = inventory();
    // Synthetic verified domain records only: no local model files or remote model bytes exist.
    save(
        &store,
        &login.session.operator_id,
        &inventory,
        &manifest(&inventory),
    )
    .await;
    let (endpoint, server) = serve(backend, auth.clone()).await;
    let client = reqwest::Client::new();
    let cookie = format!("ironloom_session={}", login.cookie_token());
    assert_eq!(
        client
            .get(&endpoint)
            .query(&[("inventory_id", "inventory"), ("limit", "1")])
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    for query in [
        vec![
            ("inventory_id", "inventory"),
            ("host", "huggingface"),
            ("limit", "1"),
        ],
        vec![("host", "huggingface"), ("limit", "1")],
        vec![("inventory_id", "inventory"), ("limit", "0")],
        vec![
            ("inventory_id", "inventory"),
            ("limit", "1"),
            ("unknown", "value"),
        ],
    ] {
        assert_eq!(
            client
                .get(&endpoint)
                .header("cookie", &cookie)
                .query(&query)
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::BAD_REQUEST
        );
    }
    let response = client
        .get(&endpoint)
        .header("cookie", &cookie)
        .query(&[("inventory_id", "inventory"), ("limit", "1")])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let first: ModelFilesPage = response.json().await.unwrap();
    assert_eq!(first.files[0].path, "a weights.gguf");
    let cursor = first.next_after.as_ref().unwrap().as_str().to_owned();
    server.abort();
    let _ = server.await;
    let backend = FactoryBackend::new(store.clone(), auth.clone(), grants.clone(), infrastructure)
        .await
        .unwrap();
    let (endpoint, server) = serve(backend.clone(), auth.clone()).await;
    let next_query = [
        ("inventory_id", "inventory"),
        ("limit", "1"),
        ("after", cursor.as_str()),
    ];
    let last: ModelFilesPage = client
        .get(&endpoint)
        .header("cookie", &cookie)
        .query(&next_query)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(last.files[0].path, "b\nweights.gguf");
    assert!(last.next_after.is_none());
    assert_eq!(last.inventory_id, Some(id("inventory")));
    let file = serde_json::to_value(&last.files[0]).unwrap();
    assert_eq!(
        file.as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>(),
        ["path", "bytes", "sha256", "checksum_provenance"]
            .into_iter()
            .map(String::from)
            .collect()
    );
    grants.0.store(false, Ordering::SeqCst);
    assert_eq!(
        client
            .get(&endpoint)
            .header("cookie", &cookie)
            .query(&next_query)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    grants.0.store(true, Ordering::SeqCst);
    let mut wrong_manifest = manifest(&inventory);
    wrong_manifest["manifest_hash"] = json!("different");
    save(
        &store,
        &login.session.operator_id,
        &inventory,
        &wrong_manifest,
    )
    .await;
    assert_eq!(
        client
            .get(&endpoint)
            .header("cookie", &cookie)
            .query(&next_query)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    let mut unavailable = inventory.clone();
    unavailable["storage_available"] = json!(false);
    save(
        &store,
        &login.session.operator_id,
        &unavailable,
        &manifest(&inventory),
    )
    .await;
    assert_eq!(
        client
            .get(&endpoint)
            .header("cookie", &cookie)
            .query(&next_query)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    let mut unverified = inventory.clone();
    unverified["verification"] = json!("pending");
    unverified["verified_at_ms"] = Value::Null;
    unverified["verified_manifest_hash"] = Value::Null;
    save(
        &store,
        &login.session.operator_id,
        &unverified,
        &manifest(&inventory),
    )
    .await;
    assert_eq!(
        client
            .get(&endpoint)
            .header("cookie", &cookie)
            .query(&next_query)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    save(
        &store,
        &login.session.operator_id,
        &inventory,
        &manifest(&inventory),
    )
    .await;
    backend.configure(login.session.clone(),serde_json::from_value(json!({
        "command_id":"remove-source-account","project_id":null,"expected_revision":"2","changes":{"source_accounts":[]}
    })).unwrap()).await.unwrap();
    assert_eq!(
        client
            .get(&endpoint)
            .header("cookie", &cookie)
            .query(&next_query)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    backend.configure(login.session.clone(),serde_json::from_value(json!({
        "command_id":"restore-explicit-account","project_id":null,"expected_revision":"3","changes":{"source_accounts":[{"host":"huggingface","access":{"type":"anonymous"}}]}
    })).unwrap()).await.unwrap();
    assert_eq!(
        client
            .get(&endpoint)
            .header("cookie", &cookie)
            .query(&next_query)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .get(&endpoint)
            .header("cookie", &cookie)
            .query(&[("inventory_id", "inventory"), ("limit", "1")])
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    auth.logout(login.session).await.unwrap();
    assert_eq!(
        client
            .get(&endpoint)
            .header("cookie", &cookie)
            .query(&next_query)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    server.abort();
    let _ = server.await;
    store.close().await;
}
