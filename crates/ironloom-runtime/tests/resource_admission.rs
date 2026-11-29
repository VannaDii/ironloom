//! PostgreSQL-backed local resource scheduling with synthetic metadata and no engine execution.
use ironloom_core::*;
use ironloom_models::{
    devices::native::{DeviceView, NativeAddress},
    factory::*,
};
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome, Permission},
    live::{Authority, AuthorizationError, Relationship},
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
use serde_json::{Value, json};
use sqlx::{ConnectOptions, postgres::PgPoolOptions};
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Default)]
struct Grants {
    deny_human: AtomicBool,
    deny_worker: AtomicBool,
}
impl Authority for Grants {
    fn check(&self, request: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async move {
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
        Box::pin(async { Ok(()) })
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
            let admission = self
                .backend
                .engine_inference(&self.binding, &request, &self.resident)
                .await
                .map_err(|_| ironloom_models::providers::AdapterError::Unavailable)?;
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
            "models":[profile],"roles":[{"role_id":"product-manager","enabled":true,"model_profile_id":"local","reasoning_applicable":false,"reasoning_effort":null,"device_bindings":["gpu"],"instructions_id":"product-manager"}]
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
            .claim_next(
                &self.node,
                &id("shared-service-instance"),
                Duration::from_secs(120),
            )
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

#[tokio::test]
#[ignore = "requires disposable PostgreSQL via IRONLOOM_TEST_DATABASE_URL; synthetic metadata only"]
async fn public_claimed_role_admission_preserves_capacity_and_original_authority() {
    let options = sqlx::postgres::PgConnectOptions::from_str(
        &std::env::var("IRONLOOM_TEST_DATABASE_URL").unwrap(),
    )
    .unwrap()
    .disable_statement_logging();
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let database = format!(
        "ironloom_runtime_resource_{}",
        uuid::Uuid::new_v4().simple()
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {database}")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect_with(options.database(&database))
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
    let resources=LocalResources::new(models.clone(),vec![capabilities.clone()],vec![DeviceView {identity:DeviceIdentity::new(observed).unwrap(),address:NativeAddress::Cuda {uuid:"fixture-uuid".into()},resources:decode(json!({"device_id":device_id,"total_bytes":"110","used_bytes":"0","external_used_bytes":"0","observed_at_ms":timestamp.to_string()}))}],vec![PoolPolicy {device_id:device_id.clone(),headroom_bytes:Counter::new(0),concurrency:Counter::new(2),observation_max_age_ms:Counter::new(120_000)}],Counter::new(120_000)).unwrap();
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
    backend.configure(session.clone(),decode(json!({"command_id":"global-setup","project_id":null,"expected_revision":"1","changes":{"setup":{"lesson_handling":"project_only","delivery_confirmed":true,"publish_branch":false,"merge":false,"deploy":false},"source_accounts":[{"host":"huggingface","access":{"type":"anonymous"}}]}}))).await.unwrap();
    backend.reconcile_resource_catalog(&session).await.unwrap();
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
    drop(fixture);
    drop(auth);
    pool.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {database}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
