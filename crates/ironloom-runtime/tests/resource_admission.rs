//! PostgreSQL-backed local resource scheduling with synthetic metadata and no engine execution.
use ironloom_core::*;
use ironloom_models::{
    devices::native::{DeviceView, NativeAddress},
    factory::*,
};
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome, Permission},
    live::{Authority, AuthorityInvalidation, AuthorizationError, Relationship},
    resources::identity::{DeviceEvidence, HardwareScope, reconcile},
};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    backend::{
        BackendInfrastructure, EngineRequestBinding, FactoryBackend, LocalResources, PoolPolicy,
    },
};
use ironloom_service::factory::*;
use ironloom_storage::{
    factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData},
    postgres::{Operation, Store},
    secrets::SecretCipher,
};
use ironloom_test_support::TestDatabase;
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

struct Grants {
    deny_human: AtomicBool,
    deny_worker: AtomicBool,
    deny_manage: AtomicBool,
    changes: tokio::sync::watch::Sender<u64>,
}
impl Default for Grants {
    fn default() -> Self {
        Self {
            deny_human: AtomicBool::new(false),
            deny_worker: AtomicBool::new(false),
            deny_manage: AtomicBool::new(false),
            changes: tokio::sync::watch::channel(0).0,
        }
    }
}
struct GrantInvalidation(tokio::sync::watch::Receiver<u64>);
impl AuthorityInvalidation for GrantInvalidation {
    fn next(&mut self) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async move {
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
        Box::pin(async move {
            Ok(Box::new(GrantInvalidation(self.changes.subscribe()))
                as Box<dyn AuthorityInvalidation>)
        })
    }
    fn check(&self, request: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async move {
            if request.permission == Permission::Manage && self.deny_manage.load(Ordering::SeqCst) {
                return AuthorizationOutcome::Denied;
            }
            if request.permission == Permission::Operate
                && (if request.worker_id.is_some() {
                    self.deny_worker.load(Ordering::SeqCst)
                } else {
                    self.deny_human.load(Ordering::SeqCst)
                })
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
        Box::pin(async move {
            self.changes.send_modify(|revision| *revision += 1);
            Ok(())
        })
    }
    fn bootstrap(&self, _: OperatorId) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async { Ok(()) })
    }
}
fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
fn decode<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}
fn requirements() -> EngineRequirements {
    // Explicit trusted scripted-driver demand, not an inferred estimate or HTTP input.
    decode(
        json!({"compatibility":"supported","reason":"Explicit synthetic test driver requirements; no backend qualification","target_weight_bytes":"40","draft_weight_bytes":"0","cache_bytes":"10","runtime_overhead_bytes":"10","accelerator_bytes":"0"}),
    )
}
struct Fixture {
    store: Store,
    backend: Arc<FactoryBackend>,
    session: AuthenticatedSession,
    grants: Arc<Grants>,
    node: NodeId,
    root: tempfile::TempDir,
    profile: Value,
}
async fn catalog_state(store: &Store) -> (u64, Value) {
    let mut tx = store.resource_observation().await.unwrap();
    let row = tx.state().await.unwrap().unwrap();
    tx.commit().await.unwrap();
    (row.revision, row.body)
}
struct LocalRequest {
    store: Store,
    requests: Arc<std::sync::Mutex<Vec<InferenceId>>>,
    backend: Arc<FactoryBackend>,
    binding: EngineRequestBinding,
    resident: Residency,
}
impl ironloom_models::providers::Provider for LocalRequest {
    fn stream(
        &self,
        request: InferenceRequest,
    ) -> BoxFuture<
        '_,
        Result<
            ironloom_models::providers::InferenceStream,
            ironloom_models::providers::AdapterError,
        >,
    > {
        Box::pin(async move {
            use ironloom_storage::postgres::changes::{CHANGE_PAGE_LIMIT, ChangeScope};
            let mut cursors = Vec::new();
            for scope in [
                ChangeScope::ResourcePool(DeviceId::new("gpu").unwrap()),
                ChangeScope::Node(self.binding.claim.node_id.clone()),
                ChangeScope::Assignment(self.binding.claim.assignment_id.clone()),
            ] {
                cursors.push(catalog_events::cursor(&self.store, scope).await);
            }
            let admission = self
                .backend
                .engine_inference(&self.binding, &request, &self.resident)
                .await
                .map_err(|_| ironloom_models::providers::AdapterError::Unavailable)?;
            for cursor in &mut cursors {
                *cursor = catalog_events::assert_next(&self.store, cursor).await;
            }
            assert!(
                self.backend
                    .engine_inference(&self.binding, &request, &self.resident)
                    .await
                    .is_err(),
                "a persisted active request cannot dispatch twice"
            );
            self.requests
                .lock()
                .unwrap()
                .push(request.inference_id.clone());
            self.backend
                .engine_inference_completed(&admission, &request.inference_id)
                .await
                .unwrap();
            for cursor in &mut cursors {
                *cursor = catalog_events::assert_next(&self.store, cursor).await;
            }
            self.backend
                .engine_inference_completed(&admission, &request.inference_id)
                .await
                .unwrap();
            for cursor in &cursors {
                assert!(
                    self.store
                        .changes(cursor, CHANGE_PAGE_LIMIT)
                        .await
                        .unwrap()
                        .is_empty()
                );
            }
            // No completion response event has reached the durable role runner yet.
            // Its inference row is still Running, but this exact kernel request is finished.
            let completed = catalog_state(&self.store).await;
            assert!(
                self.backend
                    .engine_inference(&self.binding, &request, &self.resident)
                    .await
                    .is_err(),
                "a physically completed inference cannot be admitted again before response delivery"
            );
            assert_eq!(catalog_state(&self.store).await, completed);
            let (sender, receiver) = tokio::sync::mpsc::channel(2);
            for (kind, text) in [
                (
                    ironloom_workers::factory::StreamKind::TextDelta,
                    "Scripted local response",
                ),
                (ironloom_workers::factory::StreamKind::Completed, ""),
            ] {
                sender
                    .send(
                        ironloom_workers::factory::WorkerEvent::new(
                            ironloom_workers::factory::WorkerEventData {
                                worker_id: request.worker_id.clone(),
                                turn_id: request.turn_id.clone(),
                                item_id: request.item_id.clone(),
                                usage: None,
                                assignment_id: request.assignment_id.clone(),
                                inference_id: Some(request.inference_id.clone()),
                                tool_call_id: None,
                                kind,
                                text: text.into(),
                                state: None,
                            },
                        )
                        .unwrap(),
                    )
                    .await
                    .unwrap();
            }
            Ok(receiver)
        })
    }
    fn cancel(
        &self,
        _: InferenceId,
    ) -> BoxFuture<'_, Result<(), ironloom_models::providers::AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}
impl Fixture {
    async fn case(&self, name: &str, context: &str) -> EngineRequestBinding {
        self.case_with_lease(name, context, Duration::from_secs(120))
            .await
    }
    async fn case_with_lease(
        &self,
        name: &str,
        context: &str,
        lease: Duration,
    ) -> EngineRequestBinding {
        let project = ProjectId::new(name).unwrap();
        let repository = self
            .root
            .path()
            .join("projects")
            .join(name)
            .join("repository");
        std::fs::create_dir_all(&repository).unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec![
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "test: seed resource fixture",
            ],
        ] {
            assert!(
                tokio::process::Command::new("/usr/bin/git")
                    .env_clear()
                    .args(["-c", "core.hooksPath=/dev/null", "-C"])
                    .arg(&repository)
                    .args(args)
                    .output()
                    .await
                    .unwrap()
                    .status
                    .success()
            );
        }
        let command = CommandId::new(format!("project-{name}")).unwrap();
        let Operation::Write(mut batch) = self
            .store
            .begin(
                &self.session.operator_id,
                &command,
                &json!({}),
                &id(command.as_str()),
            )
            .await
            .unwrap()
        else {
            panic!("fresh project")
        };
        batch
            .create_project(&project, name, Some(&id(self.node.as_str())))
            .await
            .unwrap();
        batch.commit(&json!({})).await.unwrap();
        let mut profile = self.profile.clone();
        profile["local_binding"]["options"]["context_tokens"] = json!(context);
        let configured=self.backend.configure(self.session.clone(),decode(json!({"command_id":format!("configure-{name}"),"project_id":project,"expected_revision":"1","changes":{
            "models":[profile],"roles":[{"name":"Fixture worker","role_id":"product-manager","enabled":true,"model_profile_id":"local","reasoning_applicable":false,"reasoning_effort":null,"device_bindings":["gpu"],"instructions_id":"product-manager"}]
        }}))).await.unwrap();
        assert!(
            configured.execution_ready,
            "{:?}",
            configured.unmet_prerequisites
        );
        let conversation = self
            .backend
            .create_conversation(
                self.session.clone(),
                decode(json!({"command_id":format!("conversation-{name}"),"project_id":project})),
            )
            .await
            .unwrap();
        self.backend.command(self.session.clone(),decode(json!({"command_id":format!("input-{name}"),"project_id":project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Synthetic resource admission only"}}}))).await.unwrap();
        let claim = self
            .store
            .claim_next(&self.node, &id("shared-service-instance"), lease)
            .await
            .unwrap()
            .unwrap();
        self.backend
            .prepare_role_engine(
                claim,
                WorkerId::new(format!("worker-{name}")).unwrap(),
                id("product-manager"),
                "Synthetic local role preparation",
            )
            .await
            .unwrap()
    }
    async fn save_files(&self, files: &Value) {
        let revision = self
            .store
            .get("inventory_files", &id("inventory"))
            .await
            .unwrap()
            .unwrap()
            .revision;
        let command = CommandId::new(uuid::Uuid::new_v4().to_string()).unwrap();
        let Operation::Write(mut batch) = self
            .store
            .begin(
                &self.session.operator_id,
                &command,
                &json!({}),
                &id(command.as_str()),
            )
            .await
            .unwrap()
        else {
            panic!("fresh inventory metadata fixture operation")
        };
        batch
            .put(
                "inventory_files",
                &id("inventory"),
                None,
                None,
                Some(revision),
                files,
            )
            .await
            .unwrap();
        batch.commit(&json!({})).await.unwrap();
    }
    async fn state(&self) -> (u64, Value) {
        catalog_state(&self.store).await
    }
}

struct FixtureDatabase {
    auth: Arc<AuthenticationBackend>,
    pool: sqlx::PgPool,
    /// Missing in a process that works on the database of the test that started it.
    database: Option<TestDatabase>,
    manifest: Value,
    installation_root: std::path::PathBuf,
}
/// Waits until a statement of the product waits for the event head that the test holds.
async fn until_blocked_on_head(pool: &sqlx::PgPool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND cardinality(pg_blocking_pids(pid))>0 AND query LIKE '%ironloom.change_heads%')")
            .fetch_one(pool)
            .await
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the product should wait at the held event head");
}
async fn fresh_fixture(owner_lease_ms: u64) -> (Fixture, FixtureDatabase) {
    fresh_fixture_with_slots(owner_lease_ms, 2).await
}
async fn fresh_fixture_with_slots(
    owner_lease_ms: u64,
    pool_slots: u64,
) -> (Fixture, FixtureDatabase) {
    fresh_fixture_with_policy(owner_lease_ms, pool_slots, 120_000).await
}
async fn fresh_fixture_with_policy(
    owner_lease_ms: u64,
    pool_slots: u64,
    observation_age_ms: u64,
) -> (Fixture, FixtureDatabase) {
    fresh_fixture_with_headroom(owner_lease_ms, pool_slots, observation_age_ms, 0).await
}
async fn fresh_fixture_with_headroom(
    owner_lease_ms: u64,
    pool_slots: u64,
    observation_age_ms: u64,
    headroom_bytes: u64,
) -> (Fixture, FixtureDatabase) {
    fresh_fixture_with_catalog(
        owner_lease_ms,
        pool_slots,
        observation_age_ms,
        headroom_bytes,
        true,
    )
    .await
}
async fn fresh_fixture_with_catalog(
    owner_lease_ms: u64,
    pool_slots: u64,
    observation_age_ms: u64,
    headroom_bytes: u64,
    initialize_catalog: bool,
) -> (Fixture, FixtureDatabase) {
    let database = TestDatabase::create().await;
    let (fixture, mut opened) = fixture_on(
        database.options(),
        owner_lease_ms,
        pool_slots,
        observation_age_ms,
        headroom_bytes,
        initialize_catalog,
    )
    .await;
    opened.database = Some(database);
    (fixture, opened)
}
async fn fixture_on(
    options: sqlx::postgres::PgConnectOptions,
    owner_lease_ms: u64,
    pool_slots: u64,
    observation_age_ms: u64,
    headroom_bytes: u64,
    initialize_catalog: bool,
) -> (Fixture, FixtureDatabase) {
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect_with(options)
        .await
        .unwrap();
    let store = Store::from_pool(pool.clone());
    let installation = id("installation");
    store
        .initialize(&installation, b"fixture-token")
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
            decode(json!({"username":"resource-owner","password":"fixture-password-only"})),
            None,
            Some("fixture-token"),
        )
        .await
        .unwrap();
    auth.bootstrap(
        login.session.clone(),
        decode(json!({"token":"fixture-token"})),
    )
    .await
    .unwrap();
    let session = login.session;
    let node = NodeId::new("node").unwrap();
    let host = HostId::new("host").unwrap();
    store
        .enroll_node(
            NodeEnrollment::new(NodeEnrollmentData {
                installation_id: InstallationId::new(installation.as_str()).unwrap(),
                node_id: node.clone(),
                host_id: host.clone(),
                approved_by: session.operator_id.clone(),
                public_key: id("fixture-public-key"),
                key_access_ref: CredentialId::new("fixture-key").unwrap(),
                protocol_revision: Counter::new(1),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let evidence = DeviceEvidence {
        view_id: DeviceId::new("gpu").unwrap(),
        host_id: host.clone(),
        hardware_key: id("nvidia:fixture-uuid"),
        scope: HardwareScope::Global,
        parent_id: None,
    };
    let canonical = reconcile(&[], &host, &[evidence]).unwrap();
    let device_id = canonical[0].pool_id.clone();
    assert_eq!(device_id.as_str(), "gpu");
    let device: DeviceIdentity = decode(
        json!({"device_id":device_id,"host_id":host,"hardware_key":"nvidia:fixture-uuid","reconciled":true}),
    );
    let capabilities: EngineCapabilities = decode(
        json!({"engine":{"name":"scripted","version":"pinned","backend":"cuda","configuration_hash":"configured"},"architectures":["fixture"],"formats":["gguf"],"quantizations":["q4"],"streaming":true,"tools":false,"draft_models":"unsupported","context_cache":"unsupported","batching":"unsupported","multi_gpu":"unsupported","accelerators":[],"max_context_tokens":"4096"}),
    );
    let root = tempfile::tempdir().unwrap();
    let models = root.path().join("models");
    let projects = root.path().join("projects");
    std::fs::create_dir_all(&models).unwrap();
    std::fs::create_dir_all(&projects).unwrap();
    let mut observed = (*device).clone();
    observed.reconciled = false;
    let timestamp = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let resources=LocalResources::new(models.clone(),vec![capabilities.clone()],vec![DeviceView {identity:DeviceIdentity::new(observed).unwrap(),address:NativeAddress::Cuda {uuid:"fixture-uuid".into()},resources:decode(json!({"device_id":device_id,"total_bytes":"110","used_bytes":"0","external_used_bytes":"0","observed_at_ms":timestamp.to_string()}))}],vec![PoolPolicy {device_id:device_id.clone(),headroom_bytes:Counter::new(headroom_bytes),concurrency:Counter::new(pool_slots),observation_max_age_ms:Counter::new(observation_age_ms)}],Counter::new(owner_lease_ms)).unwrap();
    let backend = Arc::new(
        FactoryBackend::new(
            store.clone(),
            auth.clone(),
            grants.clone(),
            BackendInfrastructure {
                node_id: node.clone(),
                providers: BTreeSet::from([id("scripted")]),
                engines: vec![capabilities.engine.clone()],
                devices: vec![device],
                sandbox_available: true,
                projects_root: projects,
            },
        )
        .await
        .unwrap()
        .with_local_resources(Arc::new(resources)),
    );
    backend.configure(session.clone(),decode(json!({"command_id":"global-setup","project_id":null,"expected_revision":"1","changes":{"setup":{"lesson_handling":"project_only","git_identity":{"name":"Fixture Author","email":"fixture@example.invalid"},"delivery_confirmed":true,"publish_branch":false,"merge":false,"deploy":false},"source_accounts":[{"host":"huggingface","access":{"type":"anonymous"}}]}}))).await.unwrap();
    if initialize_catalog {
        backend.reconcile_resource_catalog(&session).await.unwrap();
    }
    let inventory = json!({"inventory_id":"inventory","model":{"repository_id":"huggingface:publisher/model","model_id":"model","source":{"publisher":"publisher","host":"huggingface","repository_url":"https://huggingface.co/publisher/model","revision":"revision","checksum":"manifest","access":"accessible"},"architecture":"fixture","format":"gguf","quantization":"q4","weight_bytes":"40","context_tokens":"4096"},"download_id":"download","transfer_complete":true,"verification":"verified","verified_manifest_hash":"manifest","verified_at_ms":"1","storage_available":true});
    let model: ModelCard = decode(inventory["model"].clone());
    let installation_root = models.join(ironloom_models::sources::downloads::installation_key(
        &model.source,
    ));
    std::fs::create_dir_all(&installation_root).unwrap();
    std::fs::write(installation_root.join("weights"), [0u8; 40]).unwrap();
    let manifest = json!({"inventory_id":"inventory","source":inventory["model"]["source"],"manifest_hash":"manifest","files":[{"path":"weights","bytes":"40","sha256":hex::encode(<sha2::Sha256 as sha2::Digest>::digest([0u8;40])),"checksum_provenance":"computed"}]});
    let Operation::Write(mut batch) = store
        .begin(
            &session.operator_id,
            &CommandId::new("inventory-fixture").unwrap(),
            &json!({}),
            &id("inventory-fixture"),
        )
        .await
        .unwrap()
    else {
        panic!("fresh inventory fixture")
    };
    for (kind, body) in [("inventory", &inventory), ("inventory_files", &manifest)] {
        batch
            .put(kind, &id("inventory"), None, None, None, body)
            .await
            .unwrap();
    }
    batch.commit(&json!({})).await.unwrap();
    let profile = json!({"profile_id":"local","provider":"scripted","model_id":"model","generation_controls":{"max_output_tokens":"128","max_duration_ms":"60000","repetition_window":"16"},"credential_id":null,"billing":"local_estimate","engine":capabilities.engine,"device_bindings":[device_id],"local_binding":{"inventory_id":"inventory","weights":["weights"],"tokenizer":null,"template":null,"options":{"context_tokens":"4096","concurrency":"1","accelerators":[]}}});
    let fixture = Fixture {
        store,
        backend,
        session,
        grants,
        node,
        root,
        profile,
    };
    (
        fixture,
        FixtureDatabase {
            auth,
            pool,
            database: None,
            manifest,
            installation_root,
        },
    )
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn public_claimed_role_admission_preserves_capacity_and_original_authority() {
    let (
        fixture,
        FixtureDatabase {
            auth,
            pool,
            database,
            manifest,
            installation_root,
        },
    ) = fresh_fixture(120_000).await;
    let first = fixture.case("first", "4096").await;
    let second = fixture.case("second", "2048").await;
    let artifact = fixture.backend.engine_artifact(&first).await.unwrap();
    assert_eq!(artifact.selected_files.len(), 1);
    let selected = &artifact.selected_files[0];
    assert_eq!(selected.path, "weights");
    assert_eq!(selected.bytes, Some(Counter::new(40)));
    assert_eq!(
        selected.checksum_provenance,
        FileChecksumProvenance::Computed
    );
    assert_eq!(
        selected.sha256.as_ref().unwrap().as_str(),
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest([0u8; 40]))
    );
    assert_eq!(artifact.root, installation_root.canonicalize().unwrap());
    assert_eq!(artifact.weights, vec![std::path::PathBuf::from("weights")]);
    assert_eq!(
        artifact.native_device.as_ref().unwrap().device,
        first.load.selection.devices[0]
    );
    assert_eq!(
        artifact.requirements.compatibility,
        Compatibility::Supported
    );
    assert_eq!(
        artifact.requirements.target_weight_bytes,
        Some(Counter::new(40))
    );
    assert_eq!(artifact.requirements.total_bytes(), None);
    let before = fixture.state().await;
    assert!(
        fixture
            .backend
            .reserve_engine(&first, &artifact.requirements)
            .await
            .is_err()
    );
    assert_eq!(fixture.state().await, before);
    for worker in [false, true] {
        if worker {
            fixture.grants.deny_worker.store(true, Ordering::SeqCst);
        } else {
            fixture.grants.deny_human.store(true, Ordering::SeqCst);
        }
        assert!(fixture.backend.engine_artifact(&first).await.is_err());
        assert!(
            fixture
                .backend
                .reserve_engine(&first, &requirements())
                .await
                .is_err()
        );
        assert_eq!(fixture.state().await, before);
        fixture.grants.deny_worker.store(false, Ordering::SeqCst);
        fixture.grants.deny_human.store(false, Ordering::SeqCst);
    }
    for corruption in ["manifest", "selected-path", "publisher-only"] {
        let mut invalid = manifest.clone();
        match corruption {
            "manifest" => invalid["manifest_hash"] = json!("foreign-manifest"),
            "selected-path" => invalid["files"][0]["path"] = json!("unselected-file"),
            _ => invalid["files"][0]["checksum_provenance"] = json!("publisher"),
        }
        fixture.save_files(&invalid).await;
        assert!(
            fixture.backend.engine_artifact(&first).await.is_err(),
            "{corruption}"
        );
        assert!(
            fixture
                .backend
                .reserve_engine(&first, &requirements())
                .await
                .is_err(),
            "{corruption}"
        );
        assert_eq!(fixture.state().await, before);
        fixture.save_files(&manifest).await;
    }
    for field in ["device_id", "host_id", "hardware_key"] {
        let mut changed = first.clone();
        let mut load = serde_json::to_value(&changed.load).unwrap();
        load["selection"]["devices"][0][field] = json!("foreign-placement");
        changed.load = decode(load);
        assert!(
            fixture.backend.engine_artifact(&changed).await.is_err(),
            "{field}"
        );
        assert!(
            fixture
                .backend
                .reserve_engine(&changed, &requirements())
                .await
                .is_err(),
            "{field}"
        );
        assert_eq!(fixture.state().await, before);
    }
    let mut foreign = first.clone();
    foreign.claim.fence = Counter::new(first.claim.fence.get() + 1);
    assert!(
        fixture
            .backend
            .reserve_engine(&foreign, &requirements())
            .await
            .is_err()
    );
    assert_eq!(fixture.state().await, before);
    let mut changed = first.clone();
    let mut load = (*changed.load).clone();
    let mut selection = (*load.selection).clone();
    selection.checkpoint_hash = Some(id("foreign-manifest"));
    load.selection = ModelSelection::new(selection).unwrap();
    changed.load = EngineLoadRequest::new(load).unwrap();
    assert!(fixture.backend.engine_artifact(&changed).await.is_err());
    assert_eq!(fixture.state().await, before);
    let configured = fixture.case("configuration-change", "4096").await;
    let mut changed_profile = fixture.profile.clone();
    changed_profile["local_binding"]["weights"] = json!(["other-weights"]);
    fixture.backend.configure(fixture.session.clone(),decode(json!({"command_id":"change-bound-files","project_id":configured.claim.project_id,"expected_revision":"2","changes":{"models":[changed_profile]}}))).await.unwrap();
    assert!(fixture.backend.engine_artifact(&configured).await.is_err());
    assert!(
        fixture
            .backend
            .reserve_engine(&configured, &requirements())
            .await
            .is_err()
    );
    assert_eq!(fixture.state().await, before);
    let third = fixture.case("fitting-third", "1024").await;
    assert_ne!(first.load.options, second.load.options);
    let demand = requirements();
    let (a, b) = tokio::join!(
        fixture.backend.reserve_engine(&first, &demand),
        fixture.backend.reserve_engine(&second, &demand)
    );
    assert_eq!(
        usize::from(a.is_ok()) + usize::from(b.is_ok()),
        1,
        "two distinct 60-byte requests cannot share one 110-byte pool"
    );
    let (winner, admission) = if let Ok(admission) = a {
        (&first, admission)
    } else {
        (&second, b.unwrap())
    };
    assert_eq!(admission.reservations.len(), 1);
    assert_eq!(admission.reservations[0].bytes, Counter::new(60));
    assert_eq!(
        fixture
            .backend
            .engine_load(winner, &winner.load, &admission.reservations)
            .await
            .unwrap(),
        admission.resident_id
    );
    // A second real assignment on this same service instance selects the exact
    // same resident key, but cannot consume the original in-progress load.
    let context = if winner.claim.assignment_id == first.claim.assignment_id {
        "4096"
    } else {
        "2048"
    };
    let other_assignment = fixture
        .case("same-selection-other-assignment", context)
        .await;
    assert_ne!(
        other_assignment.claim.assignment_id,
        winner.claim.assignment_id
    );
    assert_ne!(other_assignment.worker_id, winner.worker_id);
    assert_eq!(other_assignment.claim.instance, winner.claim.instance);
    assert_eq!(other_assignment.claim.node_id, winner.claim.node_id);
    assert_eq!(other_assignment.load, winner.load);
    let loading = fixture.state().await;
    assert!(
        fixture
            .backend
            .engine_load(
                &other_assignment,
                &other_assignment.load,
                &admission.reservations
            )
            .await
            .is_err(),
        "another assignment must not consume the original Loading reservations"
    );
    assert_eq!(fixture.state().await, loading);
    assert_eq!(
        fixture
            .backend
            .engine_load(winner, &winner.load, &admission.reservations)
            .await
            .unwrap(),
        admission.resident_id,
        "the original Loading owner remains authorized"
    );
    #[cfg(target_os = "linux")]
    let (mut owned_helper, _key_file) = {
        use ironloom_models::engines::runtime::{EngineAuthority, HelperLaunch};
        use ironloom_runtime::backend::{EngineCallbacks, EngineHelperPolicy};
        use std::os::unix::fs::MetadataExt;
        let key = tempfile::NamedTempFile::new().unwrap();
        let executable = std::path::PathBuf::from("/usr/bin/python3");
        let digest: [u8; 32] =
            <sha2::Sha256 as sha2::Digest>::digest(std::fs::read(&executable).unwrap()).into();
        let policy = EngineHelperPolicy::new(
            winner.load.selection.engine.clone().unwrap(),
            executable.clone(),
            digest,
            env!("CARGO_BIN_EXE_ironloom").into(),
        )
        .unwrap();
        let callbacks =
            EngineCallbacks::new(fixture.backend.clone(), winner.clone(), admission.clone())
                .with_helper(policy);
        assert_eq!(
            callbacks.artifact(&winner.load).await.unwrap().root,
            artifact.root
        );
        assert_eq!(
            callbacks
                .resources(winner.load.selection.engine.clone().unwrap())
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            callbacks
                .load(&winner.load, &admission.reservations)
                .await
                .unwrap(),
            admission.resident_id
        );
        let mut changed_request = (*winner.load).clone();
        changed_request.options = other_assignment.load.options.clone();
        let mut selection = (*changed_request.selection).clone();
        selection.model_id = id("foreign-model");
        changed_request.selection =
            ironloom_models::factory::ModelSelection::new(selection).unwrap();
        let changed_request = EngineLoadRequest::new(changed_request).unwrap();
        assert!(callbacks.artifact(&changed_request).await.is_err());
        let expected_executable = std::fs::metadata(&executable).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let mut command = tokio::process::Command::new(executable);
        command.args(["-c", "import socket,sys,time; s=socket.socket(); s.bind(('127.0.0.1',int(sys.argv[1]))); s.listen(1); c,a=s.accept(); time.sleep(60)"])
            .arg(port.to_string()).env_clear().current_dir(&artifact.root);
        let mut helper = callbacks
            .spawn_helper(
                &winner.load,
                admission.resident_id.clone(),
                HelperLaunch {
                    command,
                    endpoint: url::Url::parse(&format!("http://127.0.0.1:{port}/v1/")).unwrap(),
                    credential_file: key.path().to_owned(),
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                assert!(
                    helper.child.try_wait().unwrap().is_none(),
                    "owned helper must actually execute the pinned fixture binary"
                );
                if let Ok(actual) =
                    std::fs::metadata(format!("/proc/{}/exe", helper.child.id().unwrap()))
                    && actual.dev() == expected_executable.dev()
                    && actual.ino() == expected_executable.ino()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("original pinned helper reached exec");
        let connection = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(connection) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                    break connection;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let local = connection.local_addr().unwrap();
        let remote = connection.peer_addr().unwrap();
        let before_connection = fixture.state().await;
        callbacks
            .helper_connection(&helper.process_id, local, remote)
            .await
            .unwrap();
        assert!(
            callbacks
                .helper_connection(&id("foreign-helper"), local, remote)
                .await
                .is_err()
        );
        assert_eq!(
            fixture.state().await,
            before_connection,
            "peer verification never mutates resource ownership"
        );
        let saved = fixture.state().await;
        let load = saved.1["loads"]
            .as_array()
            .unwrap()
            .iter()
            .find(|load| load["resident_id"] == json!(admission.resident_id))
            .unwrap();
        assert_eq!(load["helper"]["id"], json!(helper.process_id));
        assert_eq!(load["helper"]["phase"], "running");
        assert_eq!(
            load["helper"]["child"]["pid"],
            helper.child.id().unwrap().to_string()
        );
        assert_eq!(helper.executable_pins.len(), 2);
        (helper, key)
    };
    let mut fitting = (*requirements()).clone();
    fitting.cache_bytes = Some(Counter::new(5));
    fitting.runtime_overhead_bytes = Some(Counter::new(5));
    let fitting = EngineRequirements::new(fitting).unwrap();
    let third_admission = fixture
        .backend
        .reserve_engine(&third, &fitting)
        .await
        .unwrap();
    assert_eq!(third_admission.reservations[0].bytes, Counter::new(50));
    assert_ne!(third_admission.resident_id, admission.resident_id);
    let local_resident: Residency = decode(json!({
        "resident_id":third_admission.resident_id,"selection":third.load.selection,
        "draft":third.load.options.draft,"observed_cache_bytes":null,"active_requests":"0",
        "last_used_at_ms":"1","reserved_bytes":"50"
    }));
    fixture
        .backend
        .engine_loaded(&third_admission, &local_resident)
        .await
        .unwrap();
    let requests = Arc::new(std::sync::Mutex::new(vec![]));
    let provider: Arc<dyn ironloom_models::providers::Provider> = Arc::new(LocalRequest {
        store: fixture.store.clone(),
        requests: requests.clone(),
        backend: fixture.backend.clone(),
        binding: third.clone(),
        resident: local_resident,
    });
    // Two public role responses must prepare distinct real inference identities;
    // fencing a completed ID must not become a blanket ban on subsequent work.
    for _ in 0..2 {
        let response = fixture
            .backend
            .clone()
            .start_role_response(
                third.claim.clone(),
                third.worker_id.clone(),
                third.role_id.clone(),
                "Synthetic local role preparation".into(),
                BTreeMap::from([(id("scripted"), provider.clone())]),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.text.as_deref(), Some("Scripted local response"));
    }
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_ne!(requests[0], requests[1]);
    }
    let used = fixture.state().await;
    let used_resident = used.1["ledger"]["residents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|resident| resident["resident_id"] == json!(third_admission.resident_id))
        .unwrap();
    assert_eq!(used_resident["active"], json!([]));
    assert!(
        used_resident["last_used_at_ms"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            > 1
    );
    {
        use ironloom_models::engines::runtime::EngineAuthority;
        use ironloom_runtime::backend::EngineCallbacks;
        let callbacks = EngineCallbacks::new(
            fixture.backend.clone(),
            third.clone(),
            third_admission.clone(),
        );
        let observed: Residency = decode(json!({
            "resident_id":third_admission.resident_id,"selection":third.load.selection,
            "draft":third.load.options.draft,"observed_cache_bytes":null,"active_requests":"0",
            "last_used_at_ms":"1","reserved_bytes":"50"
        }));
        callbacks.unload(&observed).await.unwrap();
        let unloading = fixture.state().await;
        assert_eq!(
            unloading.1["ledger"]["reservations"],
            used.1["ledger"]["reservations"]
        );
        callbacks.unload(&observed).await.unwrap();
        assert_eq!(
            fixture.state().await,
            unloading,
            "unload retry retains original claims until confirmed stop"
        );
    }
    let admitted = fixture.state().await;
    let mut forged = admission.reservations.clone();
    let mut claim = (*forged[0]).clone();
    claim.bytes = Counter::new(1);
    forged[0] = ironloom_policy::factory::ResourceReservation::new(claim).unwrap();
    assert!(
        fixture
            .backend
            .engine_load(winner, &winner.load, &forged)
            .await
            .is_err()
    );
    assert_eq!(fixture.state().await, admitted);
    fixture
        .store
        .revoke_session(&fixture.session.session_id, &fixture.session.operator_id)
        .await
        .unwrap();
    assert!(fixture.backend.engine_artifact(winner).await.is_err());
    assert!(
        fixture
            .backend
            .engine_load(winner, &winner.load, &admission.reservations)
            .await
            .is_err()
    );
    assert_eq!(fixture.state().await, admitted);
    // Physical completion is durable even after the original human session is revoked.
    // Recording those facts never grants that caller permission to use the loaded model.
    let observed: Residency = decode(json!({
        "resident_id":admission.resident_id,
        "selection":winner.load.selection,
        "draft":winner.load.options.draft,
        "observed_cache_bytes":null,
        "active_requests":"0",
        "last_used_at_ms":"1",
        "reserved_bytes":"60"
    }));
    let mut foreign_owner = admission.clone();
    foreign_owner.owner.fence = Counter::new(admission.owner.fence.get() + 1);
    assert!(
        fixture
            .backend
            .engine_loaded(&foreign_owner, &observed)
            .await
            .is_err()
    );
    assert_eq!(fixture.state().await, admitted);
    fixture
        .backend
        .engine_loaded(&admission, &observed)
        .await
        .unwrap();
    let loaded = fixture.state().await;
    let resident = loaded.1["ledger"]["residents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|resident| resident["resident_id"] == json!(admission.resident_id))
        .unwrap();
    assert_eq!(resident["state"], "ready");
    assert_eq!(
        loaded.1["ledger"]["reservations"],
        admitted.1["ledger"]["reservations"]
    );
    fixture
        .backend
        .engine_loaded(&admission, &observed)
        .await
        .unwrap();
    assert_eq!(
        fixture.state().await,
        loaded,
        "confirmed load replay is idempotent"
    );
    let renewed = fixture
        .backend
        .renew_engine_residency(&admission)
        .await
        .unwrap();
    assert_eq!(renewed.resident_id, admission.resident_id);
    assert_eq!(renewed.owner.fence, admission.owner.fence);
    assert!(renewed.owner.expires_at_ms > admission.owner.expires_at_ms);
    assert!(
        fixture
            .backend
            .engine_load(winner, &winner.load, &renewed.reservations)
            .await
            .is_err()
    );
    fixture.backend.engine_uncertain(&renewed).await.unwrap();
    let uncertain = fixture.state().await;
    assert_eq!(
        uncertain.1["ledger"]["reservations"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(
        fixture
            .backend
            .renew_engine_residency(&renewed)
            .await
            .is_err()
    );
    assert_eq!(
        fixture.state().await,
        uncertain,
        "uncertainty cannot reclaim or renew ownership"
    );
    #[cfg(target_os = "linux")]
    {
        owned_helper.child.start_kill().unwrap();
        owned_helper.child.wait().await.unwrap();
        fixture
            .backend
            .engine_helper_stopped(&renewed, &owned_helper.process_id)
            .await
            .unwrap();
        let stopped = fixture.state().await;
        let resident = stopped.1["ledger"]["residents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|resident| resident["resident_id"] == json!(admission.resident_id))
            .unwrap();
        assert_eq!(resident["state"], "stopped");
        assert_eq!(
            stopped.1["ledger"]["reservations"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        fixture
            .backend
            .engine_helper_stopped(&renewed, &owned_helper.process_id)
            .await
            .unwrap();
        assert_eq!(
            fixture.state().await,
            stopped,
            "confirmed original helper stop is idempotent"
        );
    }
    // The reviewed response owner opens the shared dedicated listener; close that original
    // store before dropping this fixture's successful disposable database.
    fixture.store.close().await;
    drop(fixture);
    drop(auth);
    pool.close().await;
    database.unwrap().remove().await;
}

struct ScriptStop {
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}
#[derive(Default)]
struct ScriptKernel {
    stop_gate: std::sync::Mutex<Option<Arc<ScriptStop>>>,
    alive: AtomicBool,
    fail_stop: AtomicBool,
    active: std::sync::Mutex<Option<InferenceId>>,
    requests: std::sync::Mutex<Vec<InferenceRequest>>,
    outputs: std::sync::Mutex<
        Vec<Option<tokio::sync::mpsc::Sender<ironloom_workers::factory::WorkerEvent>>>,
    >,
    cancelled: std::sync::Mutex<Vec<InferenceId>>,
}
impl ironloom_models::providers::Provider for ScriptKernel {
    fn stream(
        &self,
        request: InferenceRequest,
    ) -> BoxFuture<
        '_,
        Result<
            ironloom_models::providers::InferenceStream,
            ironloom_models::providers::AdapterError,
        >,
    > {
        Box::pin(async move {
            *self.active.lock().unwrap() = Some(request.inference_id.clone());
            self.requests.lock().unwrap().push(request);
            let (sender, receiver) = tokio::sync::mpsc::channel(8);
            self.outputs.lock().unwrap().push(Some(sender));
            Ok(receiver)
        })
    }
    fn cancel(
        &self,
        request: InferenceId,
    ) -> BoxFuture<'_, Result<(), ironloom_models::providers::AdapterError>> {
        Box::pin(async move {
            self.cancelled.lock().unwrap().push(request);
            Ok(())
        })
    }
}
impl ironloom_models::engines::runtime::Kernel for ScriptKernel {
    fn state(
        &self,
    ) -> BoxFuture<
        '_,
        Result<
            ironloom_models::engines::runtime::KernelState,
            ironloom_models::providers::AdapterError,
        >,
    > {
        Box::pin(async move {
            Ok(ironloom_models::engines::runtime::KernelState {
                alive: self.alive.load(Ordering::SeqCst),
                active: Some(self.active.lock().unwrap().clone().into_iter().collect()),
                cache_bytes: None,
                last_used_at_ms: None,
            })
        })
    }
    fn stop(&self) -> BoxFuture<'_, Result<(), ironloom_models::providers::AdapterError>> {
        Box::pin(async move {
            let gate = self.stop_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.entered.add_permits(1);
                gate.release.acquire().await.unwrap().forget();
            }
            if self.fail_stop.load(Ordering::SeqCst) {
                return Err(ironloom_models::providers::AdapterError::Unavailable);
            }
            self.alive.store(false, Ordering::SeqCst);
            Ok(())
        })
    }
}
struct ScriptDriver {
    capabilities: EngineCapabilities,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
    kernel: Arc<ScriptKernel>,
}
impl ironloom_models::engines::runtime::Driver for ScriptDriver {
    fn capabilities(&self) -> EngineCapabilities {
        self.capabilities.clone()
    }
    fn load<'a>(
        &'a self,
        _: &'a EngineLoadRequest,
        _: ironloom_models::engines::runtime::Artifact,
        _: ResidentModelId,
    ) -> BoxFuture<
        'a,
        Result<
            Arc<dyn ironloom_models::engines::runtime::Kernel>,
            ironloom_models::providers::AdapterError,
        >,
    > {
        Box::pin(async move {
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
            self.kernel.alive.store(true, Ordering::SeqCst);
            Ok(self.kernel.clone() as Arc<dyn ironloom_models::engines::runtime::Kernel>)
        })
    }
}
fn scripted_driver(binding: &EngineRequestBinding) -> Arc<ScriptDriver> {
    Arc::new(ScriptDriver {
        capabilities: decode(
            json!({"engine":binding.load.selection.engine,"architectures":["fixture"],"formats":["gguf"],"quantizations":["q4"],"streaming":true,"tools":false,"draft_models":"unsupported","context_cache":"unsupported","batching":"unsupported","multi_gpu":"unsupported","accelerators":[],"max_context_tokens":"4096"}),
        ),
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
        kernel: Arc::new(ScriptKernel::default()),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct ScriptInstallation {
    driver: Arc<ScriptDriver>,
    complete: bool,
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ironloom_runtime::local_engines::LocalEngineInstallation for ScriptInstallation {
    fn capabilities(&self) -> EngineCapabilities {
        self.driver.capabilities.clone()
    }
    fn requirements(
        &self,
        artifact: &ironloom_models::engines::runtime::Artifact,
    ) -> Result<EngineRequirements, ironloom_models::providers::AdapterError> {
        Ok(if self.complete {
            requirements()
        } else {
            artifact.requirements.clone()
        })
    }
    fn driver(
        &self,
        _: Arc<dyn ironloom_models::engines::runtime::EngineAuthority>,
    ) -> Result<
        Arc<dyn ironloom_models::engines::runtime::Driver>,
        ironloom_models::providers::AdapterError,
    > {
        Ok(self.driver.clone())
    }
    #[cfg(target_os = "linux")]
    fn helper(&self) -> Option<ironloom_runtime::backend::EngineHelperPolicy> {
        None
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn configured_local_role_reuses_only_its_original_physical_handle() {
    use tracing::instrument::WithSubscriber;
    let spans = opentelemetry_sdk::trace::InMemorySpanExporter::default();
    let traces = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_simple_exporter(spans.clone())
        .build();
    let logs = opentelemetry_sdk::logs::InMemoryLogExporter::default();
    let logger = opentelemetry_sdk::logs::SdkLoggerProvider::builder()
        .with_simple_exporter(logs.clone())
        .build();
    ironloom_test_support::keep_log_points_on();
    let telemetry = ironloom_observability::telemetry::Telemetry::new(
        traces.clone(),
        logger.clone(),
        opentelemetry_sdk::metrics::SdkMeterProvider::builder().build(),
    );
    async {
    use ironloom_runtime::{backend::AssignmentProgress, local_engines::LocalEngineOwners};
    const WAIT: Duration = Duration::from_secs(5);
    const CONTEXT: &str = "4096";
    const BRIEF: &str = "Synthetic local role preparation";
    let (mut fixture, database) = fresh_fixture(60_000).await;
    let binding = fixture.case("physical-first", CONTEXT).await;
    let driver = scripted_driver(&binding);
    let baseline = fixture.state().await;
    let missing = LocalEngineOwners::new(vec![]).unwrap();
    assert!(
        missing
            .prepare_role(
                fixture.backend.clone(),
                binding.claim.clone(),
                binding.worker_id.clone(),
                binding.role_id.clone(),
                BRIEF
            )
            .await
            .is_err()
    );
    assert_eq!(fixture.state().await, baseline);
    let unknown = LocalEngineOwners::new(vec![Arc::new(ScriptInstallation {
        driver: driver.clone(),
        complete: false,
    })])
    .unwrap();
    assert!(
        unknown
            .prepare_role(
                fixture.backend.clone(),
                binding.claim.clone(),
                binding.worker_id.clone(),
                binding.role_id.clone(),
                BRIEF
            )
            .await
            .is_err()
    );
    assert_eq!(
        fixture.state().await,
        baseline,
        "unknown demand must not reserve or enter a driver"
    );
    assert_eq!(driver.entered.available_permits(), 0);
    let installation = Arc::new(ScriptInstallation {
        driver: driver.clone(),
        complete: true,
    });
    let reader = Arc::new(ScriptedRefreshRead::default());
    reader.release.add_permits(1);
    let observer = Arc::new(ironloom_models::devices::native::NativeDevices::new(
        binding.load.selection.devices[0].host_id.clone(),
        ironloom_models::devices::native::Probe::Nvidia,
        reader.clone(),
    ));
    fixture.grants.deny_manage.store(true, Ordering::SeqCst);
    assert!(
        fixture
            .backend
            .refresh_resource_catalog(&fixture.session, &observer)
            .await
            .is_err()
    );
    assert_eq!(fixture.state().await, baseline);
    let unobserved = LocalEngineOwners::new(vec![installation.clone()]).unwrap();
    assert!(
        unobserved
            .prepare_role(
                fixture.backend.clone(),
                binding.claim.clone(),
                binding.worker_id.clone(),
                binding.role_id.clone(),
                BRIEF
            )
            .await
            .is_err()
    );
    assert_eq!(
        fixture.state().await,
        baseline,
        "a constructor snapshot cannot authorize a fresh fit"
    );
    let owners = Arc::new(
        LocalEngineOwners::new(vec![installation.clone()])
            .unwrap()
            .with_observer(observer),
    );
    fixture.backend = Arc::new((*fixture.backend).clone().with_local_engines(&owners));
    driver.release.add_permits(1);
    let first = owners
        .prepare_role(
            fixture.backend.clone(),
            binding.claim.clone(),
            binding.worker_id.clone(),
            binding.role_id.clone(),
            BRIEF,
        )
        .await
        .unwrap();
    assert_eq!(driver.entered.available_permits(), 1);
    let ready = fixture.state().await;
    let reconstructed = LocalEngineOwners::new(vec![installation]).unwrap();
    let reconstructed_started = std::time::Instant::now();
    assert!(
        reconstructed
            .prepare_role(
                fixture.backend.clone(),
                binding.claim.clone(),
                binding.worker_id.clone(),
                binding.role_id.clone(),
                BRIEF
            )
            .await
            .is_err(),
        "Ready metadata cannot recreate a missing physical handle"
    );
    let reconstructed_elapsed = reconstructed_started.elapsed();
    logger.force_flush().unwrap();
    let observed = logs.get_emitted_logs().unwrap();
    let reuse = observed.iter().filter(|log| log.record.attributes_iter().any(|(key, value)| {
        key.as_str() == "operation" && value == &opentelemetry::logs::AnyValue::from("engine.reuse")
    })).collect::<Vec<_>>();
    assert_eq!(reuse.len(), 1, "initial physical load is not reuse");
    assert!(reuse[0].record.attributes_iter().any(|(key, value)| {
        key.as_str() == "outcome" && value == &opentelemetry::logs::AnyValue::from("error")
    }), "Ready metadata without its original handle must not report successful reuse");
    let duration = reuse[0].record.attributes_iter().find_map(|(key, value)| {
        if key.as_str() == "duration_s" && let opentelemetry::logs::AnyValue::Double(value) = value {
            Some(*value)
        } else { None }
    }).unwrap();
    assert!(duration > 0.0 && duration <= reconstructed_elapsed.as_secs_f64(),
        "reuse duration belongs to the awaited attempt, not a later synthetic success");
    assert_eq!(fixture.state().await, ready);
    fixture.grants.deny_manage.store(false, Ordering::SeqCst);
    let second = fixture.case("physical-second", CONTEXT).await;
    fixture.grants.deny_manage.store(true, Ordering::SeqCst);
    let task = fixture
        .backend
        .clone()
        .start_configured_assignment(second.claim.clone());
    tokio::time::timeout(WAIT, async {
        while driver.kernel.requests.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        driver.entered.available_permits(),
        1,
        "the configured role must reuse one physical load"
    );
    assert_eq!(
        reader.calls.load(Ordering::SeqCst),
        1,
        "Ready reuse must not depend on another pressure capture"
    );
    let request = driver.kernel.requests.lock().unwrap()[0].clone();
    assert_eq!(request.assignment_id, second.claim.assignment_id);
    assert_ne!(request.worker_id, binding.worker_id);
    let call = json!({"tool_call_id":"physical-complete","name":"workflow","arguments":{"action":"complete","summary":"Scripted local role result"}});
    let sender = driver.kernel.outputs.lock().unwrap()[0]
        .as_ref()
        .unwrap()
        .clone();
    sender.send(decode(json!({"worker_id":request.worker_id,"turn_id":request.turn_id,"item_id":request.item_id,"assignment_id":request.assignment_id,"inference_id":request.inference_id,"tool_call_id":"physical-complete","kind":"tool_ready","text":call.to_string(),"usage":null,"state":null}))).await.unwrap();
    drop(sender); // Release the fixture's extra producer so the original drain receives EOF.
    driver
        .kernel
        .finish(Some(ironloom_workers::factory::StreamKind::Completed))
        .await;
    assert!(matches!(
        tokio::time::timeout(WAIT, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        AssignmentProgress::RoleWorkFinished(_)
    ));
    assert!(
        owners
            .evict_idle(&fixture.backend, &[DeviceId::new("gpu").unwrap()])
            .await
            .unwrap()
    );
    assert!(!driver.kernel.alive.load(Ordering::SeqCst));
    assert!(
        fixture.state().await.1["ledger"]["reservations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    drop(first);
    drop(owners);
    drop(reconstructed);
    drop(unknown);
    drop(driver);
    database.cleanup(fixture).await;
    }.with_subscriber(telemetry.dispatch()).await;
    traces.force_flush().unwrap();
    logger.force_flush().unwrap();
    let observed = logs.get_emitted_logs().unwrap();
    let reuse = observed
        .iter()
        .filter(|log| {
            log.record.attributes_iter().any(|(key, value)| {
                key.as_str() == "operation"
                    && value == &opentelemetry::logs::AnyValue::from("engine.reuse")
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reuse.len(),
        2,
        "one missing-handle attempt and one actual configured reuse"
    );
    for outcome in ["error", "ok"] {
        assert_eq!(
            reuse
                .iter()
                .filter(|log| log.record.attributes_iter().any(|(key, value)| {
                    key.as_str() == "outcome"
                        && value == &opentelemetry::logs::AnyValue::from(outcome.to_owned())
                }))
                .count(),
            1,
            "reuse settles its actual result exactly once"
        );
    }
    let spans = spans.get_finished_spans().unwrap();
    for operation in [
        "engine.prepare",
        "engine.load",
        "engine.evict",
        "engine.cleanup",
        "tool.workflow",
    ] {
        let span = spans.iter().find(|span| {
            span.attributes
                .iter()
                .any(|field| field.key.as_str() == "operation" && field.value.as_str() == operation)
        });
        assert!(span.is_some(), "actual owned path must export {operation}");
        let span = span.unwrap();
        for field in [
            "ironloom.project.id",
            "ironloom.assignment.id",
            "ironloom.worker.id",
            "ironloom.worker.role",
            "ironloom.attempt.fence",
        ] {
            assert!(
                span.attributes
                    .iter()
                    .any(|value| value.key.as_str() == field),
                "{operation} omits {field}"
            );
        }
    }
    assert!(
        spans
            .iter()
            .filter(|span| span
                .attributes
                .iter()
                .any(|field| field.key.as_str() == "operation"
                    && field.value.as_str() == "engine.load"))
            .all(|span| span
                .attributes
                .iter()
                .any(|field| field.key.as_str() == "ironloom.model.id"))
    );
    assert!(!format!("{spans:?}").contains("Scripted local role result"));
    telemetry.shutdown();
}
#[cfg(target_os = "linux")]
struct LargeInstallation(Arc<ScriptDriver>);
#[cfg(target_os = "linux")]
impl ironloom_runtime::local_engines::LocalEngineInstallation for LargeInstallation {
    fn capabilities(&self) -> EngineCapabilities {
        self.0.capabilities.clone()
    }
    fn requirements(
        &self,
        _: &ironloom_models::engines::runtime::Artifact,
    ) -> Result<EngineRequirements, ironloom_models::providers::AdapterError> {
        Ok(decode(
            json!({"compatibility":"supported","reason":"Explicit synthetic 600000-byte demand","target_weight_bytes":"40","draft_weight_bytes":"0","cache_bytes":"10","runtime_overhead_bytes":"599950","accelerator_bytes":"0"}),
        ))
    }
    fn driver(
        &self,
        _: Arc<dyn ironloom_models::engines::runtime::EngineAuthority>,
    ) -> Result<
        Arc<dyn ironloom_models::engines::runtime::Driver>,
        ironloom_models::providers::AdapterError,
    > {
        Ok(self.0.clone())
    }
    #[cfg(target_os = "linux")]
    fn helper(&self) -> Option<ironloom_runtime::backend::EngineHelperPolicy> {
        None
    }
}

#[cfg(target_os = "linux")]
async fn finish_configured_local(
    task: tokio::task::JoinHandle<
        ironloom_runtime::backend::OwnedTaskResult<ironloom_runtime::backend::AssignmentProgress>,
    >,
    driver: &ScriptDriver,
) {
    const WAIT: Duration = Duration::from_secs(5);
    tokio::time::timeout(WAIT, async {
        while driver.kernel.requests.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let request = driver
        .kernel
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    let call = json!({"tool_call_id":"capacity-complete","name":"workflow","arguments":{"action":"complete","summary":"Scripted capacity result"}});
    let sender = driver
        .kernel
        .outputs
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .as_ref()
        .unwrap()
        .clone();
    sender.send(decode(json!({"worker_id":request.worker_id,"turn_id":request.turn_id,"item_id":request.item_id,"assignment_id":request.assignment_id,"inference_id":request.inference_id,"tool_call_id":"capacity-complete","kind":"tool_ready","text":call.to_string(),"usage":null,"state":null}))).await.unwrap();
    driver
        .kernel
        .finish(Some(ironloom_workers::factory::StreamKind::Completed))
        .await;
    assert!(matches!(
        tokio::time::timeout(WAIT, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        ironloom_runtime::backend::AssignmentProgress::RoleWorkFinished(_)
    ));
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn configured_memory_shortage_evicts_original_idle_weights_then_captures_before_retry() {
    use ironloom_runtime::local_engines::LocalEngineOwners;
    let (mut fixture, database) = fresh_fixture(60_000).await;
    let first = fixture.case("pressure-original", "4096").await;
    let driver = scripted_driver(&first);
    let reader = Arc::new(ScriptedRefreshRead::default());
    reader.release.add_permits(3);
    let observer = Arc::new(ironloom_models::devices::native::NativeDevices::new(
        first.load.selection.devices[0].host_id.clone(),
        ironloom_models::devices::native::Probe::Nvidia,
        reader.clone(),
    ));
    let owners = Arc::new(
        LocalEngineOwners::new(vec![Arc::new(LargeInstallation(driver.clone()))])
            .unwrap()
            .with_observer(observer),
    );
    fixture.backend = Arc::new((*fixture.backend).clone().with_local_engines(&owners));
    driver.release.add_permits(2);
    let original = owners
        .prepare_role(
            fixture.backend.clone(),
            first.claim.clone(),
            first.worker_id.clone(),
            first.role_id.clone(),
            "Synthetic local role preparation",
        )
        .await
        .unwrap();
    let resident = fixture.state().await.1["ledger"]["residents"][0]["resident_id"].clone();
    let next = fixture.case("pressure-new", "2048").await;
    let task = fixture
        .backend
        .clone()
        .start_configured_assignment(next.claim.clone());
    finish_configured_local(task, &driver).await;
    let state = fixture.state().await;
    assert_eq!(
        reader.calls.load(Ordering::SeqCst),
        3,
        "new fit, failed fit and post-stop fit each require their actual capture"
    );
    assert_eq!(driver.entered.available_permits(), 2);
    assert_eq!(
        state.1["ledger"]["residents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["resident_id"] == resident)
            .unwrap()["state"],
        "stopped"
    );
    assert_eq!(
        state.1["ledger"]["reservations"].as_array().unwrap().len(),
        1
    );
    assert!(
        owners
            .evict_idle(&fixture.backend, &[DeviceId::new("gpu").unwrap()])
            .await
            .unwrap()
    );
    drop(original);
    drop(owners);
    drop(driver);
    database.cleanup(fixture).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn resource_drain_waits_for_committed_terminal_events_after_wait_publication() {
    use tracing::instrument::WithSubscriber;
    let logs = opentelemetry_sdk::logs::InMemoryLogExporter::default();
    let logger = opentelemetry_sdk::logs::SdkLoggerProvider::builder()
        .with_simple_exporter(logs.clone())
        .build();
    ironloom_test_support::keep_log_points_on();
    let telemetry = ironloom_observability::telemetry::Telemetry::new(
        opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_sampler(opentelemetry_sdk::trace::Sampler::AlwaysOff)
            .build(),
        logger.clone(),
        opentelemetry_sdk::metrics::SdkMeterProvider::builder().build(),
    );
    async {
    use ironloom_runtime::{backend::AssignmentProgress, local_engines::LocalEngineOwners};
    use ironloom_storage::postgres::{
        Batch,
        changes::ChangeScope,
        mutations::MutationState,
        paths::{PathAccess, PathArea, PathOperation},
        processes::ProcessState,
    };
    const WAIT: Duration = Duration::from_secs(5);
    const BLOCKED: Duration = Duration::from_millis(30);
    async fn original_batch(fixture: &Fixture, name: &str) -> Box<Batch> {
        let Operation::Write(batch) = fixture
            .store
            .begin(
                &fixture.session.operator_id,
                &CommandId::new(name).unwrap(),
                &json!({}),
                &id(name),
            )
            .await
            .unwrap()
        else {
            panic!("fresh observation");
        };
        batch
    }
    for disconnected in [false, true] {
        let (mut fixture, database) = fresh_fixture_with_slots(60_000, 1).await;
        let first = fixture.case("drain-idle-original", "4096").await;
        let driver = scripted_driver(&first);
        let reader = Arc::new(ScriptedRefreshRead::default());
        reader.release.add_permits(4);
        let observer = Arc::new(ironloom_models::devices::native::NativeDevices::new(
            first.load.selection.devices[0].host_id.clone(),
            ironloom_models::devices::native::Probe::Nvidia,
            reader,
        ));
        let owners = Arc::new(
            LocalEngineOwners::new(vec![Arc::new(ScriptInstallation {
                driver: driver.clone(),
                complete: true,
            })])
            .unwrap()
            .with_observer(observer),
        );
        fixture.backend = Arc::new((*fixture.backend).clone().with_local_engines(&owners));
        driver.release.add_permits(2);
        let original = owners
            .prepare_role(
                fixture.backend.clone(),
                first.claim.clone(),
                first.worker_id.clone(),
                first.role_id.clone(),
                "Synthetic local role preparation",
            )
            .await
            .unwrap();
        let next = fixture.case("drain-waiting", "2048").await;
        let process = id("drain-original-process");
        let mutation = id("drain-original-mutation");
        let workspace_mutation = id(&format!("workspace-{}", next.claim.assignment_id.as_str()));
        let projects_root = fixture.root.path().join("projects");
        let base = ironloom_worktrees::lifecycle::Workspace::repository_revision(
            &projects_root,
            &next.claim.project_id,
        )
        .await
        .unwrap();
        let binding = ironloom_worktrees::factory::AssignmentWorkspace::new(
            ironloom_worktrees::factory::AssignmentWorkspaceData {
                project_id: next.claim.project_id.clone(),
                assignment_id: next.claim.assignment_id.clone(),
                owner_node: fixture.node.clone(),
                branch: BranchName::new(format!(
                    "assignment/{}",
                    next.claim.assignment_id.as_str()
                ))
                .unwrap(),
                base_revision: base.clone(),
                mutation_fence: next.claim.fence,
            },
        )
        .unwrap();
        let mut admitted = original_batch(&fixture, "drain-admit-original-ledgers").await;
        admitted
            .prepare_process(
                &next.claim,
                &process,
                &next.worker_id,
                &id("fixture-boot"),
                &json!({}),
            )
            .await
            .unwrap();
        admitted
            .prepare_mutation(
                &next.claim,
                &mutation,
                &id("fixture-file-write"),
                &json!({}),
            )
            .await
            .unwrap();
        admitted
            .acquire_paths(
                &next.claim,
                &next.worker_id,
                &PathOperation::Mutation(mutation.clone()),
                &[PathAccess::new(PathArea::Workspace, "pending.rs".into(), false).unwrap()],
            )
            .await
            .unwrap();
        admitted
            .prepare_mutation(
                &next.claim,
                &workspace_mutation,
                &id("workspace.create"),
                &json!(binding),
            )
            .await
            .unwrap();
        admitted
            .put(
                "assignment_workspace",
                &id(next.claim.assignment_id.as_str()),
                Some(&next.claim.project_id),
                Some(&id(next.claim.assignment_id.as_str())),
                None,
                &json!(binding),
            )
            .await
            .unwrap();
        admitted.commit(&json!({})).await.unwrap();
        // Actual Git work applied, but its original outcome transaction was lost.
        let workspace = ironloom_worktrees::lifecycle::Workspace::open(
            &projects_root,
            &next.claim.project_id,
            &next.claim.assignment_id,
            &base,
        )
        .await
        .unwrap();
        std::fs::write(
            workspace.root().join("retained-original.txt"),
            "retain original workspace bytes",
        )
        .unwrap();
        let mut changes = fixture
            .store
            .subscribe_current_changes(ChangeScope::Assignment(next.claim.assignment_id.clone()))
            .await
            .unwrap();
        let mut task = fixture
            .backend
            .clone()
            .start_configured_assignment(next.claim.clone());
        tokio::time::timeout(WAIT, async {
            loop {
                changes.next().await.unwrap();
                if fixture
                    .store
                    .get(
                        "assignment_resource_wait",
                        &id(next.claim.assignment_id.as_str()),
                    )
                    .await
                    .unwrap()
                    .is_some()
                {
                    break;
                }
            }
        })
        .await
        .expect("real capacity refusal did not publish its waiting state");
        assert!(
            tokio::time::timeout(BLOCKED, &mut task).await.is_err(),
            "own Waiting/suspension event must not terminate drain"
        );
        if disconnected {
            let deadline: String = sqlx::query_scalar("SELECT floor(extract(epoch from lease_expires_at)*1000)::text FROM ironloom.dispatch WHERE assignment_id=$1").bind(next.claim.assignment_id.as_str()).fetch_one(&database.pool).await.unwrap();
            let terminated: Vec<bool> = sqlx::query_scalar("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname=current_database() AND application_name='ironloom-state-events'").fetch_all(&database.pool).await.unwrap();
            assert_eq!(
                terminated,
                vec![true],
                "disconnect only this fixture's shared listener"
            );
            assert!(matches!(
                tokio::time::timeout(WAIT, task).await.unwrap().unwrap(),
                Err(error) if matches!(error.source_error(),ServiceError::Conflict)
            ));
            let wait = fixture
                .store
                .get(
                    "assignment_resource_wait",
                    &id(next.claim.assignment_id.as_str()),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                wait.body["released"], false,
                "lost feed cannot fabricate a drained release"
            );
            let retained: bool = sqlx::query_scalar("SELECT state='claimed' AND requires_reconciliation FROM ironloom.dispatch WHERE assignment_id=$1").bind(next.claim.assignment_id.as_str()).fetch_one(&database.pool).await.unwrap();
            assert!(retained);
            fixture
                .backend
                .reconcile_assignment_workspace(&next.claim, &next.worker_id)
                .await
                .unwrap();
            assert_eq!(
                fixture
                    .store
                    .mutation(&workspace_mutation)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                MutationState::Applied
            );
            assert_eq!(
                fixture
                    .store
                    .mutation(&mutation)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                MutationState::Pending
            );
            assert_eq!(
                fixture
                    .store
                    .process(&process)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                ProcessState::Prepared
            );
            assert!(
                matches!(
                    fixture
                        .backend
                        .clone()
                        .start_configured_assignment(next.claim.clone())
                        .await
                        .unwrap(),
                    Err(error) if matches!(error.source_error(),ServiceError::Conflict)
                ),
                "the original Lost owner cannot revive after reconnect"
            );
            let after: String = sqlx::query_scalar("SELECT floor(extract(epoch from lease_expires_at)*1000)::text FROM ironloom.dispatch WHERE assignment_id=$1").bind(next.claim.assignment_id.as_str()).fetch_one(&database.pool).await.unwrap();
            assert_eq!(
                deadline, after,
                "readonly original reconciliation cannot renew ownership"
            );
            assert!(
                driver.kernel.alive.load(Ordering::SeqCst),
                "the other actual physical owner is retained through failed drain"
            );
            drop(original);
            assert!(
                owners
                    .evict_idle(&fixture.backend, &[DeviceId::new("gpu").unwrap()])
                    .await
                    .unwrap()
            );
            assert!(
                !driver.kernel.alive.load(Ordering::SeqCst),
                "cleanup still needs actual original stop proof"
            );
            drop(owners);
            drop(driver);
            drop(changes);
            database.cleanup(fixture).await;
            continue;
        }
        let mut rollback = original_batch(&fixture, "drain-rollback-terminal").await;
        assert!(
            rollback
                .observe_mutation(&next.claim, &workspace_mutation, MutationState::Applied)
                .await
                .unwrap()
        );
        let hints = rollback
            .dispatch_changes(&next.claim.assignment_id)
            .await
            .unwrap();
        rollback.append_changes(&hints).await.unwrap();
        drop(rollback);
        assert_eq!(
            fixture
                .store
                .mutation(&workspace_mutation)
                .await
                .unwrap()
                .unwrap()
                .state,
            MutationState::Pending
        );
        assert!(tokio::time::timeout(BLOCKED, &mut task).await.is_err());
        let mut first_done = original_batch(&fixture, "drain-mutation-not-started").await;
        assert!(
            first_done
                .observe_mutation(&next.claim, &mutation, MutationState::NotApplied)
                .await
                .unwrap()
        );
        assert!(
            first_done
                .release_paths(&next.claim, &PathOperation::Mutation(mutation.clone()))
                .await
                .unwrap()
        );
        let hints = first_done
            .dispatch_changes(&next.claim.assignment_id)
            .await
            .unwrap();
        first_done.append_changes(&hints).await.unwrap();
        first_done.commit(&json!({})).await.unwrap();
        assert!(
            tokio::time::timeout(BLOCKED, &mut task).await.is_err(),
            "one original process still prevents release"
        );
        let mut last_done = original_batch(&fixture, "drain-final-not-started").await;
        assert!(
            last_done
                .observe_process(&next.claim, &process, ProcessState::NotStarted)
                .await
                .unwrap()
        );
        let hints = last_done
            .dispatch_changes(&next.claim.assignment_id)
            .await
            .unwrap();
        last_done.append_changes(&hints).await.unwrap();
        last_done.commit(&json!({})).await.unwrap();
        assert!(
            tokio::time::timeout(BLOCKED, &mut task).await.is_err(),
            "the original pending workspace is now the last blocker"
        );
        fixture
            .backend
            .reconcile_assignment_workspace(&next.claim, &next.worker_id)
            .await
            .unwrap();
        let progress = tokio::time::timeout(WAIT, task)
            .await
            .expect("final committed completion must wake actual drain without another event")
            .unwrap()
            .unwrap();
        assert!(matches!(progress, AssignmentProgress::WaitingForResources));
        let wait = fixture
            .store
            .get(
                "assignment_resource_wait",
                &id(next.claim.assignment_id.as_str()),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(wait.body["released"], true);
        assert!(fixture.store.observe_claim(&next.claim).await.is_err());
        assert_eq!(
            std::fs::read_to_string(workspace.root().join("retained-original.txt")).unwrap(),
            "retain original workspace bytes"
        );
        let before_replay: String =
            sqlx::query_scalar("SELECT sequence::text FROM ironloom.change_heads WHERE scope=$1")
                .bind(
                    serde_json::to_string(&ChangeScope::Assignment(
                        next.claim.assignment_id.clone(),
                    ))
                    .unwrap(),
                )
                .fetch_one(&database.pool)
                .await
                .unwrap();
        // Historical physical reconciliation does not adopt/revive the now-released claim.
        assert!(matches!(
            fixture
                .backend
                .reconcile_assignment_workspace(&next.claim, &next.worker_id)
                .await,
            Err(ServiceError::Conflict)
        ));
        let after_replay: String =
            sqlx::query_scalar("SELECT sequence::text FROM ironloom.change_heads WHERE scope=$1")
                .bind(
                    serde_json::to_string(&ChangeScope::Assignment(
                        next.claim.assignment_id.clone(),
                    ))
                    .unwrap(),
                )
                .fetch_one(&database.pool)
                .await
                .unwrap();
        assert_eq!(
            before_replay, after_replay,
            "identical historical observation must remain silent"
        );
        assert!(driver.kernel.requests.lock().unwrap().is_empty());
        assert!(
            driver.kernel.alive.load(Ordering::SeqCst),
            "refusal must preserve the unrelated physical owner"
        );
        drop(original);
        owners
            .evict_idle(&fixture.backend, &[DeviceId::new("gpu").unwrap()])
            .await
            .unwrap();
        drop(owners);
        drop(driver);
        drop(changes);
        database.cleanup(fixture).await;
    }
    }.with_subscriber(telemetry.dispatch()).await;
    logger.force_flush().unwrap();
    let logs = logs.get_emitted_logs().unwrap();
    let records: Vec<_> = logs
        .iter()
        .filter(|log| {
            log.record.attributes_iter().any(|(key, value)| {
                key.as_str() == "operation"
                    && value == &opentelemetry::logs::AnyValue::from("resource.wait")
            })
        })
        .collect();
    assert!(
        !records.is_empty(),
        "actual registered resource wait must emit its settled outcome"
    );
    for record in records {
        for field in [
            "ironloom.assignment.id",
            "ironloom.run.id",
            "ironloom.worker.id",
            "ironloom.worker.role",
            "ironloom.worker.name",
        ] {
            assert!(
                record
                    .record
                    .attributes_iter()
                    .any(|(key, _)| key.as_str() == field),
                "operation omits {field}"
            );
        }
    }
    telemetry.shutdown();
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn configured_concurrency_wait_preserves_idle_owner_and_resumes_same_unadmitted_assignment() {
    use ironloom_runtime::{backend::AssignmentProgress, local_engines::LocalEngineOwners};
    const WAIT: Duration = Duration::from_secs(5);
    for original_session in ["active", "automatic", "ready-reuse", "revoked", "expired"] {
        let (mut fixture, database) = fresh_fixture_with_slots(60_000, 1).await;
        let controller = database.auth.register(
        decode(json!({"username":"resource-controller","password":"fixture-controller-password"})),
        Some(fixture.session.clone()), None,
    ).await.unwrap().session;
        assert_ne!(controller.operator_id, fixture.session.operator_id);
        let first = fixture.case("slots-original", "4096").await;
        let driver = scripted_driver(&first);
        let reader = Arc::new(ScriptedRefreshRead::default());
        reader.release.add_permits(4);
        let observer = Arc::new(ironloom_models::devices::native::NativeDevices::new(
            first.load.selection.devices[0].host_id.clone(),
            ironloom_models::devices::native::Probe::Nvidia,
            reader.clone(),
        ));
        let owners = Arc::new(
            LocalEngineOwners::new(vec![Arc::new(ScriptInstallation {
                driver: driver.clone(),
                complete: true,
            })])
            .unwrap()
            .with_observer(observer),
        );
        fixture.backend = Arc::new((*fixture.backend).clone().with_local_engines(&owners));
        driver.release.add_permits(2);
        let original = owners
            .prepare_role(
                fixture.backend.clone(),
                first.claim.clone(),
                first.worker_id.clone(),
                first.role_id.clone(),
                "Synthetic local role preparation",
            )
            .await
            .unwrap();
        let next = fixture.case("slots-new", "2048").await;
        let result = tokio::time::timeout(
            WAIT,
            fixture
                .backend
                .clone()
                .start_configured_assignment(next.claim.clone()),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(matches!(result, AssignmentProgress::WaitingForResources));
        assert!(
            driver.kernel.alive.load(Ordering::SeqCst),
            "concurrency shortage cannot evict idle weights"
        );
        assert!(driver.kernel.requests.lock().unwrap().is_empty());
        assert_eq!(driver.entered.available_permits(), 1);
        let state = fixture.state().await;
        assert_eq!(
            state.1["ledger"]["reservations"].as_array().unwrap().len(),
            1
        );
        let run = fixture
            .store
            .get("assignment", &id(next.claim.assignment_id.as_str()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(run.body["state"], "waiting_for_resources");
        let conversation: ConversationId =
            serde_json::from_value(run.body["conversation_id"].clone()).unwrap();
        let waiting = fixture
            .backend
            .snapshot(fixture.session.clone(), conversation.clone())
            .await
            .unwrap();
        assert_eq!(
            waiting.execution_state,
            Some(ironloom_queue::factory::ExecutionState::WaitingForResources)
        );
        assert!(
            waiting.plan.is_none(),
            "a read-only planning model has no fabricated approval"
        );
        let saved = fixture
            .store
            .get(
                "assignment_resource_wait",
                &id(next.claim.assignment_id.as_str()),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.body["reason"], "concurrency");
        assert_eq!(saved.body["released"], true);
        let unchanged = fixture.state().await;
        fixture.grants.deny_worker.store(true, Ordering::SeqCst);
        assert!(fixture.backend.command(fixture.session.clone(), decode(json!({"command_id":"denied-resource-resume","project_id":next.claim.project_id,"expected_revision":waiting.revision,"action":{"type":"control","data":{"assignment_id":next.claim.assignment_id,"action":"resume"}}}))).await.is_err());
        fixture.grants.deny_worker.store(false, Ordering::SeqCst);
        assert_eq!(fixture.state().await, unchanged);
        let denied = fixture
            .backend
            .snapshot(fixture.session.clone(), conversation.clone())
            .await
            .unwrap();
        assert_eq!(
            denied.revision, waiting.revision,
            "denied resume cannot requeue or mutate the original wait"
        );
        fixture.grants.deny_human.store(true, Ordering::SeqCst);
        assert!(fixture.backend.command(controller.clone(), decode(json!({"command_id":"denied-controller-resource-resume","project_id":next.claim.project_id,"expected_revision":waiting.revision,"action":{"type":"control","data":{"assignment_id":next.claim.assignment_id,"action":"resume"}}}))).await.is_err());
        fixture.grants.deny_human.store(false, Ordering::SeqCst);
        assert_eq!(
            fixture.state().await,
            unchanged,
            "controller authority is independently required"
        );
        if matches!(original_session, "revoked" | "expired") {
            if original_session == "revoked" {
                database.auth.logout(fixture.session.clone()).await.unwrap();
            } else {
                sqlx::query("UPDATE ironloom.sessions SET expires_at=clock_timestamp()-interval '1 second' WHERE session_id=$1")
                .bind(fixture.session.session_id.as_str()).execute(&database.pool).await.unwrap();
            }
            let unchanged = fixture.state().await;
            assert!(fixture.backend.command(controller.clone(), decode(json!({"command_id":"inactive-origin-resume","project_id":next.claim.project_id,"expected_revision":waiting.revision,"action":{"type":"control","data":{"assignment_id":next.claim.assignment_id,"action":"resume"}}}))).await.is_err(), "a live controller cannot replace an inactive original session");
            assert_eq!(fixture.state().await, unchanged);
            let automatic = fixture.backend.wake_resource_waits(None).await.unwrap();
            assert!(automatic.requeued.is_empty());
            assert_eq!(
                automatic.blocked,
                vec![next.claim.assignment_id.clone()],
                "service wake also retains the original inactive session boundary"
            );
            assert_eq!(fixture.state().await, unchanged);
            let retained = fixture
                .store
                .get("assignment", &id(next.claim.assignment_id.as_str()))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                retained.body, run.body,
                "inactive original session cannot mutate or requeue the wait"
            );
            drop(original);
            drop(owners);
            drop(driver);
            database.cleanup(fixture).await;
            continue;
        }
        if matches!(original_session, "automatic" | "ready-reuse") {
            let progress = fixture.backend.wake_resource_waits(None).await.unwrap();
            assert!(progress.requeued.is_empty() && progress.blocked.is_empty());
            let checked = fixture
                .store
                .get(
                    "assignment_resource_wait",
                    &id(next.claim.assignment_id.as_str()),
                )
                .await
                .unwrap()
                .unwrap();
            assert!(checked.body["checked_revision"].is_string());
            let unchanged = fixture.state().await;
            let again = fixture.backend.wake_resource_waits(None).await.unwrap();
            assert!(again.requeued.is_empty() && again.blocked.is_empty());
            let retained = fixture
                .store
                .get(
                    "assignment_resource_wait",
                    &id(next.claim.assignment_id.as_str()),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(retained.revision, checked.revision);
            assert_eq!(retained.body, checked.body);
            assert_eq!(
                fixture.state().await,
                unchanged,
                "unchanged capacity cannot churn dispatch or resources"
            );
        }
        assert!(
            owners
                .evict_idle(&fixture.backend, &[DeviceId::new("gpu").unwrap()])
                .await
                .unwrap()
        );
        if original_session == "ready-reuse" {
            let replacement = fixture.case("slots-ready", "2048").await;
            let prepared = owners
                .prepare_role(
                    fixture.backend.clone(),
                    replacement.claim,
                    replacement.worker_id,
                    replacement.role_id,
                    "Synthetic local role preparation",
                )
                .await
                .unwrap();
            drop(prepared);
        }
        if matches!(original_session, "automatic" | "ready-reuse") {
            let interaction: String = sqlx::query_scalar("SELECT last_human_interaction_at::text FROM ironloom.conversations WHERE conversation_id=$1").bind(conversation.as_str()).fetch_one(&database.pool).await.unwrap();
            fixture.grants.deny_worker.store(true, Ordering::SeqCst);
            let denied = fixture.backend.wake_resource_waits(None).await.unwrap();
            assert_eq!(denied.blocked, vec![next.claim.assignment_id.clone()]);
            assert!(denied.requeued.is_empty());
            fixture.grants.deny_worker.store(false, Ordering::SeqCst);
            let progress = fixture.backend.wake_resource_waits(None).await.unwrap();
            assert_eq!(progress.requeued, vec![next.claim.assignment_id.clone()]);
            assert!(progress.blocked.is_empty());
            let after: String = sqlx::query_scalar("SELECT last_human_interaction_at::text FROM ironloom.conversations WHERE conversation_id=$1").bind(conversation.as_str()).fetch_one(&database.pool).await.unwrap();
            assert_eq!(
                interaction, after,
                "a service wake must not fabricate human activity"
            );
        } else {
            fixture.backend.command(controller.clone(), decode(json!({"command_id":"resume-resource-wait","project_id":next.claim.project_id,"expected_revision":waiting.revision,"action":{"type":"control","data":{"assignment_id":next.claim.assignment_id,"action":"resume"}}}))).await.unwrap();
        }
        let resumed = fixture
            .store
            .claim_next(
                &fixture.node,
                &id("shared-service-instance"),
                Duration::from_secs(120),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resumed.assignment_id, next.claim.assignment_id);
        assert!(resumed.fence > next.claim.fence);
        let resumed_run = fixture
            .store
            .get("assignment", &id(next.claim.assignment_id.as_str()))
            .await
            .unwrap()
            .unwrap();
        if matches!(original_session, "automatic" | "ready-reuse") {
            assert_eq!(resumed_run.body["control_operator"], Value::Null);
            assert!(
                resumed_run.body["control_command"]
                    .as_str()
                    .unwrap()
                    .starts_with("resource-wake-")
            );
        }
        assert_eq!(resumed_run.body["operator_id"], run.body["operator_id"]);
        assert_eq!(
            resumed_run.body["origin_session"], run.body["origin_session"],
            "controller must not replace execution identity"
        );
        assert_eq!(
            resumed_run.body["run_id"], run.body["run_id"],
            "new claim keeps the same logical run"
        );
        finish_configured_local(
            fixture.backend.clone().start_configured_assignment(resumed),
            &driver,
        )
        .await;
        assert_eq!(driver.entered.available_permits(), 2);
        assert_eq!(
            driver.kernel.requests.lock().unwrap().len(),
            1,
            "waiting never dispatched or replayed an inference"
        );
        assert!(
            owners
                .evict_idle(&fixture.backend, &[DeviceId::new("gpu").unwrap()])
                .await
                .unwrap()
        );
        drop(original);
        drop(owners);
        drop(driver);
        database.cleanup(fixture).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn resource_wake_refreshes_expired_external_pressure_without_an_unrelated_catalog_write() {
    use ironloom_runtime::{backend::AssignmentProgress, local_engines::LocalEngineOwners};
    const WAIT: Duration = Duration::from_secs(5);
    const OBSERVATION_AGE_MS: u64 = 500;
    let (mut fixture, database) = fresh_fixture_with_policy(60_000, 2, OBSERVATION_AGE_MS).await;
    let binding = fixture.case("external-pressure", "4096").await;
    let driver = scripted_driver(&binding);
    let reader = Arc::new(ScriptedRefreshRead::default());
    reader.used_mib.store(1, Ordering::SeqCst);
    reader.release.add_permits(3);
    let observer = Arc::new(ironloom_models::devices::native::NativeDevices::new(
        binding.load.selection.devices[0].host_id.clone(),
        ironloom_models::devices::native::Probe::Nvidia,
        reader.clone(),
    ));
    let owners = Arc::new(
        LocalEngineOwners::new(vec![Arc::new(ScriptInstallation {
            driver: driver.clone(),
            complete: true,
        })])
        .unwrap()
        .with_observer(observer),
    );
    fixture.backend = Arc::new((*fixture.backend).clone().with_local_engines(&owners));
    driver.release.add_permits(1);
    let waiting = fixture
        .backend
        .clone()
        .start_configured_assignment(binding.claim.clone());
    assert!(matches!(
        tokio::time::timeout(WAIT, waiting)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        AssignmentProgress::WaitingForResources
    ));
    let first = fixture.backend.wake_resource_waits(None).await.unwrap();
    assert!(first.requeued.is_empty() && first.blocked.is_empty());
    assert_eq!(reader.calls.load(Ordering::SeqCst), 1);
    let unchanged = fixture.state().await;
    let wait = fixture
        .store
        .get(
            "assignment_resource_wait",
            &id(binding.claim.assignment_id.as_str()),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wait.body["checked_revision"], unchanged.0.to_string());
    reader.used_mib.store(0, Ordering::SeqCst);
    let observed: u64 = unchanged.1["ledger"]["pools"][0]["observed_at_ms"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let deadline = observed + OBSERVATION_AGE_MS;
    tokio::time::timeout(WAIT, async {
        loop {
            let now: i64 = sqlx::query_scalar(
                "SELECT floor(extract(epoch from clock_timestamp())*1000)::bigint",
            )
            .fetch_one(&database.pool)
            .await
            .unwrap();
            if now as u64 > deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        fixture.state().await,
        unchanged,
        "only DB time and the external fixture change; no unrelated catalog write"
    );
    let before: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp())*1000)::bigint")
            .fetch_one(&database.pool)
            .await
            .unwrap();
    let progress = fixture.backend.wake_resource_waits(None).await.unwrap();
    if progress.requeued.is_empty() {
        let calls = reader.calls.load(Ordering::SeqCst);
        drop(owners);
        drop(driver);
        database.cleanup(fixture).await;
        assert!(
            !progress.requeued.is_empty(),
            "expired unchanged external pressure did not refresh/wake; observer calls={calls}"
        );
        return;
    }
    assert_eq!(progress.requeued, vec![binding.claim.assignment_id.clone()]);
    assert!(progress.blocked.is_empty());
    assert_eq!(reader.calls.load(Ordering::SeqCst), 2);
    let after: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp())*1000)::bigint")
            .fetch_one(&database.pool)
            .await
            .unwrap();
    let refreshed = fixture.state().await;
    let receipt: u64 = refreshed.1["ledger"]["pools"][0]["observed_at_ms"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((before as u64..=after as u64).contains(&receipt));
    assert_eq!(refreshed.1["ledger"]["pools"][0]["used_bytes"], "0");
    assert_eq!(driver.entered.available_permits(), 0);
    assert!(
        driver.kernel.requests.lock().unwrap().is_empty(),
        "wake never loads or infers"
    );
    let claim = fixture
        .store
        .claim_next(
            &fixture.node,
            &id("shared-service-instance"),
            Duration::from_secs(120),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.assignment_id, binding.claim.assignment_id);
    assert!(claim.fence > binding.claim.fence);
    finish_configured_local(
        fixture.backend.clone().start_configured_assignment(claim),
        &driver,
    )
    .await;
    assert_eq!(
        json!(driver.kernel.requests.lock().unwrap()[0].worker_id),
        wait.body["worker"]
    );
    assert_eq!(driver.kernel.requests.lock().unwrap().len(), 1);
    assert!(
        owners
            .evict_idle(&fixture.backend, &[DeviceId::new("gpu").unwrap()])
            .await
            .unwrap()
    );
    drop(owners);
    drop(driver);
    database.cleanup(fixture).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn resource_wake_observes_original_completion_even_when_it_precedes_wait_publication() {
    use ironloom_runtime::{backend::AssignmentProgress, local_engines::LocalEngineOwners};
    const WAIT: Duration = Duration::from_secs(5);
    const PUBLICATION_LOCK: i64 = 7_294_615;
    for raced_publication in [false, true] {
        let (mut fixture, database) = fresh_fixture(60_000).await;
        let first = fixture.case("wake-active", "4096").await;
        let driver = scripted_driver(&first);
        let reader = Arc::new(ScriptedRefreshRead::default());
        reader.release.add_permits(6);
        let observer = Arc::new(ironloom_models::devices::native::NativeDevices::new(
            first.load.selection.devices[0].host_id.clone(),
            ironloom_models::devices::native::Probe::Nvidia,
            reader.clone(),
        ));
        let owners = Arc::new(
            LocalEngineOwners::new(vec![Arc::new(LargeInstallation(driver.clone()))])
                .unwrap()
                .with_observer(observer),
        );
        fixture.backend = Arc::new((*fixture.backend).clone().with_local_engines(&owners));
        driver.release.add_permits(2);
        let original = owners
            .prepare_role(
                fixture.backend.clone(),
                first.claim.clone(),
                first.worker_id.clone(),
                first.role_id.clone(),
                "Synthetic local role preparation",
            )
            .await
            .unwrap();
        let response = fixture.backend.clone().start_role_response(
            first.claim.clone(),
            first.worker_id.clone(),
            first.role_id.clone(),
            "Synthetic local role preparation".into(),
            BTreeMap::from([(
                id("scripted"),
                original.clone() as Arc<dyn ironloom_models::providers::Provider>,
            )]),
        );
        tokio::time::timeout(WAIT, async {
            while driver.kernel.requests.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let first_request = driver.kernel.requests.lock().unwrap()[0].clone();
        let next = fixture.case("wake-waiting", "2048").await;
        let mut barrier = if raced_publication {
            // This disposable trigger blocks the actual wait INSERT after its real capacity refusal.
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE FUNCTION public.resource_wait_barrier() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.kind='assignment_resource_wait' AND NEW.body->>'released'='false' THEN PERFORM pg_advisory_xact_lock({PUBLICATION_LOCK}); END IF; RETURN NEW; END $$; CREATE TRIGGER resource_wait_barrier BEFORE INSERT ON ironloom.records FOR EACH ROW EXECUTE FUNCTION public.resource_wait_barrier();"))).execute(&database.pool).await.unwrap();
            let mut lock = database.pool.begin().await.unwrap();
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(PUBLICATION_LOCK)
                .execute(&mut *lock)
                .await
                .unwrap();
            Some(lock)
        } else {
            None
        };
        let mut waiting_task = fixture
            .backend
            .clone()
            .start_configured_assignment(next.claim.clone());
        if raced_publication {
            tokio::time::timeout(WAIT, async {loop {
                let blocked:bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND objid::bigint=$1 AND NOT granted)").bind(PUBLICATION_LOCK).fetch_one(&database.pool).await.unwrap();
                if blocked {break;} tokio::time::sleep(Duration::from_millis(10)).await;
            }}).await.unwrap();
            assert!(
                fixture
                    .store
                    .get(
                        "assignment_resource_wait",
                        &id(next.claim.assignment_id.as_str())
                    )
                    .await
                    .unwrap()
                    .is_none()
            );
        } else {
            assert!(matches!(
                tokio::time::timeout(WAIT, &mut waiting_task)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                AssignmentProgress::WaitingForResources
            ));
            let progress = fixture.backend.wake_resource_waits(None).await.unwrap();
            assert!(
                progress.requeued.is_empty() && progress.blocked.is_empty(),
                "an active original request remains protected"
            );
            let record = fixture
                .store
                .get(
                    "assignment_resource_wait",
                    &id(next.claim.assignment_id.as_str()),
                )
                .await
                .unwrap()
                .unwrap();
            let state = fixture.state().await;
            let again = fixture.backend.wake_resource_waits(None).await.unwrap();
            assert!(again.requeued.is_empty() && again.blocked.is_empty());
            let unchanged = fixture
                .store
                .get(
                    "assignment_resource_wait",
                    &id(next.claim.assignment_id.as_str()),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(unchanged.body, record.body);
            assert_eq!(unchanged.revision, record.revision);
            assert_eq!(fixture.state().await, state);
        }
        let sender = driver.kernel.outputs.lock().unwrap()[0]
            .as_ref()
            .unwrap()
            .clone();
        sender.send(decode(json!({"worker_id":first_request.worker_id,"turn_id":first_request.turn_id,"item_id":first_request.item_id,"assignment_id":first_request.assignment_id,"inference_id":first_request.inference_id,"tool_call_id":null,"kind":"text_delta","text":"Original scripted response","usage":null,"state":null}))).await.unwrap();
        drop(sender); // The response ends only when its last sender is gone.
        driver
            .kernel
            .finish(Some(ironloom_workers::factory::StreamKind::Completed))
            .await;
        tokio::time::timeout(WAIT, async {
            loop {
                if fixture.state().await.1["ledger"]["residents"][0]["active"] == json!([]) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        if let Some(lock) = barrier.take() {
            lock.commit().await.unwrap();
        }
        if raced_publication {
            assert!(matches!(
                tokio::time::timeout(WAIT, &mut waiting_task)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                AssignmentProgress::WaitingForResources
            ));
        }
        tokio::time::timeout(WAIT, response)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let wait = fixture
            .store
            .get(
                "assignment_resource_wait",
                &id(next.claim.assignment_id.as_str()),
            )
            .await
            .unwrap()
            .unwrap();
        let refused: u64 = wait.body["capacity"]["refused_revision"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            fixture.state().await.0 > refused,
            "actual original completion advances the central catalog beyond the actual refusal"
        );
        assert_eq!(
            driver.kernel.requests.lock().unwrap().len(),
            1,
            "waiting creates no second inference"
        );
        let run = fixture
            .store
            .get("assignment", &id(next.claim.assignment_id.as_str()))
            .await
            .unwrap()
            .unwrap();
        let conversation: ConversationId =
            serde_json::from_value(run.body["conversation_id"].clone()).unwrap();
        let before = fixture
            .backend
            .snapshot(fixture.session.clone(), conversation.clone())
            .await
            .unwrap();
        let progress = fixture.backend.wake_resource_waits(None).await.unwrap();
        assert_eq!(progress.requeued, vec![next.claim.assignment_id.clone()]);
        assert!(progress.blocked.is_empty());
        let after = fixture
            .backend
            .snapshot(fixture.session.clone(), conversation)
            .await
            .unwrap();
        assert_eq!(
            after.session.last_human_interaction_ms,
            before.session.last_human_interaction_ms
        );
        assert_eq!(
            driver.entered.available_permits(),
            1,
            "wake itself does not load, evict or infer"
        );
        let claim = fixture
            .store
            .claim_next(
                &fixture.node,
                &id("shared-service-instance"),
                Duration::from_secs(120),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.assignment_id, next.claim.assignment_id);
        assert!(claim.fence > next.claim.fence);
        let task = fixture.backend.clone().start_configured_assignment(claim);
        tokio::time::timeout(WAIT, async {
            while driver.kernel.requests.lock().unwrap().len() != 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            json!(driver.kernel.requests.lock().unwrap()[1].worker_id),
            wait.body["worker"]
        );
        finish_configured_local(task, &driver).await;
        assert_eq!(
            driver.kernel.requests.lock().unwrap().len(),
            2,
            "only the original and one newly admitted request executed"
        );
        assert!(
            owners
                .evict_idle(&fixture.backend, &[DeviceId::new("gpu").unwrap()])
                .await
                .unwrap()
        );
        drop(original);
        drop(owners);
        drop(driver);
        database.cleanup(fixture).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn configured_memory_wait_never_adopts_a_missing_original_owner_handle() {
    use ironloom_runtime::{backend::AssignmentProgress, local_engines::LocalEngineOwners};
    let (mut fixture, database) = fresh_fixture(60_000).await;
    let first = fixture.case("unreachable-original", "4096").await;
    let driver = scripted_driver(&first);
    let reader = Arc::new(ScriptedRefreshRead::default());
    reader.release.add_permits(4);
    let observer = Arc::new(ironloom_models::devices::native::NativeDevices::new(
        first.load.selection.devices[0].host_id.clone(),
        ironloom_models::devices::native::Probe::Nvidia,
        reader.clone(),
    ));
    let owners = Arc::new(
        LocalEngineOwners::new(vec![Arc::new(LargeInstallation(driver.clone()))])
            .unwrap()
            .with_observer(observer.clone()),
    );
    fixture.backend = Arc::new((*fixture.backend).clone().with_local_engines(&owners));
    driver.release.add_permits(2);
    let original = owners
        .prepare_role(
            fixture.backend.clone(),
            first.claim.clone(),
            first.worker_id.clone(),
            first.role_id.clone(),
            "Synthetic local role preparation",
        )
        .await
        .unwrap();
    let next = fixture.case("unreachable-new", "2048").await;
    let reconstructed = Arc::new(
        LocalEngineOwners::new(vec![Arc::new(LargeInstallation(driver.clone()))])
            .unwrap()
            .with_observer(observer),
    );
    fixture.backend = Arc::new(
        (*fixture.backend)
            .clone()
            .with_local_engines(&reconstructed),
    );
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        fixture
            .backend
            .clone()
            .start_configured_assignment(next.claim.clone()),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert!(matches!(result, AssignmentProgress::WaitingForResources));
    assert!(driver.kernel.alive.load(Ordering::SeqCst));
    assert_eq!(
        driver.entered.available_permits(),
        1,
        "a missing physical handle cannot authorize a replacement load"
    );
    assert!(driver.kernel.requests.lock().unwrap().is_empty());
    let state = fixture.state().await;
    assert_eq!(state.1["ledger"]["residents"][0]["state"], "ready");
    assert_eq!(
        state.1["ledger"]["reservations"].as_array().unwrap().len(),
        1
    );
    let row = fixture
        .store
        .get(
            "assignment_resource_wait",
            &id(next.claim.assignment_id.as_str()),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.body["reason"], "memory");
    assert_eq!(row.body["released"], true);
    fixture.backend = Arc::new((*fixture.backend).clone().with_local_engines(&owners));
    let run = fixture
        .store
        .get("assignment", &id(next.claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    let conversation = serde_json::from_value(run.body["conversation_id"].clone()).unwrap();
    let snapshot = fixture
        .backend
        .snapshot(fixture.session.clone(), conversation)
        .await
        .unwrap();
    fixture.backend.command(fixture.session.clone(), decode(json!({"command_id":"resume-original-owner-route","project_id":next.claim.project_id,"expected_revision":snapshot.revision,"action":{"type":"control","data":{"assignment_id":next.claim.assignment_id,"action":"resume"}}}))).await.unwrap();
    let resumed = fixture
        .store
        .claim_next(
            &fixture.node,
            &id("shared-service-instance"),
            Duration::from_secs(120),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resumed.assignment_id, next.claim.assignment_id);
    finish_configured_local(
        fixture.backend.clone().start_configured_assignment(resumed),
        &driver,
    )
    .await;
    assert_eq!(driver.entered.available_permits(), 2);
    assert_eq!(reader.calls.load(Ordering::SeqCst), 4);
    assert!(
        owners
            .evict_idle(&fixture.backend, &[DeviceId::new("gpu").unwrap()])
            .await
            .unwrap()
    );
    drop(original);
    drop(reconstructed);
    drop(owners);
    drop(driver);
    database.cleanup(fixture).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn service_capture_spanning_original_stop_cannot_restore_pressure_or_admit() {
    use ironloom_models::devices::native::{NativeDevices, Probe};
    use ironloom_runtime::local_engines::LocalEngineOwners;
    const WAIT: Duration = Duration::from_secs(5);
    const BRIEF: &str = "Synthetic local role preparation";
    let (fixture, database) = fresh_fixture(60_000).await;
    let original = fixture.case("service-first", "4096").await;
    let driver = scripted_driver(&original);
    let reader = Arc::new(ScriptedRefreshRead::default());
    let observer = Arc::new(NativeDevices::new(
        original.load.selection.devices[0].host_id.clone(),
        Probe::Nvidia,
        reader.clone(),
    ));
    let owners = Arc::new(
        LocalEngineOwners::new(vec![Arc::new(ScriptInstallation {
            driver: driver.clone(),
            complete: true,
        })])
        .unwrap()
        .with_observer(observer),
    );
    reader.release.add_permits(1);
    driver.release.add_permits(1);
    let first = owners
        .prepare_role(
            fixture.backend.clone(),
            original.claim.clone(),
            original.worker_id.clone(),
            original.role_id.clone(),
            BRIEF,
        )
        .await
        .unwrap();
    reader.entered.acquire().await.unwrap().forget();
    let next = fixture.case("service-next", "2048").await;
    fixture.grants.deny_manage.store(true, Ordering::SeqCst);
    let capture = {
        let owners = owners.clone();
        let backend = fixture.backend.clone();
        let next = next.clone();
        tokio::spawn(async move {
            owners
                .prepare_role(backend, next.claim, next.worker_id, next.role_id, BRIEF)
                .await
        })
    };
    tokio::time::timeout(WAIT, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert!(
        owners
            .evict_idle(&fixture.backend, &[DeviceId::new("gpu").unwrap()])
            .await
            .unwrap()
    );
    let stopped = fixture.state().await;
    assert!(
        stopped.1["ledger"]["reservations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(stopped.1["ledger"]["pools"][0]["used_bytes"].is_null());
    reader.release.add_permits(1);
    assert!(
        tokio::time::timeout(WAIT, capture)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(
        fixture.state().await,
        stopped,
        "invalidation during capture must reject without restoring observations or reserving bytes"
    );
    assert_eq!(driver.entered.available_permits(), 1);
    reader.release.add_permits(1);
    driver.release.add_permits(1);
    let second = owners
        .prepare_role(
            fixture.backend.clone(),
            next.claim.clone(),
            next.worker_id.clone(),
            next.role_id.clone(),
            BRIEF,
        )
        .await
        .unwrap();
    assert_eq!(reader.calls.load(Ordering::SeqCst), 3);
    assert_eq!(driver.entered.available_permits(), 2);
    assert_eq!(
        fixture.state().await.1["ledger"]["pools"][0]["used_bytes"],
        json!("0")
    );
    assert!(
        owners
            .evict_idle(&fixture.backend, &[DeviceId::new("gpu").unwrap()])
            .await
            .unwrap()
    );
    drop(second);
    drop(first);
    drop(owners);
    drop(driver);
    database.cleanup(fixture).await;
}

fn owned_fixture_engine(
    fixture: &Fixture,
    binding: &EngineRequestBinding,
    admission: &ironloom_runtime::backend::EngineLoadAdmission,
) -> (
    Arc<ironloom_runtime::engine_lifetimes::OwnedEngine>,
    Arc<ScriptDriver>,
) {
    let driver = scripted_driver(binding);
    let callbacks = Arc::new(ironloom_runtime::backend::EngineCallbacks::new(
        fixture.backend.clone(),
        binding.clone(),
        admission.clone(),
    ));
    let engine = Arc::new(ironloom_models::engines::runtime::LocalEngine::new(
        driver.clone(),
        callbacks,
    ));
    (
        ironloom_runtime::engine_lifetimes::OwnedEngine::new(
            fixture.backend.clone(),
            binding.clone(),
            admission.clone(),
            engine,
        ),
        driver,
    )
}
impl FixtureDatabase {
    async fn cleanup(self, fixture: Fixture) {
        fixture.store.close().await;
        drop(fixture);
        drop(self.auth);
        self.pool.close().await;
        self.database.unwrap().remove().await;
    }
}
fn resident_row(state: &Value, resident: &ResidentModelId) -> Value {
    state["ledger"]["residents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["resident_id"] == json!(resident))
        .unwrap()
        .clone()
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn owned_load_renews_after_caller_loss_and_preserves_ready_before_delivery_denial() {
    use ironloom_models::engines::runtime::EngineAuthority;
    const OWNER_LEASE_MS: u64 = 900;
    let (fixture, database) = fresh_fixture(OWNER_LEASE_MS).await;
    let binding = fixture.case("held-owned-load", "4096").await;
    let admission = fixture
        .backend
        .reserve_engine(&binding, &requirements())
        .await
        .unwrap();
    let (owner, driver) = owned_fixture_engine(&fixture, &binding, &admission);
    let before_denial = fixture.state().await;
    fixture.grants.deny_worker.store(true, Ordering::SeqCst);
    assert!(owner.provider(binding.clone()).await.is_err());
    assert_eq!(driver.entered.available_permits(), 0);
    assert_eq!(
        fixture.state().await,
        before_denial,
        "a revoked facade cannot start or poison a pending original load"
    );
    fixture.grants.deny_worker.store(false, Ordering::SeqCst);
    let caller = owner.clone();
    let task = tokio::spawn(async move { caller.load().await });
    tokio::time::timeout(Duration::from_secs(3), driver.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    task.abort();
    let _ = task.await;
    // More than one complete original lease passes while the physical load remains held.
    tokio::time::sleep(Duration::from_millis(OWNER_LEASE_MS * 2)).await;
    let renewed = fixture.state().await;
    let resident = resident_row(&renewed.1, &admission.resident_id);
    assert_eq!(resident["state"], "loading");
    let original = serde_json::to_value(&admission.owner).unwrap();
    assert_eq!(resident["owner"]["node_id"], original["node_id"]);
    assert_eq!(resident["owner"]["instance"], original["instance"]);
    assert_eq!(resident["owner"]["fence"], original["fence"]);
    assert!(
        resident["owner"]["expires_at_ms"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            > admission.owner.expires_at_ms.get()
    );
    let callbacks = ironloom_runtime::backend::EngineCallbacks::new(
        fixture.backend.clone(),
        binding.clone(),
        admission.clone(),
    );
    assert_eq!(
        callbacks
            .load(&binding.load, &admission.reservations)
            .await
            .unwrap(),
        admission.resident_id
    );
    assert!(
        fixture
            .backend
            .engine_load(&binding, &binding.load, &admission.reservations)
            .await
            .is_err(),
        "strict snapshot API must still reject the now stale deadline"
    );
    let mut forged = admission.clone();
    forged.owner.fence = Counter::new(forged.owner.fence.get() + 1);
    assert!(
        fixture
            .backend
            .engine_load_owned(&binding, &forged)
            .await
            .is_err()
    );
    fixture.grants.deny_human.store(true, Ordering::SeqCst);
    driver.release.add_permits(1);
    assert!(
        owner.load().await.is_err(),
        "current revoked delivery remains denied"
    );
    let ready = resident_row(&fixture.state().await.1, &admission.resident_id);
    assert_eq!(
        ready["state"], "ready",
        "observed physical readiness survives revoked caller delivery"
    );
    fixture.grants.deny_human.store(false, Ordering::SeqCst);
    assert_eq!(
        owner.load().await.unwrap().resident_id,
        admission.resident_id
    );
    owner.unload(binding).await.unwrap();
    assert_eq!(
        resident_row(&fixture.state().await.1, &admission.resident_id)["state"],
        "stopped"
    );
    drop(owner);
    drop(driver);
    database.cleanup(fixture).await;
}

impl ScriptKernel {
    async fn finish(&self, terminal: Option<ironloom_workers::factory::StreamKind>) {
        let index = self
            .outputs
            .lock()
            .unwrap()
            .iter()
            .rposition(Option::is_some)
            .unwrap();
        let sender = self.outputs.lock().unwrap()[index].take().unwrap();
        if let Some(kind) = terminal {
            let request = self.requests.lock().unwrap()[index].clone();
            let state = (kind == ironloom_workers::factory::StreamKind::TerminationConfirmed)
                .then_some(ironloom_queue::factory::ExecutionState::Terminated);
            *self.active.lock().unwrap() = None;
            if kind == ironloom_workers::factory::StreamKind::TerminationConfirmed {
                self.alive.store(false, Ordering::SeqCst);
            }
            // Only the original kernel's explicit terminal event confirms physical completion.
            sender
                .send(
                    ironloom_workers::factory::WorkerEvent::new(
                        ironloom_workers::factory::WorkerEventData {
                            worker_id: request.worker_id.clone(),
                            turn_id: request.turn_id.clone(),
                            item_id: request.item_id.clone(),
                            assignment_id: request.assignment_id.clone(),
                            inference_id: Some(request.inference_id.clone()),
                            tool_call_id: None,
                            kind,
                            text: String::new(),
                            usage: None,
                            state,
                        },
                    )
                    .unwrap(),
                )
                .await
                .ok();
        }
        // No terminal event means raw EOF with the original physical request still active.
    }
}
struct LostViewer(Arc<dyn ironloom_models::providers::Provider>);
impl ironloom_models::providers::Provider for LostViewer {
    fn stream(
        &self,
        request: InferenceRequest,
    ) -> BoxFuture<
        '_,
        Result<
            ironloom_models::providers::InferenceStream,
            ironloom_models::providers::AdapterError,
        >,
    > {
        Box::pin(async move {
            let original = self.0.stream(request).await?;
            drop(original);
            let (sender, receiver) = tokio::sync::mpsc::channel(1);
            drop(sender);
            Ok(receiver)
        })
    }
    fn cancel(
        &self,
        request: InferenceId,
    ) -> BoxFuture<'_, Result<(), ironloom_models::providers::AdapterError>> {
        self.0.cancel(request)
    }
}
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn owned_output_drains_after_viewer_loss_and_distinguishes_confirmed_terminal_from_eof() {
    use ironloom_models::providers::Provider;
    use ironloom_workers::factory::StreamKind;
    for terminal in [
        Some(StreamKind::Completed),
        Some(StreamKind::TerminationConfirmed),
        None,
    ] {
        let (fixture, database) = fresh_fixture(120_000).await;
        let binding = fixture.case("owned-output", "4096").await;
        let admission = fixture
            .backend
            .reserve_engine(&binding, &requirements())
            .await
            .unwrap();
        let (owner, driver) = owned_fixture_engine(&fixture, &binding, &admission);
        driver.release.add_permits(1);
        owner.load().await.unwrap();
        let provider = owner.provider(binding.clone()).await.unwrap();
        let viewer: Arc<dyn Provider> = Arc::new(LostViewer(provider.clone()));
        let backend = fixture.backend.clone();
        let original = binding.clone();
        let response = tokio::spawn(async move {
            backend
                .start_role_response(
                    original.claim,
                    original.worker_id,
                    original.role_id,
                    "Synthetic local role preparation".into(),
                    BTreeMap::from([(id("scripted"), viewer)]),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while driver.kernel.requests.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let request = driver.kernel.requests.lock().unwrap()[0].clone();
        let _ = tokio::time::timeout(Duration::from_secs(3), response)
            .await
            .unwrap()
            .unwrap();
        let previously_cancelled = driver.kernel.cancelled.lock().unwrap().clone();
        assert!(
            provider
                .cancel(InferenceId::new("foreign-request").unwrap())
                .await
                .is_err()
        );
        assert_eq!(
            *driver.kernel.cancelled.lock().unwrap(),
            previously_cancelled
        );
        provider.cancel(request.inference_id.clone()).await.unwrap();
        let cancellations = driver.kernel.cancelled.lock().unwrap().clone();
        assert_eq!(cancellations.len(), previously_cancelled.len() + 1);
        assert!(cancellations.iter().all(|id| id == &request.inference_id));
        // The public response consumer has lost its stream; physical ownership remains held.
        let running = resident_row(&fixture.state().await.1, &admission.resident_id);
        assert_eq!(running["active"], json!([request.inference_id]));
        let active_state = fixture.state().await;
        assert!(
            fixture
                .backend
                .engine_eviction_order(&[DeviceId::new("gpu").unwrap()])
                .await
                .unwrap()
                .is_empty(),
            "active inference protects shared weights"
        );
        assert!(owner.evict().await.is_err());
        assert_eq!(
            fixture.state().await,
            active_state,
            "denied eviction cannot mark active weights uncertain"
        );
        assert!(driver.kernel.alive.load(Ordering::SeqCst));
        let expected_state = match terminal {
            Some(StreamKind::Completed) => "ready",
            Some(StreamKind::TerminationConfirmed) => "stopped",
            _ => "uncertain",
        };
        driver.kernel.finish(terminal.clone()).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let resident = resident_row(&fixture.state().await.1, &admission.resident_id);
                if resident["state"] == expected_state
                    && (terminal.is_none() || resident["active"] == json!([]))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let final_state = fixture.state().await;
        assert!(
            provider.stream(request.clone()).await.is_err(),
            "original request cannot redispatch after terminal or uncertain EOF"
        );
        assert_eq!(driver.kernel.requests.lock().unwrap().len(), 1);
        assert_eq!(fixture.state().await, final_state);
        let resident = resident_row(&final_state.1, &admission.resident_id);
        if terminal.is_some() {
            assert_eq!(resident["active"], json!([]));
            assert_eq!(resident["state"], expected_state);
            assert_eq!(
                final_state.1["ledger"]["reservations"]
                    .as_array()
                    .unwrap()
                    .len(),
                usize::from(expected_state == "ready")
            );
            // The real role runner observed viewer EOF and closed its dialog authority.
            // Physical completion is retained even though this old facade cannot unload now.
            assert!(owner.unload(binding).await.is_err());
            ironloom_models::engines::runtime::Kernel::stop(driver.kernel.as_ref())
                .await
                .unwrap();
        } else {
            assert_eq!(resident["active"], json!([request.inference_id]));
            assert_eq!(resident["state"], "uncertain");
            assert_eq!(
                final_state.1["ledger"]["reservations"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            assert!(
                fixture
                    .backend
                    .renew_engine_residency(&admission)
                    .await
                    .is_err()
            );
            assert!(owner.unload(binding).await.is_err());
        }
        drop(provider);
        drop(owner);
        drop(driver);
        database.cleanup(fixture).await;
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn idle_resident_renewal_does_not_extend_assignment_or_restore_logged_out_use() {
    const OWNER_LEASE_MS: u64 = 900;
    for logout in [false, true] {
        let (fixture, database) = fresh_fixture(OWNER_LEASE_MS).await;
        let assignment_lease = if logout {
            Duration::from_secs(120)
        } else {
            Duration::from_millis(OWNER_LEASE_MS)
        };
        let binding = fixture
            .case_with_lease("idle-owner", "4096", assignment_lease)
            .await;
        let admission = fixture
            .backend
            .reserve_engine(&binding, &requirements())
            .await
            .unwrap();
        let (owner, driver) = owned_fixture_engine(&fixture, &binding, &admission);
        driver.release.add_permits(1);
        owner.load().await.unwrap();
        if logout {
            database.auth.logout(fixture.session.clone()).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(OWNER_LEASE_MS * 2)).await;
        let physical = resident_row(&fixture.state().await.1, &admission.resident_id);
        assert_eq!(physical["state"], "ready");
        assert!(
            physical["owner"]["expires_at_ms"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
                > admission.owner.expires_at_ms.get()
        );
        assert!(
            owner.provider(binding.clone()).await.is_err(),
            "resident maintenance cannot renew assignment authority or resurrect a logged-out session"
        );
        assert!(
            fixture
                .backend
                .engine_load_owned(&binding, &admission)
                .await
                .is_err()
        );
        // Idle physical ownership is independent of the original loading assignment/session.
        // The service may relinquish weights without granting that actor fresh model-use rights.
        let candidates = fixture
            .backend
            .engine_eviction_order(&[DeviceId::new("gpu").unwrap()])
            .await
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].resident_id, admission.resident_id);
        let before_eviction = fixture.state().await.1;
        let last_used =
            resident_row(&before_eviction, &admission.resident_id)["last_used_at_ms"].clone();
        owner.evict().await.unwrap();
        assert!(!driver.kernel.alive.load(Ordering::SeqCst));
        let stopped = fixture.state().await.1;
        let record = resident_row(&stopped, &admission.resident_id);
        assert_eq!(record["state"], "stopped");
        assert_eq!(
            record["last_used_at_ms"], last_used,
            "idle maintenance and eviction are not use"
        );
        assert_eq!(stopped["ledger"]["reservations"], json!([]));
        assert!(stopped["ledger"]["pools"][0]["used_bytes"].is_null());
        assert!(stopped["ledger"]["pools"][0]["external_used_bytes"].is_null());
        assert!(
            fixture
                .backend
                .engine_eviction_order(&[DeviceId::new("gpu").unwrap()])
                .await
                .unwrap()
                .is_empty()
        );
        drop(owner);
        drop(driver);
        database.cleanup(fixture).await;
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn expired_unstarted_owner_cannot_be_recovered_by_a_late_lifetime_handle() {
    const OWNER_LEASE_MS: u64 = 900;
    let (fixture, database) = fresh_fixture(OWNER_LEASE_MS).await;
    let binding = fixture.case("expired-unstarted-owner", "4096").await;
    let admission = fixture
        .backend
        .reserve_engine(&binding, &requirements())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(OWNER_LEASE_MS * 2)).await;
    let expired = fixture.state().await;
    assert!(
        fixture
            .backend
            .renew_engine_residency(&admission)
            .await
            .is_err()
    );
    assert_eq!(
        fixture.state().await,
        expired,
        "an expired owner is never renewed or replaced"
    );
    let (owner, driver) = owned_fixture_engine(&fixture, &binding, &admission);
    driver.release.add_permits(1);
    assert!(owner.load().await.is_err());
    assert_eq!(
        driver.entered.available_permits(),
        0,
        "expired authority must fail before driver loading"
    );
    assert!(!driver.kernel.alive.load(Ordering::SeqCst));
    let uncertain = fixture.state().await;
    assert_eq!(
        resident_row(&uncertain.1, &admission.resident_id)["state"],
        "uncertain"
    );
    assert!(
        fixture
            .backend
            .renew_engine_residency(&admission)
            .await
            .is_err()
    );
    assert_eq!(fixture.state().await, uncertain);
    drop(owner);
    drop(driver);
    database.cleanup(fixture).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn rejected_foreign_facade_open_cannot_mutate_or_cancel_the_original_active_request() {
    use ironloom_models::providers::Provider;
    use ironloom_workers::factory::StreamKind;
    let (fixture, database) = fresh_fixture(120_000).await;
    let original = fixture.case("original-facade", "4096").await;
    let foreign = fixture.case("other-facade", "4096").await;
    assert_ne!(original.claim.assignment_id, foreign.claim.assignment_id);
    assert_ne!(original.worker_id, foreign.worker_id);
    assert_eq!(original.load, foreign.load);
    let admission = fixture
        .backend
        .reserve_engine(&original, &requirements())
        .await
        .unwrap();
    let (owner, driver) = owned_fixture_engine(&fixture, &original, &admission);
    driver.release.add_permits(1);
    owner.load().await.unwrap();
    let original_provider = owner.provider(original.clone()).await.unwrap();
    let foreign_provider = owner.provider(foreign).await.unwrap();
    let backend = fixture.backend.clone();
    let binding = original.clone();
    let response = tokio::spawn(async move {
        backend
            .start_role_response(
                binding.claim,
                binding.worker_id,
                binding.role_id,
                "Synthetic local role preparation".into(),
                BTreeMap::from([(id("scripted"), original_provider as Arc<dyn Provider>)]),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while driver.kernel.requests.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let request = driver.kernel.requests.lock().unwrap()[0].clone();
    assert_eq!(request.assignment_id, original.claim.assignment_id);
    let before = fixture.state().await;
    assert_eq!(
        resident_row(&before.1, &admission.resident_id)["active"],
        json!([request.inference_id])
    );
    let rejected = foreign_provider.stream(request.clone()).await.is_err();
    let after_open = fixture.state().await;
    let rejected_cancel = foreign_provider
        .cancel(request.inference_id.clone())
        .await
        .is_err();
    let after_cancel = fixture.state().await;
    let cancellations = driver.kernel.cancelled.lock().unwrap().clone();
    driver.kernel.finish(Some(StreamKind::Completed)).await;
    let completed = tokio::time::timeout(Duration::from_secs(3), response)
        .await
        .unwrap()
        .unwrap();
    let _ = owner.unload(original).await;
    ironloom_models::engines::runtime::Kernel::stop(driver.kernel.as_ref())
        .await
        .unwrap();
    drop(foreign_provider);
    drop(owner);
    drop(driver);
    database.cleanup(fixture).await;
    assert!(
        rejected,
        "another actual facade cannot open the original request"
    );
    assert!(
        after_open == before
            && rejected_cancel
            && after_cancel == before
            && cancellations.is_empty(),
        "rejected opening changed victim catalog: {}; acquired cancel: {}; reached original kernel: {}",
        after_open != before,
        !rejected_cancel,
        !cancellations.is_empty()
    );
    assert!(
        completed.is_ok(),
        "the actual original admitted response remains functional"
    );
}

#[cfg(target_os = "linux")]
const PROCESS_HANDOFF_ENV: &str = "IRONLOOM_RESOURCE_PROCESS_HANDOFF";
#[cfg(target_os = "linux")]
const PROCESS_DATABASE_ENV: &str = "IRONLOOM_RESOURCE_PROCESS_DATABASE";
#[cfg(target_os = "linux")]
const PROCESS_OWNER_LEASE_MS: u64 = 900;

#[tokio::test]
#[ignore = "subprocess entry selected only by the actual process reconciliation fixture"]
#[cfg(target_os = "linux")]
async fn resource_owner_subprocess() {
    use ironloom_models::engines::Engine;
    let Some(directory) = std::env::var_os(PROCESS_HANDOFF_ENV).map(std::path::PathBuf::from)
    else {
        return;
    };
    let (fixture, database) = fixture_on(
        std::env::var(PROCESS_DATABASE_ENV)
            .unwrap()
            .parse()
            .unwrap(),
        PROCESS_OWNER_LEASE_MS,
        2,
        120_000,
        0,
        true,
    )
    .await;
    let binding = fixture.case("process-owned-resident", "4096").await;
    let admission = fixture
        .backend
        .reserve_engine(&binding, &requirements())
        .await
        .unwrap();
    let driver = scripted_driver(&binding);
    driver.release.add_permits(1);
    let callbacks = Arc::new(ironloom_runtime::backend::EngineCallbacks::new(
        fixture.backend.clone(),
        binding.clone(),
        admission.clone(),
    ));
    let engine = ironloom_models::engines::runtime::LocalEngine::new(driver.clone(), callbacks);
    // No OwnedEngine maintenance task: a live process and an expired residency lease must
    // remain distinct facts for recovery. This is an inert scripted driver, not a model load.
    let resident = engine
        .load(binding.load.clone(), admission.reservations.clone())
        .await
        .unwrap();
    fixture
        .backend
        .engine_loaded(&admission, &resident)
        .await
        .unwrap();
    let requests = Arc::new(std::sync::Mutex::new(vec![]));
    let provider: Arc<dyn ironloom_models::providers::Provider> = Arc::new(LocalRequest {
        store: fixture.store.clone(),
        requests: requests.clone(),
        backend: fixture.backend.clone(),
        binding: binding.clone(),
        resident,
    });
    fixture
        .backend
        .clone()
        .start_role_response(
            binding.claim,
            binding.worker_id,
            binding.role_id,
            "Synthetic local role preparation".into(),
            BTreeMap::from([(id("scripted"), provider)]),
        )
        .await
        .unwrap()
        .unwrap();
    let handoff = json!({
        "node":fixture.node,"session":fixture.session,
        "device":binding.load.selection.devices[0],"capabilities":driver.capabilities,
        "root":fixture.root.path(),"engine":fixture.profile["engine"],
        "resident":admission.resident_id,"requests":*requests.lock().unwrap()
    });
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(directory.join("handoff.tmp"))
        .unwrap();
    file.write_all(&serde_json::to_vec(&handoff).unwrap())
        .unwrap();
    file.sync_all().unwrap();
    drop(file);
    std::fs::rename(
        directory.join("handoff.tmp"),
        directory.join("handoff.json"),
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !directory.join("exit").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // Parent owns database cleanup after it observes this actual original process exit.
    drop(fixture);
    drop(database.auth);
    database.pool.close().await;
}

async fn save_resource_fixture(store: &Store, body: &Value) {
    let mut transaction = store.resource_observation().await.unwrap();
    let previous = transaction.state().await.unwrap().unwrap().revision;
    transaction.save(Some(previous), body).await.unwrap();
    transaction.commit().await.unwrap();
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
#[cfg(target_os = "linux")]
async fn actual_original_process_recovery_retains_live_expired_and_wrong_domain_claims() {
    let database = TestDatabase::create().await;
    let handoff_root = tempfile::tempdir().unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "resource_owner_subprocess",
            "--ignored",
            "--nocapture",
        ])
        .env_clear()
        .env(PROCESS_DATABASE_ENV, database.url())
        .env(PROCESS_HANDOFF_ENV, handoff_root.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !handoff_root.path().join("handoff.json").exists() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "original process must complete public setup before handoff"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let handoff: Value =
        serde_json::from_slice(&std::fs::read(handoff_root.path().join("handoff.json")).unwrap())
            .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(database.options())
        .await
        .unwrap();
    let store = Store::from_pool(pool.clone());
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
    let root = std::path::PathBuf::from(handoff["root"].as_str().unwrap());
    let session: AuthenticatedSession = decode(handoff["session"].clone());
    let device: DeviceIdentity = decode(handoff["device"].clone());
    let mut observed = (*device).clone();
    observed.reconciled = false;
    // Captured before recovery, with a node timestamp far beyond the database clock.
    // A timestamp comparison must never make this stale cached snapshot authoritative.
    let snapshot = |observed_at_ms: u64| {
        LocalResources::new(root.join("models"),vec![decode(handoff["capabilities"].clone())],vec![DeviceView {
        identity:DeviceIdentity::new(observed.clone()).unwrap(),
        address:NativeAddress::Cuda {uuid:"fixture-uuid".into()},
        resources:decode(json!({"device_id":device.device_id,"total_bytes":"110","used_bytes":"0","external_used_bytes":"0","observed_at_ms":observed_at_ms.to_string()}))
    }],vec![PoolPolicy {device_id:device.device_id.clone(),headroom_bytes:Counter::new(0),concurrency:Counter::new(2),observation_max_age_ms:Counter::new(120_000)}],Counter::new(PROCESS_OWNER_LEASE_MS)).unwrap()
    };
    let captured_time = resource_database_time(&store).await;
    let future_observation_ms = captured_time + FUTURE_NODE_SKEW_MS;
    let stale_resources = snapshot(captured_time);
    let resources = snapshot(future_observation_ms);
    let native_host = device.host_id.clone();
    let backend = Arc::new(
        FactoryBackend::new(
            store.clone(),
            auth.clone(),
            grants,
            BackendInfrastructure {
                node_id: decode(handoff["node"].clone()),
                providers: BTreeSet::from([id("scripted")]),
                engines: vec![decode(handoff["engine"].clone())],
                devices: vec![device],
                sandbox_available: true,
                projects_root: root.join("projects"),
            },
        )
        .await
        .unwrap()
        .with_local_resources(Arc::new(resources)),
    );
    let stale_backend = (*backend)
        .clone()
        .with_local_resources(Arc::new(stale_resources));
    let original = catalog_state(&store).await;
    let resident: ResidentModelId = decode(handoff["resident"].clone());
    let load = original.1["loads"][0].clone();
    let original_process = ironloom_workers::process::identity(child.id().unwrap()).unwrap();
    assert_eq!(
        load["process_owner"]["identity"]["pid"],
        original_process.pid.to_string()
    );
    assert_eq!(
        load["process_owner"]["identity"]["start"],
        original_process.start.get().to_string()
    );
    assert_eq!(
        load["process_owner"]["identity"]["boot"],
        json!(original_process.boot)
    );
    assert_eq!(load["dispatched_inferences"], handoff["requests"]);
    assert_eq!(handoff["requests"].as_array().unwrap().len(), 1);
    backend.reconcile_engine_residencies().await.unwrap();
    assert_eq!(
        catalog_state(&store).await,
        original,
        "live original owner must retain claims"
    );
    tokio::time::sleep(Duration::from_millis(PROCESS_OWNER_LEASE_MS * 2)).await;
    assert!(child.try_wait().unwrap().is_none());
    backend.reconcile_engine_residencies().await.unwrap();
    assert_eq!(
        catalog_state(&store).await,
        original,
        "lease expiry alone cannot confirm original process disappearance"
    );
    std::fs::write(handoff_root.path().join("exit"), []).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    for field in ["pid_namespace_device", "pid_namespace_inode", "init_start"] {
        let mut unknown = original.1.clone();
        let domain = &mut unknown["loads"][0]["process_owner"]["domain"];
        if field == "init_start" {
            domain[field] =
                json!((domain[field].as_str().unwrap().parse::<u64>().unwrap() + 1).to_string());
        } else {
            domain[field] = json!(domain[field].as_u64().unwrap() + 1);
        }
        save_resource_fixture(&store, &unknown).await;
        let before = catalog_state(&store).await;
        backend.reconcile_engine_residencies().await.unwrap();
        assert_eq!(
            catalog_state(&store).await,
            before,
            "different original observation domain must retain claims: {field}"
        );
        save_resource_fixture(&store, &original.1).await;
    }
    let reader = Arc::new(ScriptedRefreshRead::default());
    let devices = Arc::new(ironloom_models::devices::native::NativeDevices::new(
        native_host,
        ironloom_models::devices::native::Probe::Nvidia,
        reader.clone(),
    ));
    let refreshing_backend = backend.clone();
    let refreshing_session = session.clone();
    let refreshing_devices = devices.clone();
    let refreshing = tokio::spawn(async move {
        refreshing_backend
            .refresh_resource_catalog(&refreshing_session, &refreshing_devices)
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    // The authorized refresh captured the old revision, then blocked in the existing observer.
    tokio::time::timeout(
        Duration::from_secs(3),
        backend.reconcile_engine_residencies(),
    )
    .await
    .unwrap()
    .unwrap();
    let stopped = catalog_state(&store).await;
    reader.release.add_permits(1);
    assert!(
        matches!(refreshing.await.unwrap(), Err(ServiceError::Conflict)),
        "an observation spanning recovery must fail its original revision check"
    );
    assert_eq!(
        catalog_state(&store).await,
        stopped,
        "rejected in-flight metadata cannot overwrite recovered stop or unknown pressure"
    );
    assert_eq!(resident_row(&stopped.1, &resident)["state"], "stopped");
    assert_eq!(stopped.1["ledger"]["reservations"], json!([]));
    assert_eq!(stopped.1["ledger"]["pools"][0]["used_bytes"], Value::Null);
    assert_eq!(
        stopped.1["ledger"]["pools"][0]["external_used_bytes"],
        Value::Null
    );
    assert_eq!(
        stopped.1["ledger"]["pools"][0]["total_bytes"],
        original.1["ledger"]["pools"][0]["total_bytes"]
    );
    assert_eq!(
        stopped.1["loads"], original.1["loads"],
        "original process and once-only dispatch facts survive reconciliation"
    );
    backend.reconcile_engine_residencies().await.unwrap();
    assert_eq!(
        catalog_state(&store).await,
        stopped,
        "confirmed recovery is idempotent"
    );
    assert!(
        resource_database_time(&store).await < future_observation_ms,
        "the pre-recovery node timestamp must still lie beyond actual invalidation"
    );
    tokio::time::timeout(Duration::from_secs(7), async {
        while resource_database_time(&store).await <= future_observation_ms {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    // Let the real DB clock catch up so the old future-time rejection cannot mask stale replay.
    backend.reconcile_resource_catalog(&session).await.unwrap();
    assert_eq!(
        catalog_state(&store).await.1["ledger"]["pools"],
        stopped.1["ledger"]["pools"]
    );
    stale_backend
        .reconcile_resource_catalog(&session)
        .await
        .unwrap();
    let cached = catalog_state(&store).await;
    assert_eq!(
        cached.1["ledger"]["pools"], stopped.1["ledger"]["pools"],
        "old future-skewed cached pressure cannot restore any invalidated usage, total or observation time"
    );
    assert_eq!(cached.1["loads"], stopped.1["loads"]);
    assert_eq!(reader.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let receipt_before = resource_database_time(&store).await;
    reader.release.add_permits(1);
    backend
        .refresh_resource_catalog(&session, &devices)
        .await
        .unwrap();
    let receipt_after = resource_database_time(&store).await;
    let fresh = catalog_state(&store).await;
    let pressure = &fresh.1["ledger"]["pools"][0];
    assert_eq!(pressure["used_bytes"], "0");
    assert_eq!(
        pressure["external_used_bytes"],
        Value::Null,
        "scripted native metadata does not invent external attribution"
    );
    assert_eq!(
        pressure["total_bytes"],
        SCRIPTED_REFRESH_TOTAL_BYTES.to_string()
    );
    let receipt = pressure["observed_at_ms"]
        .as_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!(
        (receipt_before..=receipt_after).contains(&receipt),
        "freshness uses the database receipt, not the node clock"
    );
    assert!(receipt > future_observation_ms);
    assert_eq!(fresh.1["loads"], stopped.1["loads"]);
    assert_eq!(reader.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    drop(stale_backend);
    drop(backend);
    drop(auth);
    drop(store);
    pool.close().await;
    database.remove().await;
}

#[cfg(target_os = "linux")]
const FUTURE_NODE_SKEW_MS: u64 = 5_000;
const SCRIPTED_REFRESH_TOTAL_BYTES: u64 = 1024 * 1024;
struct ScriptedRefreshRead {
    used_mib: std::sync::atomic::AtomicU64,
    fail: AtomicBool,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
    calls: std::sync::atomic::AtomicUsize,
}
impl Default for ScriptedRefreshRead {
    fn default() -> Self {
        Self {
            used_mib: std::sync::atomic::AtomicU64::new(0),
            fail: AtomicBool::new(false),
            entered: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}
impl ironloom_models::devices::native::ProbeRunner for ScriptedRefreshRead {
    fn configuration_binding(&self, _: ironloom_models::devices::native::Probe) -> ActorId {
        id("scripted-resource-observer")
    }
    fn read(
        &self,
        probe: ironloom_models::devices::native::Probe,
    ) -> BoxFuture<'_, Result<Vec<u8>, ironloom_models::providers::AdapterError>> {
        Box::pin(async move {
            assert_eq!(probe, ironloom_models::devices::native::Probe::Nvidia);
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
            if self.fail.load(Ordering::SeqCst) {
                return Err(ironloom_models::providers::AdapterError::Unavailable);
            }
            Ok(format!(
                "fixture-uuid, 1, {}\n",
                self.used_mib.load(Ordering::SeqCst)
            )
            .into_bytes())
        })
    }
}
async fn resource_database_time(store: &Store) -> u64 {
    let mut transaction = store.resource_observation().await.unwrap();
    let time = transaction.database_time_ms().await.unwrap();
    transaction.commit().await.unwrap();
    time
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn idle_eviction_orders_only_current_known_idle_original_owners() {
    let (fixture, database) = fresh_fixture(120_000).await;
    let first = fixture.case("old-idle", "4096").await;
    let second = fixture.case("new-idle", "2048").await;
    // Two explicit scripted demands exactly share the configured 110-byte pool.
    let demand: EngineRequirements = decode(
        json!({"compatibility":"supported","reason":"Explicit synthetic two-resident demand","target_weight_bytes":"40","draft_weight_bytes":"0","cache_bytes":"5","runtime_overhead_bytes":"10","accelerator_bytes":"0"}),
    );
    let old = fixture
        .backend
        .reserve_engine(&first, &demand)
        .await
        .unwrap();
    let (old_owner, old_driver) = owned_fixture_engine(&fixture, &first, &old);
    old_driver.release.add_permits(1);
    old_owner.load().await.unwrap();
    let old_time =
        resident_row(&fixture.state().await.1, &old.resident_id)["last_used_at_ms"].clone();
    // Use the database clock, rather than assuming two admissions receive distinct milliseconds.
    tokio::time::timeout(Duration::from_secs(5), async {
        while resource_database_time(&fixture.store).await
            <= old_time.as_str().unwrap().parse::<u64>().unwrap()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let new = fixture
        .backend
        .reserve_engine(&second, &demand)
        .await
        .unwrap();
    let (new_owner, new_driver) = owned_fixture_engine(&fixture, &second, &new);
    new_driver.release.add_permits(1);
    new_owner.load().await.unwrap();
    let pools = [DeviceId::new("gpu").unwrap()];
    let ordered = fixture.backend.engine_eviction_order(&pools).await.unwrap();
    assert_eq!(
        ordered.iter().map(|a| &a.resident_id).collect::<Vec<_>>(),
        vec![&old.resident_id, &new.resident_id]
    );
    let original = fixture.state().await.1;
    for protected in ["uncertain", "expired", "foreign-domain"] {
        let mut changed = original.clone();
        let index = changed["ledger"]["residents"]
            .as_array()
            .unwrap()
            .iter()
            .position(|r| r["resident_id"] == json!(old.resident_id))
            .unwrap();
        match protected {
            "uncertain" => changed["ledger"]["residents"][index]["state"] = json!("uncertain"),
            "expired" => {
                changed["ledger"]["residents"][index]["owner"]["expires_at_ms"] = json!("1");
                let reservations = changed["ledger"]["residents"][index]["reservations"]
                    .as_array()
                    .unwrap()
                    .clone();
                for reservation in changed["ledger"]["reservations"].as_array_mut().unwrap() {
                    if reservations.contains(&reservation["reservation_id"]) {
                        reservation["expires_at_ms"] = json!("1");
                    }
                }
            }
            _ => {
                let load = changed["loads"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|l| l["resident_id"] == json!(old.resident_id))
                    .unwrap();
                let inode = load["process_owner"]["domain"]["pid_namespace_inode"]
                    .as_u64()
                    .unwrap();
                load["process_owner"]["domain"]["pid_namespace_inode"] = json!(inode + 1);
            }
        }
        // Negative ownership/state corruption cannot manufacture a positive original identity.
        save_resource_fixture(&fixture.store, &changed).await;
        let before = fixture.state().await;
        let candidates = fixture.backend.engine_eviction_order(&pools).await.unwrap();
        assert_eq!(candidates.len(), 1, "{protected}");
        assert_eq!(candidates[0].resident_id, new.resident_id, "{protected}");
        assert_eq!(
            fixture.state().await,
            before,
            "candidate inspection is read-only: {protected}"
        );
        save_resource_fixture(&fixture.store, &original).await;
    }
    old_owner.evict().await.unwrap();
    new_owner.evict().await.unwrap();
    drop((old_owner, new_owner, old_driver, new_driver));
    database.cleanup(fixture).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn idle_eviction_fences_reuse_and_retains_capacity_until_stop_after_caller_loss() {
    let (fixture, database) = fresh_fixture(120_000).await;
    let first = fixture.case("evicted-original", "4096").await;
    let reuse = fixture.case("eviction-reuse", "4096").await;
    let admission = fixture
        .backend
        .reserve_engine(&first, &requirements())
        .await
        .unwrap();
    let (owner, driver) = owned_fixture_engine(&fixture, &first, &admission);
    driver.release.add_permits(1);
    owner.load().await.unwrap();
    let gate = Arc::new(ScriptStop {
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    *driver.kernel.stop_gate.lock().unwrap() = Some(gate.clone());
    let caller_owner = owner.clone();
    let caller = tokio::spawn(async move { caller_owner.evict().await });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let held = fixture.state().await;
    assert_eq!(
        resident_row(&held.1, &admission.resident_id)["state"],
        "unloading"
    );
    assert!(driver.kernel.alive.load(Ordering::SeqCst));
    assert_eq!(
        held.1["ledger"]["reservations"].as_array().unwrap().len(),
        1
    );
    assert!(
        fixture
            .backend
            .reserve_engine(&reuse, &requirements())
            .await
            .is_err()
    );
    assert_eq!(
        fixture.state().await,
        held,
        "Unloading must fence reuse without changing claims"
    );
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    assert_eq!(
        fixture.state().await,
        held,
        "losing the caller cannot prove stop"
    );
    gate.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let state = fixture.state().await.1;
            if resident_row(&state, &admission.resident_id)["state"] == "stopped" {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!driver.kernel.alive.load(Ordering::SeqCst));
    let stopped = fixture.state().await.1;
    assert_eq!(stopped["ledger"]["reservations"], json!([]));
    assert!(stopped["ledger"]["pools"][0]["used_bytes"].is_null());
    assert!(stopped["ledger"]["pools"][0]["external_used_bytes"].is_null());
    drop((owner, driver));
    database.cleanup(fixture).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn explicit_allowance_reserves_total_once_with_headroom_and_exact_current_binding() {
    let (mut fixture, database) = fresh_fixture_with_headroom(120_000, 2, 120_000, 30).await;
    fixture.profile["local_binding"]["options"]["memory_allowance_bytes"] = json!("81");
    let oversized = fixture.case("allowance-headroom", "4096").await;
    let oversized_artifact = fixture.backend.engine_artifact(&oversized).await.unwrap();
    let empty = fixture.state().await;
    assert!(
        fixture
            .backend
            .reserve_engine(&oversized, &oversized_artifact.requirements)
            .await
            .is_err(),
        "81 bytes plus 30 bytes of headroom exceeds an otherwise empty 110-byte pool"
    );
    assert_eq!(fixture.state().await, empty);
    fixture.profile["local_binding"]["options"]["memory_allowance_bytes"] = json!("80");
    let binding = fixture.case("allowance-original", "4096").await;
    let artifact = fixture.backend.engine_artifact(&binding).await.unwrap();
    assert_eq!(artifact.requirements.total_bytes(), None);
    assert_eq!(
        binding.load.options.memory_allowance_bytes,
        Some(Counter::new(80))
    );
    let baseline = fixture.state().await;
    let mut unsupported = (*artifact.requirements).clone();
    unsupported.compatibility = Compatibility::Unsupported;
    assert!(
        fixture
            .backend
            .reserve_engine(&binding, &EngineRequirements::new(unsupported).unwrap())
            .await
            .is_err()
    );
    assert_eq!(fixture.state().await, baseline);
    let admission = fixture
        .backend
        .reserve_engine(&binding, &artifact.requirements)
        .await
        .unwrap();
    fixture
        .backend
        .engine_load(&binding, &binding.load, &admission.reservations)
        .await
        .unwrap();
    // Synthetic driver observation exercises existing lifecycle accounting without an engine load.
    let observed: Residency = decode(
        json!({"resident_id":admission.resident_id,"selection":binding.load.selection,
        "draft":binding.load.options.draft,"observed_cache_bytes":null,"active_requests":"0",
        "last_used_at_ms":"1","reserved_bytes":"80"}),
    );
    fixture
        .backend
        .engine_loaded(&admission, &observed)
        .await
        .unwrap();
    let state = fixture.state().await;
    assert_eq!(state.1["ledger"]["reservations"][0]["bytes"], json!("80"));
    assert_eq!(state.1["ledger"]["pools"][0]["headroom_bytes"], json!("30"));
    assert_eq!(
        fixture
            .backend
            .reserve_engine(&binding, &artifact.requirements)
            .await
            .unwrap()
            .resident_id,
        admission.resident_id
    );
    assert_eq!(
        fixture.state().await,
        state,
        "same original admission is idempotent"
    );
    fixture.profile["local_binding"]["options"]["memory_allowance_bytes"] = json!("81");
    let changed = fixture.case("allowance-changed", "4096").await;
    assert!(
        fixture
            .backend
            .reserve_engine(&changed, &artifact.requirements)
            .await
            .is_err(),
        "a changed allowance cannot borrow the old Ready allocation"
    );
    assert_eq!(fixture.state().await, state);
    let project = binding.claim.project_id.clone();
    let current = fixture
        .backend
        .configuration(fixture.session.clone(), Some(project.clone()))
        .await
        .unwrap();
    fixture.backend.configure(fixture.session.clone(), decode(json!({"command_id":"change-original-allowance","project_id":project,"expected_revision":current.revision,"changes":{"models":[fixture.profile.clone()]}}))).await.unwrap();
    assert!(
        fixture
            .backend
            .reserve_engine(&binding, &artifact.requirements)
            .await
            .is_err(),
        "old binding cannot adopt changed configured allowance"
    );
    assert_eq!(fixture.state().await, state);
    database.cleanup(fixture).await;
}

#[path = "resource_admission/catalog_events.rs"]
mod catalog_events;

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn registered_observer_fences_late_capture_and_requires_new_publication_without_releasing_capacity()
 {
    use ironloom_models::devices::native::{NativeDevices, Probe};
    const WAIT: Duration = Duration::from_secs(5);
    let (fixture, database) = fresh_fixture(120_000).await;
    let request = fixture.case("observer-admission", "4096").await;
    let reader = Arc::new(ScriptedRefreshRead::default());
    let devices = Arc::new(NativeDevices::new(
        request.load.selection.devices[0].host_id.clone(),
        Probe::Nvidia,
        reader.clone(),
    ));
    let owner = Arc::new(
        fixture
            .backend
            .start_resource_observer(&devices, &id("observer-instance"))
            .await
            .unwrap(),
    );
    let unchanged = fixture.state().await;
    assert!(
        fixture
            .backend
            .reserve_engine(&request, &requirements())
            .await
            .is_err(),
        "registration makes old pressure historical without clearing it"
    );
    assert_eq!(fixture.state().await, unchanged);
    let capture = {
        let owner = owner.clone();
        let devices = devices.clone();
        let backend = fixture.backend.clone();
        tokio::spawn(async move {
            backend
                .refresh_owned_resource_catalog(&owner, &devices)
                .await
        })
    };
    tokio::time::timeout(WAIT, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    fixture
        .store
        .release_resource_observer(owner.claim())
        .await
        .unwrap();
    tokio::time::timeout(WAIT, owner.lost()).await.unwrap();
    let fresh = Arc::new(
        fixture
            .backend
            .start_resource_observer(&devices, &id("replacement-observer-instance"))
            .await
            .unwrap(),
    );
    assert!(fresh.claim().fence > owner.claim().fence);
    assert_eq!(
        reader.calls.load(Ordering::SeqCst),
        1,
        "ownership recovery itself never probes hardware"
    );
    reader.release.add_permits(1);
    assert!(
        tokio::time::timeout(WAIT, capture)
            .await
            .unwrap()
            .unwrap()
            .is_err(),
        "original readonly completion cannot publish under the replacement fence"
    );
    assert_eq!(fixture.state().await, unchanged);
    assert!(
        fixture
            .backend
            .reserve_engine(&request, &requirements())
            .await
            .is_err()
    );
    let calls = reader.calls.load(Ordering::SeqCst);
    assert!(
        fixture
            .backend
            .refresh_resource_catalog(&fixture.session, &devices)
            .await
            .is_err(),
        "registered mode has no unowned fallback"
    );
    assert_eq!(reader.calls.load(Ordering::SeqCst), calls);
    reader.release.add_permits(1);
    fixture
        .backend
        .refresh_owned_resource_catalog(&fresh, &devices)
        .await
        .unwrap();
    let admitted = fixture
        .backend
        .reserve_engine(&request, &requirements())
        .await
        .unwrap();
    assert_eq!(admitted.reservations.len(), 1);
    reader.entered.acquire().await.unwrap().forget(); // Successful current capture's entry.
    let next_request = fixture.case("observer-next-admission", "2048").await;
    let selected = request.load.selection.devices[0].clone();
    let mut selected_identity = (*selected).clone();
    selected_identity.reconciled = false;
    let changed_resources=LocalResources::new(fixture.root.path().join("models"),vec![],vec![DeviceView {
        identity:DeviceIdentity::new(selected_identity).unwrap(),address:NativeAddress::Cuda {uuid:"fixture-uuid".into()},
        resources:decode(json!({"device_id":selected.device_id,"total_bytes":"110","used_bytes":"0","external_used_bytes":"0","observed_at_ms":"1"})),
    }],vec![PoolPolicy {device_id:selected.device_id.clone(),headroom_bytes:Counter::new(0),concurrency:Counter::new(3),observation_max_age_ms:Counter::new(120_000)}],Counter::new(120_000)).unwrap();
    let changed_backend = (*fixture.backend)
        .clone()
        .with_local_resources(Arc::new(changed_resources));
    changed_backend
        .reconcile_resource_catalog(&fixture.session)
        .await
        .unwrap();
    assert!(
        fixture
            .backend
            .reserve_engine(&next_request, &requirements())
            .await
            .is_err(),
        "canonical policy changes make the old publication historical"
    );
    let calls = reader.calls.load(Ordering::SeqCst);
    assert!(
        fixture
            .backend
            .refresh_owned_resource_catalog(&fresh, &devices)
            .await
            .is_err(),
        "the immutable old selection cannot publish against another current policy"
    );
    assert_eq!(reader.calls.load(Ordering::SeqCst), calls);
    fixture
        .backend
        .reconcile_resource_catalog(&fixture.session)
        .await
        .unwrap();
    assert!(
        fixture
            .backend
            .reserve_engine(&next_request, &requirements())
            .await
            .is_err(),
        "policy A→B→A does not revive historical pressure"
    );
    reader.release.add_permits(1);
    fixture
        .backend
        .refresh_owned_resource_catalog(&fresh, &devices)
        .await
        .unwrap();
    reader.entered.acquire().await.unwrap().forget();
    fixture
        .backend
        .reserve_engine(&next_request, &requirements())
        .await
        .unwrap();
    let reserved = fixture.state().await;
    assert_eq!(
        reserved.1["ledger"]["reservations"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    drop(changed_backend);
    let held_capture = {
        let fresh = fresh.clone();
        let devices = devices.clone();
        let backend = fixture.backend.clone();
        tokio::spawn(async move {
            backend
                .refresh_owned_resource_catalog(&fresh, &devices)
                .await
        })
    };
    tokio::time::timeout(WAIT, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let held_catalog = fixture.store.resource_observation().await.unwrap();
    let terminated:Vec<bool>=sqlx::query_scalar("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname=current_database() AND application_name='ironloom-state-events'").fetch_all(&database.pool).await.unwrap();
    assert_eq!(
        terminated,
        vec![true],
        "terminate only this fresh fixture's dedicated listener while durable release is blocked"
    );
    tokio::time::timeout(WAIT, fresh.lost()).await.unwrap();
    reader.release.add_permits(1);
    assert!(
        tokio::time::timeout(WAIT, held_capture)
            .await
            .unwrap()
            .unwrap()
            .is_err(),
        "latched owner loss rejects the original read without waiting for its blocked durable release"
    );
    let calls = reader.calls.load(Ordering::SeqCst);
    assert!(
        fixture
            .backend
            .refresh_owned_resource_catalog(&fresh, &devices)
            .await
            .is_err()
    );
    assert_eq!(
        reader.calls.load(Ordering::SeqCst),
        calls,
        "a lost owner starts no future probes"
    );
    drop(held_catalog);
    Arc::try_unwrap(fresh)
        .ok()
        .unwrap()
        .finish(&fixture.backend)
        .await
        .unwrap();
    assert_eq!(
        fixture.state().await,
        reserved,
        "observer release does not free physical reservations or resident state"
    );
    assert!(
        Arc::try_unwrap(owner)
            .ok()
            .unwrap()
            .finish(&fixture.backend)
            .await
            .is_err(),
        "old handle finish cannot release a replacement fence"
    );
    database.cleanup(fixture).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn shared_host_observer_contenders_retain_original_read_and_publish_only_current_pressure() {
    use ironloom_models::devices::native::{NativeDevices, Probe};
    const WAIT: Duration = Duration::from_secs(5);
    const QUIET: Duration = Duration::from_millis(100);
    let (fixture, database) = fresh_fixture(120_000).await;
    let request = fixture.case("shared-observer", "4096").await;
    let host = request.load.selection.devices[0].host_id.clone();
    let first_read = Arc::new(ScriptedRefreshRead::default());
    let second_read = Arc::new(ScriptedRefreshRead::default());
    let first_devices = Arc::new(NativeDevices::new(
        host.clone(),
        Probe::Nvidia,
        first_read.clone(),
    ));
    let second_devices = Arc::new(NativeDevices::new(
        host.clone(),
        Probe::Nvidia,
        second_read.clone(),
    ));
    let first = fixture
        .backend
        .spawn_shared_resource_observer(first_devices, id("shared-first"))
        .await
        .unwrap();
    tokio::time::timeout(WAIT, first_read.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let original = fixture
        .store
        .resource_observer_snapshot(&host)
        .await
        .unwrap()
        .owner
        .unwrap()
        .0;
    let second = fixture
        .backend
        .spawn_shared_resource_observer(second_devices, id("shared-second"))
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(QUIET, second_read.entered.acquire())
            .await
            .is_err(),
        "another viewer must not perform an unowned capture"
    );
    assert!(
        fixture
            .backend
            .reserve_engine(&request, &requirements())
            .await
            .is_err(),
        "registered pressure without a current publication is historical"
    );
    drop(first);
    assert!(
        tokio::time::timeout(QUIET, second_read.entered.acquire())
            .await
            .is_err(),
        "caller loss cannot claim the original read stopped"
    );
    first_read.release.add_permits(1);
    tokio::time::timeout(WAIT, second_read.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let replacement = fixture
        .store
        .resource_observer_snapshot(&host)
        .await
        .unwrap()
        .owner
        .unwrap()
        .0;
    assert!(replacement.fence > original.fence);
    assert_eq!(replacement.binding.instance, id("shared-second"));
    let mut published = fixture
        .store
        .subscribe_current_changes(
            ironloom_storage::postgres::changes::ChangeScope::ResourcePool(
                request.load.selection.devices[0].device_id.clone(),
            ),
        )
        .await
        .unwrap();
    second_read.release.add_permits(1);
    tokio::time::timeout(WAIT, published.next())
        .await
        .unwrap()
        .unwrap();
    let admitted = fixture
        .backend
        .reserve_engine(&request, &requirements())
        .await
        .unwrap();
    assert_eq!(admitted.reservations.len(), 1);
    assert!(
        tokio::time::timeout(QUIET, second_read.entered.acquire())
            .await
            .is_err(),
        "quiet consumers do not probe or reread on an internal timer"
    );
    assert_eq!(first_read.calls.load(Ordering::SeqCst), 1);
    assert_eq!(second_read.calls.load(Ordering::SeqCst), 1);
    fixture
        .store
        .renew_resource_observer(&replacement, Duration::from_secs(90))
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(QUIET, second_read.entered.acquire())
            .await
            .is_err(),
        "matching renewal is deadline-only and starts no capture"
    );
    let physical = fixture.state().await;
    second.shutdown().await.unwrap();
    assert_eq!(
        fixture.state().await,
        physical,
        "releasing the observer preserves original reservations and resident facts"
    );
    drop(published);
    database.cleanup(fixture).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn registered_observation_wait_requeues_only_after_real_current_publication() {
    use ironloom_models::devices::native::{NativeDevices, Probe};
    use ironloom_runtime::{backend::AssignmentProgress, local_engines::LocalEngineOwners};
    const WAIT: Duration = Duration::from_secs(5);
    for reconnect in [false, true] {
        let (mut fixture, database) = fresh_fixture(120_000).await;
        let request = fixture.case("registered-observation-wait", "4096").await;
        let driver = scripted_driver(&request);
        let owners = Arc::new(
            LocalEngineOwners::new(vec![Arc::new(ScriptInstallation {
                driver: driver.clone(),
                complete: true,
            })])
            .unwrap()
            .with_registered_observer(),
        );
        fixture.backend = Arc::new((*fixture.backend).clone().with_local_engines(&owners));
        let result = tokio::time::timeout(
            WAIT,
            fixture
                .backend
                .clone()
                .start_configured_assignment(request.claim.clone()),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(matches!(result, AssignmentProgress::WaitingForResources));
        let wait = fixture
            .store
            .get(
                "assignment_resource_wait",
                &id(request.claim.assignment_id.as_str()),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(wait.body["reason"], "observation");
        assert_eq!(wait.body["released"], true);
        assert!(driver.kernel.requests.lock().unwrap().is_empty());
        assert_eq!(
            driver.entered.available_permits(),
            0,
            "missing observer record never selects an unowned probe or engine load"
        );
        let waker = fixture.backend.spawn_resource_wait_waker().await.unwrap();
        assert!(
            fixture
                .backend
                .wake_resource_waits(None)
                .await
                .unwrap()
                .requeued
                .is_empty()
        );
        if reconnect {
            let mut signal = fixture
                .store
                .subscribe_current_changes(ironloom_storage::postgres::changes::ChangeScope::Node(
                    fixture.node.clone(),
                ))
                .await
                .unwrap();
            let terminated:Vec<bool>=sqlx::query_scalar("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname=current_database() AND application_name='ironloom-state-events'").fetch_all(&database.pool).await.unwrap();
            assert_eq!(
                terminated,
                vec![true],
                "terminate only this fresh fixture's registered listener"
            );
            assert!(matches!(
                tokio::time::timeout(WAIT, signal.next())
                    .await
                    .unwrap()
                    .unwrap(),
                ironloom_storage::postgres::changes::ChangeDelivery::ResyncRequired(_)
            ));
            drop(signal);
        }
        let reader = Arc::new(ScriptedRefreshRead::default());
        let devices = Arc::new(NativeDevices::new(
            request.load.selection.devices[0].host_id.clone(),
            Probe::Nvidia,
            reader.clone(),
        ));
        let observer = fixture
            .backend
            .spawn_shared_resource_observer(devices, id("observation-wait-owner"))
            .await
            .unwrap();
        tokio::time::timeout(WAIT, reader.entered.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        let mut node = fixture
            .store
            .subscribe_current_changes(ironloom_storage::postgres::changes::ChangeScope::Node(
                fixture.node.clone(),
            ))
            .await
            .unwrap();
        reader.release.add_permits(1);
        let claim = tokio::time::timeout(WAIT, async {
            loop {
                if let Some(claim) = fixture
                    .store
                    .claim_next(
                        &fixture.node,
                        &id("shared-service-instance"),
                        Duration::from_secs(120),
                    )
                    .await
                    .unwrap()
                {
                    break claim;
                }
                node.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(claim.assignment_id, request.claim.assignment_id);
        assert!(claim.fence > request.claim.fence);
        assert!(
            driver.kernel.requests.lock().unwrap().is_empty(),
            "event wake uses Resume, never inference or allocation"
        );
        assert_eq!(reader.calls.load(Ordering::SeqCst), 1);
        driver.release.add_permits(1);
        finish_configured_local(
            fixture.backend.clone().start_configured_assignment(claim),
            &driver,
        )
        .await;
        assert_eq!(
            reader.calls.load(Ordering::SeqCst),
            1,
            "registered consumers reuse current pressure without a waiter probe"
        );
        assert!(
            owners
                .evict_idle(&fixture.backend, &[DeviceId::new("gpu").unwrap()])
                .await
                .unwrap()
        );
        waker.shutdown().await.unwrap();
        observer.shutdown().await.unwrap();
        drop(node);
        drop(owners);
        drop(driver);
        database.cleanup(fixture).await;
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn shared_observer_recovers_known_expiry_and_rejects_late_original_capture() {
    use ironloom_models::devices::native::{NativeDevices, Probe};
    const WAIT: Duration = Duration::from_secs(5);
    const ORIGINAL_TTL: Duration = Duration::from_millis(150);
    const QUIET: Duration = Duration::from_millis(40);
    let (fixture, database) = fresh_fixture(120_000).await;
    let request = fixture.case("observer-expiry", "4096").await;
    let host = request.load.selection.devices[0].host_id.clone();
    let reader = Arc::new(ScriptedRefreshRead::default());
    let devices = Arc::new(NativeDevices::new(
        host.clone(),
        Probe::Nvidia,
        reader.clone(),
    ));
    let prepared = fixture
        .backend
        .start_resource_observer(&devices, &id("expired-process"))
        .await
        .unwrap();
    let binding = prepared.claim().binding.clone();
    prepared.finish(&fixture.backend).await.unwrap();
    let expired = fixture
        .store
        .claim_resource_observer(&host, &binding, ORIGINAL_TTL)
        .await
        .unwrap();
    let original = fixture
        .backend
        .spawn_shared_resource_observer(devices, id("recovering-process"))
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(QUIET, reader.entered.acquire())
            .await
            .is_err()
    );
    tokio::time::timeout(WAIT, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let first = fixture
        .store
        .resource_observer_snapshot(&host)
        .await
        .unwrap()
        .owner
        .unwrap()
        .0;
    assert!(first.fence > expired.claim.fence);
    let before = fixture.state().await;
    fixture
        .store
        .release_resource_observer(&first)
        .await
        .unwrap();
    let replacement_read = Arc::new(ScriptedRefreshRead::default());
    let replacement_devices = Arc::new(NativeDevices::new(
        host.clone(),
        Probe::Nvidia,
        replacement_read.clone(),
    ));
    let replacement = fixture
        .backend
        .spawn_shared_resource_observer(replacement_devices, id("replacement-process"))
        .await
        .unwrap();
    tokio::time::timeout(WAIT, replacement_read.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let second = fixture
        .store
        .resource_observer_snapshot(&host)
        .await
        .unwrap()
        .owner
        .unwrap()
        .0;
    assert!(second.fence > first.fence);
    assert_eq!(
        fixture.state().await,
        before,
        "expiry and recovery never release allocations or publish pressure"
    );
    let mut publication = fixture
        .store
        .subscribe_current_changes(
            ironloom_storage::postgres::changes::ChangeScope::ResourcePool(
                request.load.selection.devices[0].device_id.clone(),
            ),
        )
        .await
        .unwrap();
    replacement_read.release.add_permits(1);
    tokio::time::timeout(WAIT, publication.next())
        .await
        .unwrap()
        .unwrap();
    let current = fixture.state().await;
    reader.release.add_permits(1);
    assert!(
        tokio::time::timeout(WAIT, original.shutdown())
            .await
            .unwrap()
            .is_err(),
        "lost exact owner cannot release the replacement fence"
    );
    assert_eq!(
        fixture.state().await,
        current,
        "late old read cannot overwrite the replacement's current publication"
    );
    assert_eq!(
        reader.calls.load(Ordering::SeqCst),
        1,
        "lost original task starts no future probes"
    );
    fixture
        .backend
        .reserve_engine(&request, &requirements())
        .await
        .unwrap();
    replacement.shutdown().await.unwrap();
    drop(publication);
    database.cleanup(fixture).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn shared_observer_failed_capture_preserves_receipt_and_uses_only_selected_max_age() {
    use ironloom_models::devices::native::{NativeDevices, Probe};
    const WAIT: Duration = Duration::from_secs(5);
    const MAX_AGE_MS: u64 = 350;
    const QUIET: Duration = Duration::from_millis(60);
    let (fixture, database) = fresh_fixture_with_policy(120_000, 3, MAX_AGE_MS).await;
    let request = fixture.case("observer-failure-cadence", "4096").await;
    let reader = Arc::new(ScriptedRefreshRead::default());
    let devices = Arc::new(NativeDevices::new(
        request.load.selection.devices[0].host_id.clone(),
        Probe::Nvidia,
        reader.clone(),
    ));
    let observer = fixture
        .backend
        .spawn_shared_resource_observer(devices, id("cadence-owner"))
        .await
        .unwrap();
    tokio::time::timeout(WAIT, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let mut publication = fixture
        .store
        .subscribe_current_changes(
            ironloom_storage::postgres::changes::ChangeScope::ResourcePool(
                request.load.selection.devices[0].device_id.clone(),
            ),
        )
        .await
        .unwrap();
    reader.release.add_permits(1);
    tokio::time::timeout(WAIT, publication.next())
        .await
        .unwrap()
        .unwrap();
    let received = fixture.state().await;
    assert!(
        tokio::time::timeout(QUIET, reader.entered.acquire())
            .await
            .is_err(),
        "no internal status timer starts an early external read"
    );
    tokio::time::timeout(WAIT, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    reader.fail.store(true, Ordering::SeqCst);
    reader.release.add_permits(1);
    assert!(
        tokio::time::timeout(QUIET, reader.entered.acquire())
            .await
            .is_err(),
        "failure does not create an immediate retry loop"
    );
    tokio::time::timeout(WAIT, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert_eq!(
        fixture.state().await,
        received,
        "a failed capture never refreshes receipt or invalidates physical history"
    );
    assert!(
        fixture
            .backend
            .reserve_engine(&request, &requirements())
            .await
            .is_err(),
        "expired historical pressure is not a new fit"
    );
    reader.fail.store(false, Ordering::SeqCst);
    reader.release.add_permits(1);
    tokio::time::timeout(WAIT, publication.next())
        .await
        .unwrap()
        .unwrap();
    fixture
        .backend
        .reserve_engine(&request, &requirements())
        .await
        .unwrap();
    observer.shutdown().await.unwrap();
    assert_eq!(reader.calls.load(Ordering::SeqCst), 3);
    drop(publication);
    database.cleanup(fixture).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn shared_observer_policy_event_releases_old_cycle_before_external_deadline() {
    use ironloom_models::devices::native::{NativeDevices, Probe};
    const WAIT: Duration = Duration::from_secs(5);
    const LONG_MAX_AGE_MS: u64 = 120_000;
    let (fixture, database) = fresh_fixture_with_policy(120_000, 3, LONG_MAX_AGE_MS).await;
    let request = fixture.case("observer-policy-wake", "4096").await;
    let reader = Arc::new(ScriptedRefreshRead::default());
    let devices = Arc::new(NativeDevices::new(
        request.load.selection.devices[0].host_id.clone(),
        Probe::Nvidia,
        reader.clone(),
    ));
    let original = fixture
        .backend
        .spawn_shared_resource_observer(devices.clone(), id("policy-original"))
        .await
        .unwrap();
    tokio::time::timeout(WAIT, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let old = fixture
        .store
        .resource_observer_snapshot(&devices.descriptor().host)
        .await
        .unwrap()
        .owner
        .unwrap()
        .0;
    let mut publication = fixture
        .store
        .subscribe_current_changes(
            ironloom_storage::postgres::changes::ChangeScope::ResourcePool(
                request.load.selection.devices[0].device_id.clone(),
            ),
        )
        .await
        .unwrap();
    reader.release.add_permits(1);
    tokio::time::timeout(WAIT, publication.next())
        .await
        .unwrap()
        .unwrap();
    let selected = request.load.selection.devices[0].clone();
    let mut identity = (*selected).clone();
    identity.reconciled = false;
    let changed=LocalResources::new(fixture.root.path().join("models"),vec![],vec![DeviceView{
        identity:DeviceIdentity::new(identity).unwrap(),address:NativeAddress::Cuda{uuid:"fixture-uuid".into()},
        resources:decode(json!({"device_id":selected.device_id,"total_bytes":"110","used_bytes":"0","external_used_bytes":"0","observed_at_ms":"1"})),
    }],vec![PoolPolicy{device_id:selected.device_id.clone(),headroom_bytes:Counter::new(1),concurrency:Counter::new(3),observation_max_age_ms:Counter::new(LONG_MAX_AGE_MS)}],Counter::new(120_000)).unwrap();
    let replacement_service = Arc::new(
        (*fixture.backend)
            .clone()
            .with_local_resources(Arc::new(changed)),
    );
    replacement_service
        .reconcile_resource_catalog(&fixture.session)
        .await
        .unwrap();
    let replacement_read = Arc::new(ScriptedRefreshRead::default());
    let replacement_devices = Arc::new(NativeDevices::new(
        devices.descriptor().host.clone(),
        Probe::Nvidia,
        replacement_read.clone(),
    ));
    let replacement = replacement_service
        .spawn_shared_resource_observer(replacement_devices, id("policy-replacement"))
        .await
        .unwrap();
    tokio::time::timeout(WAIT, replacement_read.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let current = fixture
        .store
        .resource_observer_snapshot(&devices.descriptor().host)
        .await
        .unwrap()
        .owner
        .unwrap()
        .0;
    assert!(current.fence > old.fence);
    assert_ne!(current.binding.configuration, old.binding.configuration);
    assert_eq!(
        reader.calls.load(Ordering::SeqCst),
        1,
        "configuration event ends old wait without starting/rebasing an external capture"
    );
    assert!(
        tokio::time::timeout(WAIT, original.shutdown())
            .await
            .unwrap()
            .is_err()
    );
    replacement_read.release.add_permits(1);
    tokio::time::timeout(WAIT, publication.next())
        .await
        .unwrap()
        .unwrap();
    replacement.shutdown().await.unwrap();
    drop(publication);
    drop(replacement_service);
    database.cleanup(fixture).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn shared_observer_failed_admission_without_competitor_returns_conflict_not_silent_wait() {
    use ironloom_models::devices::native::{NativeDevices, Probe};
    use ironloom_storage::postgres::changes::ChangeScope;
    const WAIT: Duration = Duration::from_secs(5);
    const BEYOND_ORIGINAL_TTL: Duration = Duration::from_secs(91);
    let (fixture, database) = fresh_fixture(120_000).await;
    let request = fixture.case("observer-admission-expiry", "4096").await;
    let reader = Arc::new(ScriptedRefreshRead::default());
    let devices = Arc::new(NativeDevices::new(
        request.load.selection.devices[0].host_id.clone(),
        Probe::Nvidia,
        reader.clone(),
    ));
    // Establish the real host head using the existing original claim/release ports.
    let prepared = fixture
        .backend
        .start_resource_observer(&devices, &id("prior-observer"))
        .await
        .unwrap();
    prepared.finish(&fixture.backend).await.unwrap();
    let before = fixture
        .store
        .resource_observer_snapshot(&devices.descriptor().host)
        .await
        .unwrap();
    let scope = serde_json::to_string(&ChangeScope::ResourceObserver(
        devices.descriptor().host.clone(),
    ))
    .unwrap();
    let mut held = database.pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *held)
        .await
        .unwrap();
    sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
        .bind(&scope)
        .fetch_one(&mut *held)
        .await
        .unwrap();
    let observer = fixture
        .backend
        .spawn_shared_resource_observer(devices.clone(), id("failed-admission"))
        .await
        .unwrap();
    tokio::time::timeout(WAIT,async {
        loop {
            let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)))").bind(blocker).fetch_one(&database.pool).await.unwrap();
            if blocked {break;}
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    // This is the existing production owner policy, not a shortened test-only lease.
    tokio::time::sleep(BEYOND_ORIGINAL_TTL).await;
    held.rollback().await.unwrap();
    assert!(
        matches!(
            tokio::time::timeout(WAIT, observer.shutdown())
                .await
                .unwrap(),
            Err(ServiceError::Conflict)
        ),
        "a rolled-back original admission has no future Claimed fact to await"
    );
    let after = fixture
        .store
        .resource_observer_snapshot(&devices.descriptor().host)
        .await
        .unwrap();
    assert_eq!(after.owner, before.owner);
    assert_eq!(
        after.cursor, before.cursor,
        "failed admission publishes no owner fact"
    );
    assert_eq!(
        reader.calls.load(Ordering::SeqCst),
        0,
        "ambiguous admission never authorizes a capture"
    );
    database.cleanup(fixture).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn failed_observer_acquisition_recovers_captured_competitor_expiry_without_another_fact() {
    use ironloom_models::devices::native::{NativeDevices, Probe};
    const WAIT: Duration = Duration::from_secs(5);
    const QUIET: Duration = Duration::from_millis(60);
    const COMPETITOR_TTL: Duration = Duration::from_millis(700);
    let (fixture, database) = fresh_fixture(120_000).await;
    let request = fixture.case("observer-competitor-expiry", "4096").await;
    let reader = Arc::new(ScriptedRefreshRead::default());
    let devices = Arc::new(NativeDevices::new(
        request.load.selection.devices[0].host_id.clone(),
        Probe::Nvidia,
        reader.clone(),
    ));
    let prior = fixture
        .backend
        .start_resource_observer(&devices, &id("prior-readonly-owner"))
        .await
        .unwrap();
    let mut competitor_binding = prior.claim().binding.clone();
    competitor_binding.instance = id("crashed-competing-process");
    prior.finish(&fixture.backend).await.unwrap();
    let options = sqlx::postgres::PgConnectOptions::clone(&database.pool.connect_options());
    let host = devices.descriptor().host.clone();
    // The current-thread runtime cannot poll the spawned observer until this test yields.
    // Commit the real competing claim on its own connection/runtime before that first poll,
    // AFTER the observer captured the released snapshot. No hooks or fabricated facts.
    let observer = fixture
        .backend
        .spawn_shared_resource_observer(devices.clone(), id("waiting-observer"))
        .await
        .unwrap();
    let competitor = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let pool = PgPoolOptions::new()
                    .max_connections(1)
                    .connect_with(options)
                    .await
                    .unwrap();
                let store = Store::from_pool(pool);
                let claim = store
                    .claim_resource_observer(&host, &competitor_binding, COMPETITOR_TTL)
                    .await
                    .unwrap();
                // Simulate the original process ending: no renewal, release or later host fact.
                store.close().await;
                claim
            })
    })
    .join()
    .unwrap();
    assert!(
        tokio::time::timeout(QUIET, reader.entered.acquire())
            .await
            .is_err(),
        "a proven live competitor authorizes no capture"
    );
    tokio::time::timeout(WAIT, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let recovered = fixture
        .store
        .resource_observer_snapshot(&devices.descriptor().host)
        .await
        .unwrap();
    let (claim, released) = recovered.owner.unwrap();
    assert!(!released);
    assert_eq!(claim.fence.get(), competitor.claim.fence.get() + 1);
    assert_eq!(claim.binding.instance, id("waiting-observer"));
    let facts = fixture
        .store
        .changes(
            &competitor.cursor,
            ironloom_storage::postgres::changes::CHANGE_PAGE_LIMIT,
        )
        .await
        .unwrap();
    let transitions = facts
        .iter()
        .map(|fact| {
            let ironloom_storage::postgres::changes::Change::ResourceObserverLease {
                claim: actual,
                transition,
            } = &fact.change
            else {
                panic!("unexpected host fact")
            };
            assert!(
                actual.same_owner(&claim),
                "no further competitor fact may wake recovery"
            );
            *transition
        })
        .collect::<Vec<_>>();
    assert_eq!(
        transitions,
        vec![
            ironloom_storage::postgres::changes::LeaseTransition::Claimed,
            ironloom_storage::postgres::changes::LeaseTransition::Renewed
        ],
        "only recovered acquisition and the common runner's original initial renewal follow the captured competitor fact"
    );
    assert_eq!(facts[0].cursor.sequence, competitor.cursor.sequence + 1);
    assert_eq!(facts.last().unwrap().cursor, recovered.cursor);
    let mut publication = fixture
        .store
        .subscribe_current_changes(
            ironloom_storage::postgres::changes::ChangeScope::ResourcePool(
                request.load.selection.devices[0].device_id.clone(),
            ),
        )
        .await
        .unwrap();
    reader.release.add_permits(1);
    tokio::time::timeout(WAIT, publication.next())
        .await
        .unwrap()
        .unwrap();
    fixture
        .backend
        .reserve_engine(&request, &requirements())
        .await
        .unwrap();
    observer.shutdown().await.unwrap();
    drop(publication);
    database.cleanup(fixture).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn initial_host_discovery_publishes_without_pool_policy_and_fences_late_results() {
    use ironloom_models::devices::native::{NativeDevices, Probe};
    use ironloom_storage::postgres::resource_observers::ObserverTarget;
    const WAIT: Duration = Duration::from_secs(5);
    let (fixture, database) = fresh_fixture_with_catalog(120_000, 2, 120_000, 0, false).await;
    let backend = Arc::new(
        FactoryBackend::new(
            fixture.store.clone(),
            database.auth.clone(),
            fixture.grants.clone(),
            BackendInfrastructure {
                node_id: fixture.node.clone(),
                providers: BTreeSet::new(),
                engines: vec![],
                devices: vec![],
                sandbox_available: false,
                projects_root: fixture.root.path().join("projects"),
            },
        )
        .await
        .unwrap(),
    );
    let reader = Arc::new(ScriptedRefreshRead::default());
    let devices = Arc::new(NativeDevices::new(
        HostId::new("host").unwrap(),
        Probe::Nvidia,
        reader.clone(),
    ));
    assert!(
        backend
            .discovered_resource_views(&devices)
            .await
            .unwrap()
            .is_none()
    );
    let owner = Arc::new(
        backend
            .start_resource_observer(&devices, &id("discovery-original"))
            .await
            .unwrap(),
    );
    assert_eq!(owner.claim().binding.target, ObserverTarget::Discovery);
    assert!(
        backend
            .start_resource_observer(&devices, &id("discovery-contender"))
            .await
            .is_err()
    );
    let capture = {
        let backend = backend.clone();
        let owner = owner.clone();
        let devices = devices.clone();
        tokio::spawn(async move {
            backend
                .discover_owned_resource_catalog(&owner, &devices)
                .await
        })
    };
    tokio::time::timeout(WAIT, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    fixture
        .store
        .release_resource_observer(owner.claim())
        .await
        .unwrap();
    let current = backend
        .start_resource_observer(&devices, &id("discovery-current"))
        .await
        .unwrap();
    reader.release.add_permits(1);
    assert!(
        capture.await.unwrap().is_err(),
        "late old capture cannot publish after turnover"
    );
    let mut tx = fixture.store.resource_observation().await.unwrap();
    assert!(
        tx.state().await.unwrap().is_none(),
        "rejected capture leaves catalog absent"
    );
    tx.commit().await.unwrap();
    assert!(
        backend
            .discovered_resource_views(&devices)
            .await
            .unwrap()
            .is_none()
    );
    drop(owner);
    let current = Arc::new(current);
    let mut publication = fixture
        .store
        .subscribe_current_changes(
            ironloom_storage::postgres::changes::ChangeScope::ResourceObserver(
                devices.descriptor().host.clone(),
            ),
        )
        .await
        .unwrap();
    let capture = {
        let backend = backend.clone();
        let owner = current.clone();
        let devices = devices.clone();
        tokio::spawn(async move {
            backend
                .discover_owned_resource_catalog(&owner, &devices)
                .await
        })
    };
    tokio::time::timeout(WAIT, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    reader.release.add_permits(1);
    capture.await.unwrap().unwrap();
    let event = tokio::time::timeout(WAIT, publication.next())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(event,
            ironloom_storage::postgres::changes::ChangeDelivery::Change(event)
                if matches!(event.change, ironloom_storage::postgres::changes::Change::StateChanged {})
        ),
        "committed initial metadata wakes the pre-registered host stream even before next is awaited"
    );
    let other_adapter = NativeDevices::new(
        devices.descriptor().host.clone(),
        Probe::Metal,
        reader.clone(),
    );
    assert!(
        backend
            .discovered_resource_views(&other_adapter)
            .await
            .unwrap()
            .is_none()
    );
    let views = backend
        .discovered_resource_views(&devices)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(
        views[0].resources.total_bytes,
        Some(Counter::new(SCRIPTED_REFRESH_TOTAL_BYTES))
    );
    let (_, catalog) = catalog_state(&fixture.store).await;
    assert_eq!(catalog["ledger"]["devices"].as_array().unwrap().len(), 1);
    for field in ["pools", "residents", "reservations"] {
        assert!(
            catalog["ledger"][field].as_array().unwrap().is_empty(),
            "discovery fabricates no {field}"
        );
    }
    let mut tx = fixture.store.resource_observation().await.unwrap();
    let pool = DeviceId::new(catalog["ledger"]["devices"][0]["pool_id"].as_str().unwrap()).unwrap();
    assert!(
        tx.resource_observer_current(&HostId::new("host").unwrap(), &pool)
            .await
            .is_err()
    );
    tx.commit().await.unwrap();
    Arc::try_unwrap(current)
        .ok()
        .unwrap()
        .finish(&backend)
        .await
        .unwrap();
    let observer = backend
        .spawn_shared_resource_observer(devices.clone(), id("discovery-once"))
        .await
        .unwrap();
    tokio::time::timeout(WAIT, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    reader.release.add_permits(1);
    tokio::time::timeout(WAIT, observer.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reader.calls.load(Ordering::SeqCst),
        3,
        "no default repeat cadence without pool policy"
    );
    assert!(
        fixture
            .store
            .resource_observer_snapshot(&HostId::new("host").unwrap())
            .await
            .unwrap()
            .owner
            .unwrap()
            .1
    );
    drop(publication);
    drop(backend);
    drop(devices);
    drop(reader);
    database.cleanup(fixture).await;
}

#[path = "resource_admission/pool_policy_configuration.rs"]
mod pool_policy_configuration;

#[path = "resource_admission/local_composition.rs"]
mod local_composition;

#[cfg(target_os = "linux")]
#[path = "resource_admission/engine_shutdown.rs"]
mod engine_shutdown;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "resource_admission/service_owner.rs"]
mod service_owner;
