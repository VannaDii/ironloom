use ironloom_core::*;
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome},
    live::{Authority, AuthorizationError, Relationship},
};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    backend::{BackendInfrastructure, FactoryBackend, LocalResources},
    http::{auth::AuthTransport, factory::FactoryTransport},
};
use ironloom_service::factory::*;
use ironloom_storage::{
    postgres::{Operation, Store},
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

use ironloom_models::{
    factory::{ModelCard, ModelSource, SourcePage, SourceQuery},
    providers::AdapterError,
    sources::downloads::{DownloadFile, FileCatalog},
};
use ironloom_runtime::{
    backend::SourceAccessBinding,
    source_downloads::{SourceCatalog, SourceCatalogs},
};
use std::sync::atomic::AtomicUsize;

struct Catalogs {
    mode: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
    grants: Arc<Grants>,
}
struct Catalog {
    mode: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
    grants: Arc<Grants>,
}
impl SourceCatalogs for Catalogs {
    fn catalog(&self, _: SourceAccessBinding) -> Result<Arc<dyn SourceCatalog>, AdapterError> {
        Ok(Arc::new(Catalog {
            mode: self.mode.clone(),
            calls: self.calls.clone(),
            grants: self.grants.clone(),
        }))
    }
}
impl FileCatalog for Catalog {
    fn files<'a>(
        &'a self,
        _: &'a ModelSource,
    ) -> BoxFuture<'a, Result<Vec<DownloadFile>, AdapterError>> {
        panic!("Assessment must not transfer files")
    }
    fn authorize(
        &self,
        _: reqwest::RequestBuilder,
    ) -> BoxFuture<'_, Result<reqwest::RequestBuilder, AdapterError>> {
        panic!("No transfer request")
    }
}
impl SourceCatalog for Catalog {
    fn search(&self, _: SourceQuery) -> BoxFuture<'_, Result<SourcePage, AdapterError>> {
        panic!("Assessment must not search")
    }
    fn metadata(&self, _: ActorId, _: ActorId) -> BoxFuture<'_, Result<ModelSource, AdapterError>> {
        panic!("Use exact card metadata")
    }
    fn card(
        &self,
        repository: ActorId,
        revision: ActorId,
    ) -> BoxFuture<'_, Result<ModelCard, AdapterError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(repository.as_str(), "huggingface:publisher/model");
            assert_eq!(revision.as_str(), "exact-revision");
            let mut card = inventory()["model"].clone();
            match self.mode.load(Ordering::SeqCst) {
                1 => card["source"]["host"] = json!("modelscope"),
                2 => card["source"]["revision"] = json!("later"),
                3 => card["repository_id"] = json!("huggingface:foreign/model"),
                4 => self.grants.0.store(false, Ordering::SeqCst),
                _ => {}
            }
            Ok(ironloom_core::validation::decode(&serde_json::to_vec(&card).unwrap()).unwrap())
        })
    }
}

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
    catalogs: Arc<dyn SourceCatalogs>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let routes = ironloom_runtime::http::factory::router(
        FactoryTransport::new(Arc::new(backend), AuthTransport::new(auth, &base).unwrap())
            .with_sources(catalogs),
    );
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    (format!("{base}/api/v1/models/files"), server)
}
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn file_metadata_http_restarts_and_rechecks_current_scope_without_source_transfer() {
    let database = TestDatabase::create().await;
    let store = Store::connect(&database.url()).await.unwrap();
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
    let root = tempfile::tempdir().unwrap();
    let capabilities = ironloom_core::validation::decode(&serde_json::to_vec(&json!({
        "engine":{"name":"llama.cpp","version":"pinned","backend":"cpu","configuration_hash":"configured"},
        "architectures":[],"formats":["gguf"],"quantizations":[],"streaming":true,"tools":false,
        "draft_models":"unknown","context_cache":"unknown","batching":"unknown","multi_gpu":"unknown","accelerators":[]
    })).unwrap()).unwrap();
    let resources = Arc::new(
        LocalResources::new(
            root.path().into(),
            vec![capabilities],
            vec![],
            vec![],
            Counter::new(1000),
        )
        .unwrap(),
    );
    let backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        grants.clone(),
        infrastructure.clone(),
    )
    .await
    .unwrap()
    .with_local_resources(resources.clone());
    backend
        .configure(
            login.session.clone(),
            serde_json::from_value(json!({
                "command_id":"explicit-source-account","project_id":null,"expected_revision":"1",
                "changes":{"source_accounts":[{"host":"huggingface","access":{"type":"anonymous"}}], "models":[{"profile_id":"selected", "provider":"local", "model_id":"publisher/model", "generation_controls":{"max_output_tokens":"128","max_duration_ms":"60000","repetition_window":"16"}, "billing":"local_estimate", "engine":{"name":"llama.cpp","version":"pinned","backend":"cpu","configuration_hash":"configured"}, "device_bindings":[], "local_binding":{"inventory_id":"inventory","weights":["a weights.gguf","b\nweights.gguf"],"options":{"context_tokens":"512","concurrency":"1","accelerators":[]}}}]}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let mode = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let catalogs: Arc<dyn SourceCatalogs> = Arc::new(Catalogs {
        mode: mode.clone(),
        calls: calls.clone(),
        grants: grants.clone(),
    });
    let inventory = inventory();
    // Synthetic verified domain records only: no local model files or remote model bytes exist.
    save(
        &store,
        &login.session.operator_id,
        &inventory,
        &manifest(&inventory),
    )
    .await;
    let (endpoint, server) = serve(backend.clone(), auth.clone(), catalogs.clone()).await;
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
    let inventory_endpoint = endpoint.replace("/files", "/inventory");
    let assessment_endpoint = endpoint.replace("/files", "/assessments");
    let installed: ModelInventoryPage = client
        .get(&inventory_endpoint)
        .header("cookie", &cookie)
        .query(&[("limit", "10")])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(installed.models.len(), 1);
    let assessment = json!({"inventory_id":"inventory", "context_tokens":"512", "concurrency":"1"});
    let result: Vec<EngineAssessment> = client
        .post(&assessment_endpoint)
        .header("cookie", &cookie)
        .header("origin", endpoint.split("/api/").next().unwrap())
        .header("x-ironloom-csrf", login.csrf_token())
        .json(&assessment)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(
        result[0].requirements.compatibility,
        ironloom_models::factory::Compatibility::Unknown
    );
    assert_eq!(result[0].fit.estimated_bytes, None);
    assert_eq!(result[0].fit.fits_after_idle_eviction, None);
    assert!(result[0].devices.is_empty());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "Inventory assessment uses saved metadata"
    );
    let source_assessment = json!({"host":"huggingface", "repository_id":"huggingface:publisher/model", "revision":"exact-revision", "profile_id":"selected", "context_tokens":"512", "concurrency":"1"});
    let source_result: Vec<EngineAssessment> = client
        .post(&assessment_endpoint)
        .header("cookie", &cookie)
        .header("origin", endpoint.split("/api/").next().unwrap())
        .header("x-ironloom-csrf", login.csrf_token())
        .json(&source_assessment)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        result[0].requirements.target_weight_bytes,
        Some(Counter::new(84))
    );
    assert_eq!(source_result[0].requirements.target_weight_bytes, None);
    assert_eq!(source_result[0].fit.estimated_bytes, None);
    assert_eq!(
        source_result[0].fit.qualification,
        ironloom_models::factory::BackendQualification::Unqualified
    );
    for mismatch in [1, 2, 3] {
        mode.store(mismatch, Ordering::SeqCst);
        assert_eq!(
            client
                .post(&assessment_endpoint)
                .header("cookie", &cookie)
                .header("origin", endpoint.split("/api/").next().unwrap())
                .header("x-ironloom-csrf", login.csrf_token())
                .json(&source_assessment)
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::CONFLICT
        );
    }
    mode.store(4, Ordering::SeqCst);
    assert_eq!(
        client
            .post(&assessment_endpoint)
            .header("cookie", &cookie)
            .header("origin", endpoint.split("/api/").next().unwrap())
            .header("x-ironloom-csrf", login.csrf_token())
            .json(&source_assessment)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    grants.0.store(true, Ordering::SeqCst);
    mode.store(0, Ordering::SeqCst);
    for invalid in [
        json!({"context_tokens":"512","concurrency":"1"}),
        json!({"inventory_id":"inventory","host":"huggingface","context_tokens":"512","concurrency":"1"}),
    ] {
        assert_eq!(
            client
                .post(&assessment_endpoint)
                .header("cookie", &cookie)
                .header("origin", endpoint.split("/api/").next().unwrap())
                .header("x-ironloom-csrf", login.csrf_token())
                .json(&invalid)
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::BAD_REQUEST
        );
    }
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
        .unwrap()
        .with_local_resources(resources);
    let (endpoint, server) = serve(backend.clone(), auth.clone(), catalogs.clone()).await;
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
    let installed: ModelInventoryPage = client
        .get(endpoint.replace("/files", "/inventory"))
        .header("cookie", &cookie)
        .query(&[("limit", "10")])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(installed.models[0].verification, ModelVerification::Pending);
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
    let hidden: ModelInventoryPage = client
        .get(endpoint.replace("/files", "/inventory"))
        .header("cookie", &cookie)
        .query(&[("limit", "10")])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        hidden.models.is_empty(),
        "Removed source access never exposes inventory metadata"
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
    backend.configure(login.session.clone(), serde_json::from_value(json!({
        "command_id":"explicit-failed-credential","project_id":null,"expected_revision":"4",
        "changes":{"source_accounts":[{"host":"huggingface","access":{"type":"credential","credential_id":"missing-credential"}}]}
    })).unwrap()).await.unwrap();
    let before = calls.load(Ordering::SeqCst);
    let failed = client
        .post(endpoint.replace("/files", "/assessments"))
        .header("cookie", &cookie)
        .header("origin", endpoint.split("/api/").next().unwrap())
        .header("x-ironloom-csrf", login.csrf_token())
        .json(&source_assessment)
        .send()
        .await
        .unwrap();
    assert!(!failed.status().is_success());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        before,
        "Explicit failed credential must never fall back to anonymous metadata"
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
