#[path = "downloads/control_cases.rs"]
mod control_cases;
use base64::Engine;
use ironloom_core::*;
use ironloom_models::{
    factory::*,
    sources::downloads::{DownloadObserver, VerifiedFile, installation_key},
};
use ironloom_models::{
    providers::AdapterError,
    sources::downloads::{
        ARCHIVE_FILE, DownloadExecutor, DownloadFile, DownloadFormat, DownloadLimits, FileCatalog,
        FileDownloads,
    },
};
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome},
    live::{Authority, AuthorityInvalidation, AuthorizationError, Relationship},
};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    backend::{BackendInfrastructure, FactoryBackend},
    downloads::{
        DOWNLOAD_KIND, DownloadAttempt, DownloadAttemptData, DownloadRuntime, DownloadState,
        DownloadStateData,
    },
};
use ironloom_service::factory::*;
use ironloom_storage::{
    postgres::{Operation, Store},
    secrets::SecretCipher,
};
use ironloom_test_support::TestDatabase;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, atomic::Ordering},
};

struct Grants(tokio::sync::watch::Sender<bool>, ReadHold);
#[derive(Default)]
struct ReadHold {
    next: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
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
            if self.1.next.swap(false, Ordering::SeqCst) {
                self.1.entered.notify_one();
                self.1.release.notified().await;
            }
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
    fn bootstrap(&self, _: OperatorId) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async { Ok(()) })
    }
}
fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
fn source() -> ModelSource {
    serde_json::from_value(json!({"publisher":"publisher","host":"huggingface","repository_url":"https://huggingface.co/publisher/model",
        "revision":"exact","checksum":null,"access":"accessible","license":null})).unwrap()
}
fn progress(
    attempt: &DownloadAttempt,
    bytes: u64,
    cancel: bool,
    terminated: bool,
) -> DownloadProgress {
    DownloadProgress::new(DownloadProgressData {
        source: attempt.source.clone(),
        repository_id: attempt.repository_id.clone(),
        download_id: attempt.download_id.clone(),
        received_bytes: Counter::new(bytes),
        total_bytes: None,
        resume_token_ref: None,
        cancel_requested: cancel,
        terminated,
    })
    .unwrap()
}
async fn put(
    store: &Store,
    session: &AuthenticatedSession,
    kind: &str,
    key: &ActorId,
    value: &Value,
) {
    let command = CommandId::new(uuid::Uuid::new_v4().to_string()).unwrap();
    let Operation::Write(mut tx) = store
        .begin(
            &session.operator_id,
            &command,
            &json!({}),
            &id(command.as_str()),
        )
        .await
        .unwrap()
    else {
        panic!("fresh fixture command")
    };
    let revision = store
        .get(kind, key)
        .await
        .unwrap()
        .map(|record| record.revision);
    tx.put(kind, key, None, None, revision, value)
        .await
        .unwrap();
    tx.commit(&json!({})).await.unwrap();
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
fn inventory(attempt: &DownloadAttempt) -> Value {
    json!({"inventory_id":attempt.inventory_id,"model":{"repository_id":attempt.repository_id,"model_id":"model","source":attempt.source,
        "architecture":null,"format":"gguf","quantization":null,"weight_bytes":null,"context_tokens":null},
        "download_id":attempt.download_id,"transfer_complete":false,"verification":"pending","verified_manifest_hash":null,
        "verified_at_ms":null,"storage_available":false})
}
fn observer(
    store: &Store,
    backend: &Arc<FactoryBackend>,
    session: &AuthenticatedSession,
    attempt: &DownloadAttempt,
) -> DownloadRuntime {
    DownloadRuntime::new(
        store.clone(),
        backend.clone(),
        session.clone(),
        attempt.clone(),
        attempt.model_root.clone(),
    )
    .unwrap()
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn durable_callbacks_recover_cancel_and_fence_stale_writers_before_atomic_inventory_publication()
 {
    let database = TestDatabase::create().await;
    let store = Store::connect(&database.url()).await.unwrap();
    store
        .initialize(&id("download-fixture"), b"fixture-token")
        .await
        .unwrap();
    let grants = Arc::new(Grants(
        tokio::sync::watch::channel(true).0,
        ReadHold::default(),
    ));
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
                json!({"username":"download-owner","password":"fixture-password-only"}),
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
    let session = login.session;
    let backend = Arc::new(
        FactoryBackend::new(
            store.clone(),
            auth.clone(),
            grants.clone(),
            BackendInfrastructure {
                node_id: NodeId::new("download-node").unwrap(),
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
    backend
        .configure(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":"source-config","project_id":null,"expected_revision":"1",
        "changes":{"source_accounts":[{"host":"huggingface","access":{"type":"anonymous"}},{"host":"kaggle","access":{"type":"anonymous"}}]}}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let binding = backend
        .source_access(&session, None, &source().host)
        .await
        .unwrap()
        .binding;
    let root = tempfile::tempdir().unwrap();
    let attempt = DownloadAttempt::new(DownloadAttemptData {
        download_id: id("download"),
        repository_id: id("huggingface:publisher/model"),
        source: source(),
        node_id: NodeId::new("download-node").unwrap(),
        model_root: root.path().to_path_buf(),
        writer_generation: id("generation-1"),
        source_binding: binding,
        project: None,
        inventory_id: id("inventory"),
    })
    .unwrap();
    let admitted = DownloadAttempt::new(DownloadAttemptData {
        download_id: id("fresh-admission"),
        inventory_id: id("fresh-inventory"),
        ..(*attempt).clone()
    })
    .unwrap();
    let model: ModelCard = serde_json::from_value(inventory(&admitted)["model"].clone()).unwrap();
    let admitted_state = backend
        .admit_download(&session, admitted.clone(), model.clone())
        .await
        .unwrap();
    assert_eq!(admitted_state.attempt, admitted);
    assert!(
        backend
            .admit_download(&session, admitted.clone(), model)
            .await
            .is_err()
    );
    assert_eq!(
        observer(&store, &backend, &session, &admitted)
            .load(admitted.download_id.clone())
            .await
            .unwrap()
            .received_bytes
            .get(),
        0
    );
    let admitted_inventory: ModelInventoryItem = serde_json::from_value(
        store
            .get("inventory", &admitted.inventory_id)
            .await
            .unwrap()
            .unwrap()
            .body,
    )
    .unwrap();
    assert_eq!(admitted_inventory.verification, ModelVerification::Pending);
    assert!(!admitted_inventory.transfer_complete);
    let pending =
        DownloadStateData::pending(attempt.clone(), progress(&attempt, 0, false, false)).unwrap();
    put(
        &store,
        &session,
        DOWNLOAD_KIND,
        &attempt.download_id,
        &serde_json::to_value(&pending).unwrap(),
    )
    .await;
    assert!(
        DownloadRuntime::new(
            store.clone(),
            backend.clone(),
            session.clone(),
            attempt.clone(),
            "/another/models".into()
        )
        .is_err()
    );
    let foreign = DownloadAttempt::new(DownloadAttemptData {
        node_id: NodeId::new("foreign-node").unwrap(),
        ..(*attempt).clone()
    })
    .unwrap();
    let foreign_state =
        DownloadStateData::pending(foreign.clone(), progress(&foreign, 0, false, false)).unwrap();
    put(
        &store,
        &session,
        DOWNLOAD_KIND,
        &attempt.download_id,
        &serde_json::to_value(foreign_state).unwrap(),
    )
    .await;
    assert!(
        observer(&store, &backend, &session, &foreign)
            .load(foreign.download_id.clone())
            .await
            .is_err()
    );
    put(
        &store,
        &session,
        DOWNLOAD_KIND,
        &attempt.download_id,
        &serde_json::to_value(&pending).unwrap(),
    )
    .await;
    let original = observer(&store, &backend, &session, &attempt);
    assert!(original.load(id("unknown")).await.is_err());
    let unknown = DownloadAttempt::new(DownloadAttemptData {
        download_id: id("unknown"),
        ..(*attempt).clone()
    })
    .unwrap();
    assert!(
        observer(&store, &backend, &session, &unknown)
            .load(unknown.download_id.clone())
            .await
            .is_err()
    );
    assert!(
        store
            .get(DOWNLOAD_KIND, &unknown.download_id)
            .await
            .unwrap()
            .is_none()
    );
    original
        .progress(progress(&attempt, 80, false, false))
        .await
        .unwrap();
    let partial = VerifiedFile {
        path: format!("{}/partial", installation_key(&attempt.source)).into(),
        bytes: 7,
        sha256: hex::encode(Sha256::digest(b"partial")),
        publisher_checksum: false,
    };
    original
        .checkpoint_file(attempt.source.clone(), partial)
        .await
        .unwrap();
    assert_eq!(state(&store, &attempt).await.checkpoints.len(), 1);
    let (cancel, writer) = tokio::join!(
        original.progress(progress(&attempt, 12, true, false)),
        original.progress(progress(&attempt, 90, false, false))
    );
    cancel.unwrap();
    writer.unwrap();
    let restarted = observer(&store, &backend, &session, &attempt);
    let cancelled = restarted.load(attempt.download_id.clone()).await.unwrap();
    assert!(cancelled.cancel_requested);
    assert_eq!(cancelled.received_bytes.get(), 90);
    let reset = restarted.reset(attempt.download_id.clone()).await.unwrap();
    assert!(reset.cancel_requested);
    assert_eq!(reset.received_bytes.get(), 0);
    assert!(state(&store, &attempt).await.checkpoints.is_empty());

    // Service admission explicitly creates a different attempt; old callbacks may not borrow it.
    let next_attempt = DownloadAttempt::new(DownloadAttemptData {
        writer_generation: id("generation-2"),
        ..(*attempt).clone()
    })
    .unwrap();
    let next = DownloadStateData::pending(
        next_attempt.clone(),
        progress(&next_attempt, 0, false, false),
    )
    .unwrap();
    put(
        &store,
        &session,
        DOWNLOAD_KIND,
        &attempt.download_id,
        &serde_json::to_value(next).unwrap(),
    )
    .await;
    let file_path = format!(
        "{}/weights with\nnewline.gguf",
        installation_key(&attempt.source)
    );
    let bytes = b"synthetic local download fixture";
    let file = VerifiedFile {
        path: file_path.clone().into(),
        bytes: bytes.len() as u64,
        sha256: hex::encode(Sha256::digest(bytes)),
        publisher_checksum: false,
    };
    assert!(original.load(attempt.download_id.clone()).await.is_err());
    assert!(
        original
            .progress(progress(&attempt, 999, false, false))
            .await
            .is_err()
    );
    assert!(original.reset(attempt.download_id.clone()).await.is_err());
    assert!(
        original
            .checkpoint_file(attempt.source.clone(), file.clone())
            .await
            .is_err()
    );
    assert!(
        original
            .file_checkpoint(&attempt.source, &file.path)
            .await
            .is_err()
    );
    let current = observer(&store, &backend, &session, &next_attempt);
    let target = root.path().join(&file.path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    let staged = target.with_extension("part");
    std::fs::write(&staged, bytes).unwrap();
    current
        .checkpoint_file(attempt.source.clone(), file.clone())
        .await
        .unwrap();
    // The durable digest is readable after callback reconstruction, before the staged rename.
    assert!(!target.exists());
    let current = observer(&store, &backend, &session, &next_attempt);
    let checkpoint = current
        .file_checkpoint(&attempt.source, &file.path)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(checkpoint.sha256, file.sha256);
    assert!(!checkpoint.publisher_checksum);
    std::fs::rename(staged, &target).unwrap();
    let mut hash = Sha256::new();
    hash.update(file_path.as_bytes());
    hash.update([0]);
    hash.update(file.sha256.as_bytes());
    hash.update([0]);
    let manifest = id(&hex::encode(hash.finalize()));
    let final_source = ModelSource::new(ModelSourceData {
        checksum: Some(manifest.clone()),
        ..(*attempt.source).clone()
    })
    .unwrap();
    current
        .progress(progress(&next_attempt, file.bytes, false, false))
        .await
        .unwrap();
    // Missing admitted inventory rolls the entire publication back, retaining the checkpoint.
    assert!(
        current
            .verified(final_source.clone(), vec![file.clone()])
            .await
            .is_err()
    );
    assert!(
        state(&store, &next_attempt)
            .await
            .verified_manifest
            .is_none()
    );
    assert!(
        store
            .get("inventory_files", &attempt.inventory_id)
            .await
            .unwrap()
            .is_none()
    );
    put(
        &store,
        &session,
        "inventory",
        &attempt.inventory_id,
        &inventory(&next_attempt),
    )
    .await;
    current
        .verified(final_source.clone(), vec![file.clone()])
        .await
        .unwrap();
    let inventory_before = store
        .get("inventory", &attempt.inventory_id)
        .await
        .unwrap()
        .unwrap();
    let item: ModelInventoryItem = serde_json::from_value(inventory_before.body.clone()).unwrap();
    assert_eq!(item.verification, ModelVerification::Verified);
    assert!(item.transfer_complete && item.storage_available);
    assert_eq!(item.verified_manifest_hash, Some(manifest.clone()));
    let files = store
        .get("inventory_files", &attempt.inventory_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        files.body["files"][0]["path"],
        json!("weights with\nnewline.gguf")
    );
    assert_eq!(
        files.body["files"][0]["checksum_provenance"],
        json!("computed")
    );
    assert_eq!(
        state(&store, &next_attempt).await.verified_manifest,
        Some(manifest)
    );
    current
        .verified(final_source.clone(), vec![file.clone()])
        .await
        .unwrap();
    assert_eq!(
        store
            .get("inventory", &attempt.inventory_id)
            .await
            .unwrap()
            .unwrap()
            .revision,
        inventory_before.revision
    );
    let final_progress = DownloadProgress::new(DownloadProgressData {
        source: final_source.clone(),
        ..(*progress(&next_attempt, file.bytes, false, true)).clone()
    })
    .unwrap();
    current.progress(final_progress).await.unwrap();
    assert_eq!(
        current
            .load(attempt.download_id.clone())
            .await
            .unwrap()
            .received_bytes
            .get(),
        file.bytes
    );
    assert!(current.reset(attempt.download_id.clone()).await.is_err());
    assert!(original.verified(final_source, vec![file]).await.is_err());
    control_cases::generation_fence_after_physical_release(&store, &backend, &session).await;
    archive_and_reused_file_publish_measured_counts_before_verification_cutoff(
        &store,
        &backend,
        &session,
        root.path(),
    )
    .await;
    grants.0.send_replace(false);
    assert!(current.load(attempt.download_id.clone()).await.is_err());
    grants.0.send_replace(true);
    backend.configure(session.clone(),serde_json::from_value(json!({"command_id":"source-config-new-revision","project_id":null,"expected_revision":"2",
        "changes":{"source_accounts":[{"host":"huggingface","access":{"type":"anonymous"}}]}})).unwrap()).await.unwrap();
    assert!(current.load(attempt.download_id.clone()).await.is_err());
    let binding = backend
        .source_access(&session, None, &attempt.source.host)
        .await
        .unwrap()
        .binding;
    let rebound = DownloadAttempt::new(DownloadAttemptData {
        source_binding: binding,
        ..(*next_attempt).clone()
    })
    .unwrap();
    let saved = state(&store, &next_attempt).await;
    let rebound_state = DownloadState::new(DownloadStateData {
        attempt: rebound.clone(),
        ..(*saved).clone()
    })
    .unwrap();
    put(
        &store,
        &session,
        DOWNLOAD_KIND,
        &rebound.download_id,
        &serde_json::to_value(rebound_state).unwrap(),
    )
    .await;
    let rebound_observer = observer(&store, &backend, &session, &rebound);
    rebound_observer
        .load(rebound.download_id.clone())
        .await
        .unwrap();
    store
        .revoke_session(&session.session_id, &session.operator_id)
        .await
        .unwrap();
    assert!(
        rebound_observer
            .load(rebound.download_id.clone())
            .await
            .is_err()
    );
    control_cases::run(&database, &store, &backend, &auth, &grants).await;
}

// Deterministic USTAR+gzip containing only inert weights.bin and config.json, with zero timestamps.
const BUNDLE_FIXTURE_BASE64: &str = "H4sIAAAAAAAC/+3TMQ7CMAxAUR8lJ6hMpYbzlCptzZBKSQpIiLtTWBg6U4T632LLi6d/DTaMJVcni/ItuvCq76nrqVo3n/11P6gevTiVDcy5tGl5L/tkMaTi2tSNdgmut1uZUxDsRTfF3obqnKcf9q/1qn/f0P8W7g8aAAAAAAAAAAAAAAAA+GdP1s6h4AAoAAA=";
struct FixtureCatalog {
    source: ModelSource,
    file: DownloadFile,
}
impl FileCatalog for FixtureCatalog {
    fn files<'a>(
        &'a self,
        source: &'a ModelSource,
    ) -> BoxFuture<'a, Result<Vec<DownloadFile>, AdapterError>> {
        Box::pin(async move {
            if source != &self.source {
                return Err(AdapterError::Unsupported);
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
struct StopAfterVerification {
    inner: Arc<DownloadRuntime>,
    root: PathBuf,
    archive_checkpoints: Arc<std::sync::atomic::AtomicUsize>,
    before_verified: std::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
}
impl DownloadObserver for StopAfterVerification {
    fn wait(
        &self,
        id: ActorId,
        until: ironloom_models::sources::downloads::DownloadWait,
    ) -> BoxFuture<'_, Result<DownloadProgress, AdapterError>> {
        self.inner.wait(id, until)
    }
    fn load(&self, id: ActorId) -> BoxFuture<'_, Result<DownloadProgress, AdapterError>> {
        self.inner.load(id)
    }
    fn progress(&self, value: DownloadProgress) -> BoxFuture<'_, Result<(), AdapterError>> {
        self.inner.progress(value)
    }
    fn reset(&self, id: ActorId) -> BoxFuture<'_, Result<DownloadProgress, AdapterError>> {
        self.inner.reset(id)
    }
    fn file_checkpoint<'a>(
        &'a self,
        source: &'a ModelSource,
        path: &'a Path,
    ) -> BoxFuture<'a, Result<Option<VerifiedFile>, AdapterError>> {
        self.inner.file_checkpoint(source, path)
    }
    fn checkpoint_file(
        &self,
        source: ModelSource,
        file: VerifiedFile,
    ) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async move {
            self.inner
                .checkpoint_file(source.clone(), file.clone())
                .await?;
            if file.path.ends_with(ARCHIVE_FILE) {
                // Observe committed archive provenance before FileDownloads can rename its cache.
                assert!(!self.root.join(&file.path).exists());
                let saved = self
                    .inner
                    .file_checkpoint(&source, &file.path)
                    .await?
                    .unwrap();
                assert_eq!(saved.sha256, file.sha256);
                assert!(saved.publisher_checksum);
                self.archive_checkpoints.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        })
    }
    fn verified(
        &self,
        source: ModelSource,
        files: Vec<VerifiedFile>,
    ) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async move {
            let cutoff = self.before_verified.lock().unwrap().take();
            if let Some((entered, release)) = cutoff {
                entered.send(()).unwrap();
                release.await.unwrap();
            }
            self.inner.verified(source, files).await?;
            Err(AdapterError::Interrupted)
        })
    }
}
async fn archive_and_reused_file_publish_measured_counts_before_verification_cutoff(
    store: &Store,
    backend: &Arc<FactoryBackend>,
    session: &AuthenticatedSession,
    root: &Path,
) {
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = requests.clone();
    let bundle = base64::engine::general_purpose::STANDARD
        .decode(BUNDLE_FIXTURE_BASE64)
        .unwrap();
    let response = bundle.clone();
    let router = axum::Router::new().route(
        "/bundle",
        axum::routing::get(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            let response = response.clone();
            async move { response }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/bundle", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for archive in [false, true] {
        let source = if archive {
            ModelSource::new(ModelSourceData {
                publisher: id("owner"),
                host: id("kaggle"),
                repository_url: "https://www.kaggle.com/models/owner/model/framework/variation"
                    .into(),
                revision: id("3"),
                checksum: None,
                access: SourceAccess::Accessible,
                license: None,
            })
            .unwrap()
        } else {
            source()
        };
        let name = if archive { "bundle" } else { "reused" };
        let binding = backend
            .source_access(session, None, &source.host)
            .await
            .unwrap()
            .binding;
        let attempt = DownloadAttempt::new(DownloadAttemptData {
            download_id: id(name),
            inventory_id: id(&format!("{name}-inventory")),
            repository_id: id(&format!("{}:fixture", source.host.as_str())),
            source: source.clone(),
            node_id: NodeId::new("download-node").unwrap(),
            model_root: root.into(),
            writer_generation: id(name),
            source_binding: binding,
            project: None,
        })
        .unwrap();
        let model: ModelCard =
            serde_json::from_value(inventory(&attempt)["model"].clone()).unwrap();
        let model = ModelCard::new(ModelCardData {
            weight_bytes: Some(Counter::new(4096)),
            ..(*model).clone()
        })
        .unwrap();
        let initial = backend
            .admit_download(session, attempt.clone(), model)
            .await
            .unwrap();
        let inner = Arc::new(observer(store, backend, session, &attempt));
        let archive_checkpoints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sink = Arc::new(StopAfterVerification {
            inner: inner.clone(),
            root: root.into(),
            archive_checkpoints: archive_checkpoints.clone(),
            before_verified: std::sync::Mutex::new(None),
        });
        let bytes = if archive {
            bundle.clone()
        } else {
            b"already verified fixture bytes".to_vec()
        };
        assert!(initial.progress.total_bytes.unwrap().get() > bytes.len() as u64);
        let path = if archive { ARCHIVE_FILE } else { "weights.bin" };
        if !archive {
            let target = root.join(installation_key(&source)).join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, &bytes).unwrap();
        }
        let catalog = Arc::new(FixtureCatalog {
            source: source.clone(),
            file: DownloadFile {
                format: if archive {
                    DownloadFormat::TarGzip
                } else {
                    DownloadFormat::File
                },
                path: path.into(),
                url: url.parse().unwrap(),
                bytes: Some(bytes.len() as u64),
                sha256: Some(hex::encode(Sha256::digest(&bytes))),
            },
        });
        let downloads = FileDownloads::new(
            root.into(),
            catalog,
            sink,
            DownloadLimits {
                per_file_bytes: 4096,
                transfer_bytes: 8192,
            },
        )
        .unwrap();
        assert_eq!(
            downloads.transfer(initial.progress.clone()).await,
            Err(AdapterError::Interrupted)
        );
        // Trailing progress cannot run: terminal counters must already be durable at verified().
        let terminal = inner.load(attempt.download_id.clone()).await.unwrap();
        assert!(terminal.terminated && !terminal.cancel_requested);
        assert_eq!(terminal.received_bytes.get(), bytes.len() as u64);
        assert_eq!(terminal.total_bytes.unwrap().get(), bytes.len() as u64);
        let item: ModelInventoryItem = serde_json::from_value(
            store
                .get("inventory", &attempt.inventory_id)
                .await
                .unwrap()
                .unwrap()
                .body,
        )
        .unwrap();
        assert_eq!(item.verification, ModelVerification::Verified);
        assert!(item.transfer_complete && item.storage_available);
        let manifest = store
            .get("inventory_files", &attempt.inventory_id)
            .await
            .unwrap()
            .unwrap()
            .body;
        let metadata: Vec<ModelFileMetadata> =
            serde_json::from_value(manifest["files"].clone()).unwrap();
        assert!(metadata.iter().all(|file| file.path != ARCHIVE_FILE));
        if archive {
            assert_eq!(metadata.len(), 2);
            assert!(
                metadata
                    .iter()
                    .all(|file| file.checksum_provenance == FileChecksumProvenance::Computed)
            );
            assert_ne!(
                metadata
                    .iter()
                    .map(|file| file.bytes.unwrap().get())
                    .sum::<u64>(),
                terminal.received_bytes.get()
            );
            assert_eq!(archive_checkpoints.load(Ordering::SeqCst), 1);
            assert!(
                root.join(installation_key(&source))
                    .join(ARCHIVE_FILE)
                    .exists()
            );
        } else {
            assert_eq!(metadata.len(), 1);
            assert_eq!(
                metadata[0].checksum_provenance,
                FileChecksumProvenance::PublisherVerified
            );
            assert_eq!(archive_checkpoints.load(Ordering::SeqCst), 0);
        }
        assert_eq!(requests.load(Ordering::SeqCst), usize::from(archive));
    }
    server.abort();
    let _ = server.await;
}
