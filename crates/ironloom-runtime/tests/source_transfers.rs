use ironloom_core::{ActorId, BoxFuture, NodeId};
use ironloom_models::{
    factory::{ModelCard, ModelSource},
    providers::AdapterError,
    sources::downloads::{DownloadFile, DownloadFormat, DownloadLimits, FileCatalog},
};
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome},
    live::{Authority, AuthorityInvalidation, AuthorizationError, Relationship},
};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    backend::{BackendInfrastructure, FactoryBackend},
    downloads::{DOWNLOAD_KIND, DownloadAttempt, DownloadAttemptData, DownloadState},
    source_transfers::SourceTransfer,
};
use ironloom_service::factory::{Authentication, ModelInventoryItem, ModelVerification};
use ironloom_storage::{postgres::Store, secrets::SecretCipher};
use ironloom_test_support::TestDatabase;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Notify,
};

struct Grants(tokio::sync::watch::Sender<bool>);
struct Invalidations(tokio::sync::watch::Receiver<bool>);
impl AuthorityInvalidation for Invalidations {
    fn next(&mut self) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async {
            self.0
                .changed()
                .await
                .map_err(|_| AuthorizationError::Unavailable)
        })
    }
}
impl Authority for Grants {
    fn subscribe_invalidation(
        &self,
    ) -> BoxFuture<'_, Result<Box<dyn AuthorityInvalidation>, AuthorizationError>> {
        Box::pin(async {
            Ok(Box::new(Invalidations(self.0.subscribe())) as Box<dyn AuthorityInvalidation>)
        })
    }
    fn check(&self, _: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async {
            if *self.0.borrow() {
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
    fn bootstrap(
        &self,
        _: ironloom_core::OperatorId,
    ) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async { Ok(()) })
    }
}
struct Catalog {
    source: ModelSource,
    file: DownloadFile,
    cancel: Option<(ModelSource, DownloadFile)>,
}
impl FileCatalog for Catalog {
    fn files<'a>(
        &'a self,
        source: &'a ModelSource,
    ) -> BoxFuture<'a, Result<Vec<DownloadFile>, AdapterError>> {
        Box::pin(async move {
            if let Some((expected, file)) = &self.cancel
                && source == expected
            {
                return Ok(vec![file.clone()]);
            }
            if source != &self.source {
                return Err(AdapterError::Interrupted);
            }
            Ok(vec![self.file.clone()])
        })
    }
    fn authorize(
        &self,
        request: reqwest::RequestBuilder,
    ) -> BoxFuture<'_, Result<reqwest::RequestBuilder, AdapterError>> {
        Box::pin(async move { Ok(request) })
    }
}
fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
async fn state(store: &Store, attempt: &DownloadAttempt) -> DownloadState {
    serde_json::from_value(
        store
            .get(DOWNLOAD_KIND, &attempt.download_id)
            .await
            .unwrap()
            .unwrap()
            .body,
    )
    .unwrap()
}
async fn read_headers(socket: &mut tokio::net::TcpStream) {
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        assert!(header.len() < REQUEST_BYTES);
        let mut byte = [0];
        socket.read_exact(&mut byte).await.unwrap();
        header.push(byte[0]);
    }
}
const LIMIT_BYTES: u64 = 4096;
const REQUEST_BYTES: usize = 4096;
const WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(10);
const BODY: &[u8] = b"inert fixture bytes, never a model";

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn fresh_binding_preserves_owned_writer_cancel_and_verified_publication() {
    let database = TestDatabase::create().await;
    let store = Store::connect(&database.url()).await.unwrap();
    store
        .initialize(&id("source-transfer-fixture"), b"fixture-token")
        .await
        .unwrap();
    let grants = Arc::new(Grants(tokio::sync::watch::channel(true).0));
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
                json!({"username":"transfer-owner","password":"fixture-password-only"}),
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
    let session = login.session.clone();
    let backend = Arc::new(
        FactoryBackend::new(
            store.clone(),
            auth.clone(),
            grants.clone(),
            BackendInfrastructure {
                node_id: NodeId::new("transfer-node").unwrap(),
                providers: BTreeSet::new(),
                engines: vec![],
                devices: vec![],
                sandbox_available: false,
                projects_root: "/fixture/projects".into(),
            },
        )
        .await
        .unwrap(),
    );
    backend.configure(session.clone(), serde_json::from_value(json!({"command_id":"source-config","project_id":null,"expected_revision":"1","changes":{"source_accounts":[{"host":"huggingface","access":{"type":"anonymous"}}]}})).unwrap()).await.unwrap();
    let source: ModelSource = serde_json::from_value(json!({"publisher":"publisher","host":"huggingface","repository_url":"https://huggingface.co/publisher/model","revision":"exact","checksum":null,"access":"accessible","license":null})).unwrap();
    let binding = backend
        .source_access(&session, None, &source.host)
        .await
        .unwrap()
        .binding;
    let root = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root.path()).unwrap();
    let attempt = DownloadAttempt::new(DownloadAttemptData {
        download_id: id("owned"),
        repository_id: id("huggingface:publisher/model"),
        source: source.clone(),
        node_id: NodeId::new("transfer-node").unwrap(),
        model_root: root.clone(),
        writer_generation: id("generation"),
        source_binding: binding,
        project: None,
        inventory_id: id("owned-inventory"),
    })
    .unwrap();
    let model: ModelCard = serde_json::from_value(json!({"repository_id":attempt.repository_id,"model_id":"model","source":source,"architecture":null,"format":"gguf","quantization":null,"weight_bytes":"999","context_tokens":null})).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let finished = Arc::new(Notify::new());
    let server = {
        let started = started.clone();
        let release = release.clone();
        let finished = finished.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_headers(&mut socket).await;
            started.notify_one();
            release.notified().await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                BODY.len()
            );
            socket.write_all(header.as_bytes()).await.unwrap();
            let _ = socket.write_all(BODY).await;
            finished.notify_one();
        })
    };
    let catalog = Arc::new(Catalog {
        cancel: None,
        source: source.clone(),
        file: DownloadFile {
            format: DownloadFormat::File,
            path: "weights.bin".into(),
            url: format!("http://{address}/fixture").parse().unwrap(),
            bytes: Some(BODY.len() as u64),
            sha256: None,
        },
    });
    let other_root = tempfile::tempdir().unwrap();
    assert!(
        SourceTransfer::new(
            store.clone(),
            backend.clone(),
            session.clone(),
            attempt.clone(),
            other_root.path().to_path_buf(),
            catalog.clone(),
            DownloadLimits {
                per_file_bytes: LIMIT_BYTES,
                transfer_bytes: LIMIT_BYTES
            },
        )
        .is_err()
    );
    assert!(
        store
            .get(DOWNLOAD_KIND, &attempt.download_id)
            .await
            .unwrap()
            .is_none()
    );
    let transfer = Arc::new(
        SourceTransfer::new(
            store.clone(),
            backend.clone(),
            session.clone(),
            attempt.clone(),
            root.clone(),
            catalog,
            DownloadLimits {
                per_file_bytes: LIMIT_BYTES,
                transfer_bytes: LIMIT_BYTES,
            },
        )
        .unwrap(),
    );
    let caller = {
        let transfer = transfer.clone();
        let model = model.clone();
        tokio::spawn(async move { transfer.start_fresh(model).await })
    };
    tokio::time::timeout(WAIT, started.notified())
        .await
        .unwrap();
    caller.abort();
    let _ = caller.await;
    assert!(!state(&store, &attempt).await.progress.terminated);
    assert!(transfer.start_fresh(model.clone()).await.is_err());
    release.notify_one();
    tokio::time::timeout(WAIT, finished.notified())
        .await
        .unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            if state(&store, &attempt).await.verified_manifest.is_some() {
                break;
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .unwrap();
    server.await.unwrap();
    let saved = state(&store, &attempt).await;
    assert_eq!(saved.progress.received_bytes.get(), BODY.len() as u64);
    assert_eq!(
        saved.progress.total_bytes,
        Some(saved.progress.received_bytes)
    );
    let inventory: ModelInventoryItem = serde_json::from_value(
        store
            .get("inventory", &attempt.inventory_id)
            .await
            .unwrap()
            .unwrap()
            .body,
    )
    .unwrap();
    assert_eq!(inventory.verification, ModelVerification::Verified);
    assert!(inventory.transfer_complete && inventory.storage_available);
    assert_eq!(inventory.verified_manifest_hash, saved.verified_manifest);
    assert!(transfer.cancel().await.unwrap().terminated);
    let cancel_source = ModelSource::new(ironloom_models::factory::ModelSourceData {
        revision: id("cancel-revision"),
        ..(*source).clone()
    })
    .unwrap();
    let cancel_attempt = DownloadAttempt::new(DownloadAttemptData {
        download_id: id("cancel"),
        inventory_id: id("cancel-inventory"),
        source: cancel_source.clone(),
        ..(*attempt).clone()
    })
    .unwrap();
    let cancel_model = ModelCard::new(ironloom_models::factory::ModelCardData {
        source: cancel_source.clone(),
        ..(*model).clone()
    })
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let started = Arc::new(Notify::new());
    let peer_closed = Arc::new(Notify::new());
    let stalled = {
        let started = started.clone();
        let peer_closed = peer_closed.clone();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_headers(&mut socket).await;
            started.notify_one();
            let mut byte = [0];
            assert_eq!(socket.read(&mut byte).await.unwrap(), 0);
            peer_closed.notify_one();
        })
    };
    let catalog = Arc::new(Catalog {
        cancel: None,
        source: cancel_source,
        file: DownloadFile {
            format: DownloadFormat::File,
            path: "weights.bin".into(),
            url: format!("http://{address}/fixture").parse().unwrap(),
            bytes: None,
            sha256: None,
        },
    });
    let cancel = Arc::new(
        SourceTransfer::new(
            store.clone(),
            backend.clone(),
            session.clone(),
            cancel_attempt.clone(),
            root.clone(),
            catalog.clone(),
            DownloadLimits {
                per_file_bytes: LIMIT_BYTES,
                transfer_bytes: LIMIT_BYTES,
            },
        )
        .unwrap(),
    );
    let caller = {
        let cancel = cancel.clone();
        tokio::spawn(async move { cancel.start_fresh(cancel_model).await })
    };
    tokio::time::timeout(WAIT, started.notified())
        .await
        .unwrap();
    caller.abort();
    let _ = caller.await;
    grants.0.send_replace(false);
    assert!(cancel.cancel().await.is_err());
    assert!(
        !state(&store, &cancel_attempt)
            .await
            .progress
            .cancel_requested
    );
    grants.0.send_replace(true);
    let cancelled = cancel.cancel().await.unwrap();
    assert!(cancelled.cancel_requested && cancelled.terminated);
    tokio::time::timeout(WAIT, peer_closed.notified())
        .await
        .unwrap();
    stalled.await.unwrap();
    let saved = state(&store, &cancel_attempt).await;
    assert!(saved.progress.cancel_requested && saved.progress.terminated);
    assert!(saved.verified_manifest.is_none());
    let inventory: ModelInventoryItem = serde_json::from_value(
        store
            .get("inventory", &cancel_attempt.inventory_id)
            .await
            .unwrap()
            .unwrap()
            .body,
    )
    .unwrap();
    assert_eq!(inventory.verification, ModelVerification::Pending);
    assert!(!inventory.transfer_complete && !inventory.storage_available);
    let unknown = DownloadAttempt::new(DownloadAttemptData {
        download_id: id("unknown"),
        inventory_id: id("unknown-inventory"),
        ..(*cancel_attempt).clone()
    })
    .unwrap();
    let unknown_transfer = SourceTransfer::new(
        store.clone(),
        backend.clone(),
        session.clone(),
        unknown.clone(),
        root,
        catalog,
        DownloadLimits {
            per_file_bytes: LIMIT_BYTES,
            transfer_bytes: LIMIT_BYTES,
        },
    )
    .unwrap();
    assert!(unknown_transfer.cancel().await.is_err());
    assert!(
        store
            .get(DOWNLOAD_KIND, &unknown.download_id)
            .await
            .unwrap()
            .is_none()
    );
    composed_download_route(&store, backend.clone(), auth, &login, grants.clone()).await;
    backend.configure(session.clone(),serde_json::from_value(json!({"command_id":"source-config-new-revision","project_id":null,"expected_revision":"2","changes":{"source_accounts":[{"host":"huggingface","access":{"type":"anonymous"}}]}})).unwrap()).await.unwrap();
    assert!(transfer.cancel().await.is_err());
    assert!(cancel.cancel().await.is_err());
}

struct RouteCatalogs {
    catalog: Arc<Catalog>,
    calls: std::sync::atomic::AtomicUsize,
}
impl ironloom_runtime::source_downloads::SourceCatalogs for RouteCatalogs {
    fn catalog(
        &self,
        access: ironloom_runtime::backend::SourceAccessBinding,
    ) -> Result<Arc<dyn ironloom_runtime::source_downloads::SourceCatalog>, AdapterError> {
        if access.hub.id() != self.catalog.source.host.as_str() {
            return Err(AdapterError::Unsupported);
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.catalog.clone())
    }
}
impl ironloom_runtime::source_downloads::SourceCatalog for Catalog {
    fn search(
        &self,
        query: ironloom_models::factory::SourceQuery,
    ) -> BoxFuture<'_, Result<ironloom_models::factory::SourcePage, AdapterError>> {
        Box::pin(async move {
            if query.host.as_ref() != Some(&self.source.host) {
                return Err(AdapterError::Unsupported);
            }
            Ok(serde_json::from_value(json!({"models":[{
                "repository_id":ROUTE_REPOSITORY,"model_id":ROUTE_REPOSITORY,"source":self.source,
                "architecture":null,"format":null,"quantization":null,"weight_bytes":null,"context_tokens":null
            }],"next_after":null})).unwrap())
        })
    }
    fn metadata(
        &self,
        repository: ActorId,
        revision: ActorId,
    ) -> BoxFuture<'_, Result<ModelSource, AdapterError>> {
        Box::pin(async move {
            if repository.as_str() != ROUTE_REPOSITORY {
                return Err(AdapterError::Unsupported);
            }
            if let Some((source, _)) = &self.cancel
                && source.revision == revision
            {
                return Ok(source.clone());
            }
            if revision != self.source.revision {
                return Err(AdapterError::Unsupported);
            }
            Ok(self.source.clone())
        })
    }
}
const ROUTE_REPOSITORY: &str = "modelscope:misleading-repository-text";
const ROUTE_CANCEL_REVISION: &str = "route-cancel-revision";
async fn composed_download_route(
    store: &Store,
    backend: Arc<FactoryBackend>,
    authentication: Arc<AuthenticationBackend>,
    login: &ironloom_runtime::authentication::SessionGrant,
    grants: Arc<Grants>,
) {
    let payload = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let payload_address = payload.local_addr().unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let writer = {
        let started = started.clone();
        let release = release.clone();
        tokio::spawn(async move {
            let (mut socket, _) = payload.accept().await.unwrap();
            read_headers(&mut socket).await;
            started.notify_one();
            release.notified().await;
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        BODY.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            socket.write_all(BODY).await.unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(100), payload.accept())
                    .await
                    .is_err(),
                "replay opened another writer"
            );
        })
    };
    let source: ModelSource = serde_json::from_value(json!({"publisher":"publisher","host":"huggingface","repository_url":"https://huggingface.co/publisher/model","revision":"route-pinned-revision","checksum":null,"access":"accessible","license":null})).unwrap();
    let stalled_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled_address = stalled_listener.local_addr().unwrap();
    let stalled_started = Arc::new(Notify::new());
    let stalled_closed = Arc::new(Notify::new());
    let stalled = {
        let started = stalled_started.clone();
        let closed = stalled_closed.clone();
        tokio::spawn(async move {
            let (mut socket, _) = stalled_listener.accept().await.unwrap();
            read_headers(&mut socket).await;
            started.notify_one();
            let mut byte = [0];
            assert_eq!(socket.read(&mut byte).await.unwrap(), 0);
            closed.notify_one();
        })
    };
    let cancel_source = ModelSource::new(ironloom_models::factory::ModelSourceData {
        revision: id(ROUTE_CANCEL_REVISION),
        ..(*source).clone()
    })
    .unwrap();
    let catalogs = Arc::new(RouteCatalogs {
        catalog: Arc::new(Catalog {
            cancel: Some((
                cancel_source,
                DownloadFile {
                    format: DownloadFormat::File,
                    path: "stalled.bin".into(),
                    url: format!("http://{stalled_address}/synthetic")
                        .parse()
                        .unwrap(),
                    bytes: None,
                    sha256: None,
                },
            )),
            source,
            file: DownloadFile {
                format: DownloadFormat::File,
                path: "route.bin".into(),
                url: format!("http://{payload_address}/synthetic")
                    .parse()
                    .unwrap(),
                bytes: Some(BODY.len() as u64),
                sha256: None,
            },
        }),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let root = tempfile::tempdir().unwrap();
    let downloads = Arc::new(
        ironloom_runtime::source_downloads::SourceDownloads::new(
            store.clone(),
            backend.clone(),
            root.path().into(),
            DownloadLimits {
                per_file_bytes: LIMIT_BYTES,
                transfer_bytes: LIMIT_BYTES,
            },
            catalogs.clone(),
        )
        .unwrap(),
    );
    let app = ironloom_runtime::http::factory::router(
        ironloom_runtime::http::factory::FactoryTransport::new(
            backend.clone(),
            ironloom_runtime::http::auth::AuthTransport::new(authentication, "http://localhost/")
                .unwrap(),
        )
        .with_downloads(downloads),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!(
        "http://{}/api/v1/models/downloads",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let http = reqwest::Client::new();
    let cookie = format!("ironloom_session={}", login.cookie_token());
    let csrf = login.csrf_token().to_owned();
    let search = base.replace("/downloads", "/search");
    let query = json!({"query":"synthetic","publisher":null,"host":null,"after":null,"limit":"10"});
    let response = http
        .post(&search)
        .header("cookie", &cookie)
        .header("x-ironloom-csrf", &csrf)
        .json(&query)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let page: ironloom_models::factory::SourcePage = response.json().await.unwrap();
    assert_eq!(page.models.len(), 1);
    assert_eq!(page.models[0].source.host.as_str(), "huggingface");
    assert_eq!(page.models[0].repository_id.as_str(), ROUTE_REPOSITORY);
    assert_eq!(catalogs.calls.load(Ordering::SeqCst), 1);
    catalogs.calls.store(0, Ordering::SeqCst);
    let command = json!({"command_id":"route-start","project_id":null,"host":"huggingface","repository_id":ROUTE_REPOSITORY,"revision":"route-pinned-revision","download_id":null,"operation":"start"});
    let post = |body: serde_json::Value| {
        http.post(&base)
            .header("cookie", &cookie)
            .header("x-ironloom-csrf", &csrf)
            .json(&body)
    };
    grants.0.send_replace(false);
    assert_eq!(
        http.post(&search)
            .header("cookie", &cookie)
            .header("x-ironloom-csrf", &csrf)
            .json(&query)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(post(command.clone()).send().await.unwrap().status(), 403);
    assert_eq!(catalogs.calls.load(Ordering::SeqCst), 0);
    grants.0.send_replace(true);
    // The ordinary fresh POST must expose its durable ID while payload I/O is still held.
    let response = tokio::time::timeout(WAIT, post(command.clone()).send())
        .await
        .expect("fresh Start must return before the held payload completes")
        .unwrap();
    tokio::time::timeout(WAIT, started.notified())
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let pending: ironloom_models::factory::DownloadProgress = response.json().await.unwrap();
    assert!(!pending.terminated);
    assert_eq!(pending.source.host.as_str(), "huggingface");
    assert_eq!(pending.repository_id.as_str(), ROUTE_REPOSITORY);
    let mut altered = command.clone();
    altered["revision"] = json!("different-revision");
    assert_eq!(post(altered).send().await.unwrap().status(), 409);
    let mut foreign_host = command.clone();
    foreign_host["host"] = json!("modelscope");
    assert_eq!(post(foreign_host).send().await.unwrap().status(), 403);
    assert_eq!(catalogs.calls.load(Ordering::SeqCst), 1);
    release.notify_one();
    tokio::time::timeout(WAIT, async {
        loop {
            let response = http
                .get(format!("{base}/{}", pending.download_id.as_str()))
                .header("cookie", &cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let progress: ironloom_models::factory::DownloadProgress =
                response.json().await.unwrap();
            if progress.terminated {
                assert_eq!(progress.received_bytes.get(), BODY.len() as u64);
                break;
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(post(command).send().await.unwrap().status(), 200);
    assert_eq!(catalogs.calls.load(Ordering::SeqCst), 1);
    grants.0.send_replace(false);
    assert_eq!(
        http.get(format!("{base}/{}", pending.download_id.as_str()))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    grants.0.send_replace(true);
    writer.await.unwrap();
    let start_cancel = json!({"command_id":"route-stalled-start","project_id":null,"host":"huggingface","repository_id":ROUTE_REPOSITORY,"revision":ROUTE_CANCEL_REVISION,"download_id":null,"operation":"start"});
    let response = tokio::time::timeout(WAIT, post(start_cancel.clone()).send())
        .await
        .expect("fresh Start must expose cancellation before payload completion")
        .unwrap();
    tokio::time::timeout(WAIT, stalled_started.notified())
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let active: ironloom_models::factory::DownloadProgress = response.json().await.unwrap();
    assert!(!active.terminated);
    let cancel = json!({"command_id":"route-cancel","project_id":null,"host":"huggingface","repository_id":ROUTE_REPOSITORY,"revision":ROUTE_CANCEL_REVISION,"download_id":active.download_id,"operation":"cancel"});
    grants.0.send_replace(false);
    assert_eq!(post(cancel.clone()).send().await.unwrap().status(), 403);
    grants.0.send_replace(true);
    let response = post(cancel.clone()).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let stopped: ironloom_models::factory::DownloadProgress = response.json().await.unwrap();
    assert!(stopped.cancel_requested && stopped.terminated);
    tokio::time::timeout(WAIT, stalled_closed.notified())
        .await
        .unwrap();
    stalled.await.unwrap();
    assert_eq!(post(cancel).send().await.unwrap().status(), 200);
    assert_eq!(catalogs.calls.load(Ordering::SeqCst), 2);
    server.abort();
    let _ = server.await;
}
