#![cfg(target_os = "linux")]
use ironloom_core::{InferenceId, validation::decode};
use ironloom_models::{
    engines::{
        llama::{LlamaDriver, REVISION},
        runtime::{Artifact, Driver},
    },
    factory::*,
    providers::AdapterError,
};
use ironloom_workers::factory::StreamKind;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{os::unix::fs::PermissionsExt, time::Duration};
const HOLD_COMPLETION: &str = "hold-completion";
/// The engine picks a free port and closes it before its helper opens it. A connection of another
/// test can take the port in between, so these tests run one at a time.
static ALONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
fn capabilities() -> EngineCapabilities {
    decode(&serde_json::to_vec(&json!({"engine":{"name":"llama.cpp","version":REVISION,"backend":"cpu","configuration_hash":"fixture"},"architectures":["llama"],"formats":["gguf"],"quantizations":["Q4_K_M"],"streaming":true,"tools":true,"draft_models":"unsupported","context_cache":"unsupported","batching":"unsupported","multi_gpu":"unsupported","accelerators":[]})).unwrap()).unwrap()
}
fn request() -> InferenceRequest {
    let corpus: Value =
        serde_json::from_str(include_str!("../../../fixtures/contracts/decode.json")).unwrap();
    let mut value = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "role-and-tool-roundtrip")
        .unwrap()["input"]
        .clone();
    value["selection"] = json!({"profile_id":"profile","provider":"fixture","billing":"local_estimate","model_id":"fixture","revision":"pinned","checkpoint_hash":"verified","engine":capabilities().engine,"devices":[{"device_id":"cpu","host_id":"host","hardware_key":"cpu","reconciled":true}]});
    value["engine_options"] = json!({"context_tokens":"512","concurrency":"1","accelerators":[]});
    value["messages"] = json!([{"role":"user","text":"hello","tool_calls":[]}]);
    value["tools"] = json!([]);
    decode(&serde_json::to_vec(&value).unwrap()).unwrap()
}
fn selected_file(root: &std::path::Path, path: &str) -> ModelFileMetadata {
    let bytes = std::fs::read(root.join(path)).unwrap();
    decode(&serde_json::to_vec(&json!({"path":path,"bytes":bytes.len().to_string(),"sha256":hex::encode(Sha256::digest(&bytes)),"checksum_provenance":"computed"})).unwrap()).unwrap()
}
fn fixture() -> (tempfile::TempDir, LlamaDriver, EngineLoadRequest, Artifact) {
    let root = tempfile::tempdir().unwrap();
    let script = include_bytes!("fixtures/llama_helper.py");
    let executable = root.path().join("scripted-helper");
    std::fs::write(&executable, script).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(root.path().join("fixture.gguf"), gguf(1)).unwrap();
    let inference = request();
    let load = EngineLoadRequest::new(EngineLoadRequestData {
        selection: inference.selection.clone(),
        options: inference.engine_options.clone().unwrap(),
    })
    .unwrap();
    let requirements = EngineRequirements::new(EngineRequirementsData {
        compatibility: Compatibility::Supported,
        reason: "scripted fixture only".into(),
        target_weight_bytes: None,
        draft_weight_bytes: None,
        cache_bytes: None,
        runtime_overhead_bytes: None,
        accelerator_bytes: None,
    })
    .unwrap();
    let artifact = Artifact {
        native_device: None,
        root: root.path().into(),
        weights: vec!["fixture.gguf".into()],
        selected_files: vec![selected_file(root.path(), "fixture.gguf")],
        tokenizer: None,
        template: None,
        requirements,
        tools: CapabilitySupport::Supported,
        reasoning_efforts: None,
    };
    let authority = std::sync::Arc::new(Authority {
        artifact: artifact.clone(),
        allowed: std::sync::atomic::AtomicBool::new(true),
    });
    let driver = LlamaDriver::new(
        executable,
        Sha256::digest(script).into(),
        capabilities(),
        authority,
    )
    .unwrap();
    (root, driver, load, artifact)
}
async fn setup() -> (
    tempfile::TempDir,
    std::sync::Arc<dyn ironloom_models::engines::runtime::Kernel>,
) {
    let (root, driver, load, artifact) = fixture();
    let kernel = driver
        .load(
            &load,
            artifact,
            ironloom_core::ResidentModelId::new("resident").unwrap(),
        )
        .await
        .unwrap();
    (root, kernel)
}
/// Reads a request to its end. A refused connection ends it at once and a time limit does not, so
/// a failure shows the time and what arrived.
async fn read_to_completion(
    output: &mut ironloom_models::providers::InferenceStream,
) -> Vec<ironloom_workers::factory::WorkerEvent> {
    let started = std::time::Instant::now();
    let mut events = Vec::new();
    while let Some(event) = output.recv().await {
        events.push(event);
    }
    assert!(
        events.iter().any(|e| e.kind == StreamKind::Completed),
        "not completed after {:?}: {events:?}",
        started.elapsed()
    );
    events
}
async fn read_to_text(output: &mut ironloom_models::providers::InferenceStream) {
    let started = std::time::Instant::now();
    let mut events = Vec::new();
    while let Some(event) = output.recv().await {
        if event.kind == StreamKind::TextDelta {
            return;
        }
        events.push(event);
    }
    panic!("no text after {:?}: {events:?}", started.elapsed());
}
#[tokio::test]
async fn owned_helper_streams_scripted_output_and_stops_only_its_own_process() {
    let _alone = ALONE.lock().await;
    let (_root, kernel) = setup().await;
    let mut output = kernel.stream(request()).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = output.recv().await {
        if event.kind == StreamKind::Completed {
            assert_eq!(
                kernel.state().await.unwrap().active,
                Some(vec![]),
                "completion cannot publish before the original active request is cleared"
            );
            let mut next = (*request()).clone();
            next.inference_id = InferenceId::new("immediate-reuse").unwrap();
            let mut reused = kernel
                .stream(InferenceRequest::new(next).unwrap())
                .await
                .unwrap();
            read_to_completion(&mut reused).await;
        }
        events.push(event);
    }
    assert!(
        events
            .iter()
            .any(|e| e.kind == StreamKind::TextDelta && e.text == "scripted"),
        "{events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == StreamKind::Completed)
            .count(),
        1
    );
    let state = kernel.state().await.unwrap();
    assert!(state.alive);
    assert_eq!(state.active.unwrap().len(), 0);
    assert!(state.last_used_at_ms.is_some());
    let mut value = serde_json::to_value(request()).unwrap();
    value["inference_id"] = "second".into();
    value["messages"][0]["text"] = "wait".into();
    let request: InferenceRequest = decode(&serde_json::to_vec(&value).unwrap()).unwrap();
    let mut output = kernel.stream(request.clone()).await.unwrap();
    read_to_text(&mut output).await;
    assert_eq!(
        kernel.cancel(InferenceId::new("unrelated").unwrap()).await,
        Err(AdapterError::Unavailable)
    );
    tokio::time::timeout(
        Duration::from_secs(5),
        kernel.cancel(request.inference_id.clone()),
    )
    .await
    .unwrap()
    .unwrap();
    let events = tokio::time::timeout(Duration::from_secs(5), async {
        let mut events = Vec::new();
        while let Some(event) = output.recv().await {
            events.push(event);
        }
        events
    })
    .await
    .unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == StreamKind::TerminationConfirmed)
    );
    assert!(!events.iter().any(|e| e.kind == StreamKind::Completed));
    let state = kernel.state().await.unwrap();
    assert!(!state.alive);
    assert!(state.active.unwrap().is_empty());
    kernel.stop().await.unwrap();
}

#[tokio::test]
async fn cancelling_startup_reaps_owned_helper_and_preserves_installation_files() {
    let _alone = ALONE.lock().await;
    let (root, driver, load, artifact) = fixture();
    std::fs::write(root.path().join("hold-startup"), b"scripted startup delay").unwrap();
    let task = tokio::spawn(async move {
        driver
            .load(
                &load,
                artifact,
                ironloom_core::ResidentModelId::new("resident").unwrap(),
            )
            .await
    });
    let pid = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(pid) = std::fs::read_to_string(root.path().join("helper.pid")) {
                break pid.parse::<u32>().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while std::path::Path::new(&format!("/proc/{pid}")).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(root.path().join("fixture.gguf").exists());
}

struct Authority {
    artifact: Artifact,
    allowed: std::sync::atomic::AtomicBool,
}
impl ironloom_models::engines::runtime::EngineAuthority for Authority {
    fn artifact<'a>(
        &'a self,
        _: &'a EngineLoadRequest,
    ) -> ironloom_core::BoxFuture<'a, Result<Artifact, AdapterError>> {
        Box::pin(async { Ok(self.artifact.clone()) })
    }
    fn load<'a>(
        &'a self,
        _: &'a EngineLoadRequest,
        _: &'a [ironloom_policy::factory::ResourceReservation],
    ) -> ironloom_core::BoxFuture<'a, Result<ironloom_core::ResidentModelId, AdapterError>> {
        Box::pin(async {
            if !self.allowed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(AdapterError::Unavailable);
            }
            Ok(ironloom_core::ResidentModelId::new("resident").unwrap())
        })
    }
    fn inference<'a>(
        &'a self,
        _: &'a InferenceRequest,
        _: &'a Residency,
    ) -> ironloom_core::BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async {
            if self.allowed.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(())
            } else {
                Err(AdapterError::Unavailable)
            }
        })
    }
    fn unload<'a>(
        &'a self,
        _: &'a Residency,
    ) -> ironloom_core::BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async { Ok(()) })
    }
    fn spawn_helper<'a>(
        &'a self,
        _: &'a EngineLoadRequest,
        resident: ironloom_core::ResidentModelId,
        launch: ironloom_models::engines::runtime::HelperLaunch,
    ) -> ironloom_core::BoxFuture<
        'a,
        Result<ironloom_models::engines::runtime::OwnedHelper, AdapterError>,
    > {
        Box::pin(async move {
            // Inert Linux service fixture. Production uses the runtime's approved native launcher;
            // this existing host utility installs the same kernel parent-death signal before exec.
            let setpriv = ["/usr/bin/setpriv", "/bin/setpriv"]
                .into_iter()
                .map(std::path::Path::new)
                .find(|path| path.is_file())
                .expect("fixture requires the installed util-linux setpriv utility");
            let mut command = tokio::process::Command::new(setpriv);
            command
                .args(["--pdeathsig", "KILL", "--"])
                .arg(launch.command.as_std().get_program())
                .args(launch.command.as_std().get_args())
                .env_clear()
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            command.current_dir(launch.command.as_std().get_current_dir().unwrap());
            for (key, value) in launch.command.as_std().get_envs() {
                if let Some(value) = value {
                    command.env(key, value);
                } else {
                    command.env_remove(key);
                }
            }
            let mut child = command.spawn().map_err(|_| AdapterError::Unavailable)?;
            let pid = child.id().ok_or(AdapterError::Unavailable)?;
            let process = ironloom_core::ActorId::new(uuid::Uuid::new_v4().to_string()).unwrap();
            let recorded = (|| {
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
                let start = stat
                    .rsplit_once(") ")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .nth(19)
                    .unwrap();
                let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
                use std::{io::Write, os::unix::fs::OpenOptionsExt};
                let mut record = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .mode(0o600)
                    .open(self.artifact.root.join("owned-process.json"))?;
                record.write_all(serde_json::to_vec(&json!({"process":process,"pid":pid,"start":start,"boot":boot,"resident":resident,"endpoint":launch.endpoint.as_str(),"credential_file":launch.credential_file,"state":"running"})).unwrap().as_slice())?;
                record.sync_all()
            })();
            if recorded.is_err() {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(AdapterError::Unavailable);
            }
            Ok(ironloom_models::engines::runtime::OwnedHelper {
                executable_pins: vec![],
                child,
                process_id: process,
            })
        })
    }
    fn helper_connection<'a>(
        &'a self,
        process: &'a ironloom_core::ActorId,
        local: std::net::SocketAddr,
        remote: std::net::SocketAddr,
    ) -> ironloom_core::BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            let record: Value = serde_json::from_slice(
                &std::fs::read(self.artifact.root.join("owned-process.json"))
                    .map_err(|_| AdapterError::Unavailable)?,
            )
            .map_err(|_| AdapterError::Unavailable)?;
            if record["process"] != process.as_str() {
                return Err(AdapterError::Unavailable);
            }
            let original = ironloom_workers::process::Identity {
                pid: record["pid"]
                    .as_u64()
                    .and_then(|pid| u32::try_from(pid).ok())
                    .ok_or(AdapterError::Unavailable)?,
                boot: ironloom_core::ActorId::new(
                    record["boot"]
                        .as_str()
                        .ok_or(AdapterError::Unavailable)?
                        .trim(),
                )
                .map_err(|_| AdapterError::Unavailable)?,
                start: ironloom_core::Counter::new(
                    record["start"]
                        .as_str()
                        .ok_or(AdapterError::Unavailable)?
                        .parse()
                        .map_err(|_| AdapterError::Unavailable)?,
                ),
            };
            ironloom_workers::process::verify_connection(&original, local, remote)
                .await
                .map_err(|_| {
                    // The engine does not pass the reason on, so a failed test shows it from here.
                    eprintln!("the helper's connection {local} to {remote} was refused");
                    AdapterError::Unavailable
                })
        })
    }
    fn helper_stopped(
        &self,
        process: ironloom_core::ActorId,
    ) -> ironloom_core::BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async move {
            let path = self.artifact.root.join("owned-process.json");
            let mut record: Value = serde_json::from_slice(
                &std::fs::read(&path).map_err(|_| AdapterError::Unavailable)?,
            )
            .map_err(|_| AdapterError::Unavailable)?;
            if record["process"] != process.as_str() {
                return Err(AdapterError::Unavailable);
            }
            record["state"] = "stopped".into();
            std::fs::write(path, serde_json::to_vec(&record).unwrap())
                .map_err(|_| AdapterError::Unavailable)
        })
    }
    fn resources(
        &self,
        _: EngineIdentity,
    ) -> ironloom_core::BoxFuture<'_, Result<Vec<DeviceResourceObservation>, AdapterError>> {
        Box::pin(async { Ok(vec![]) })
    }
}
fn reservation() -> ironloom_policy::factory::ResourceReservation {
    decode(br#"{"reservation_id":"reservation","authority_id":"authority","node_id":"node","device_id":"cpu","fence":"1","bytes":"1024","concurrency":"1","expires_at_ms":"100000"}"#).unwrap()
}
#[tokio::test]
async fn admitted_lifecycle_survives_caller_loss_reuses_residency_and_never_refreshes_lru_on_poll()
{
    let _alone = ALONE.lock().await;
    use ironloom_models::{
        engines::{Engine, runtime::LocalEngine},
        providers::Provider,
    };
    use std::sync::{Arc, atomic::Ordering};
    let (root, driver, load, artifact) = fixture();
    let authority = Arc::new(Authority {
        artifact,
        allowed: std::sync::atomic::AtomicBool::new(false),
    });
    let engine = Arc::new(LocalEngine::new(Arc::new(driver), authority.clone()));
    assert!(
        engine
            .load(load.clone(), vec![reservation()])
            .await
            .is_err()
    );
    assert!(!root.path().join("helper.pid").exists());
    authority.allowed.store(true, Ordering::SeqCst);
    std::fs::write(root.path().join("hold-startup"), b"hold").unwrap();
    let instance = engine.clone();
    let target = load.clone();
    let task = tokio::spawn(async move { instance.load(target, vec![reservation()]).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !root.path().join("helper.pid").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    let _ = task.await;
    std::fs::remove_file(root.path().join("hold-startup")).unwrap();
    let state = tokio::time::timeout(Duration::from_secs(3), engine.status())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.state, EngineState::Ready);
    let resident = state.residents.as_ref().unwrap()[0].clone();
    let before = resident.last_used_at_ms;
    let reused = engine.load(load, vec![reservation()]).await.unwrap();
    assert_eq!(reused.resident_id, resident.resident_id);
    assert_eq!(
        engine
            .observe(resident.resident_id.clone())
            .await
            .unwrap()
            .last_used_at_ms,
        before
    );
    let mut output = engine.stream(request()).await.unwrap();
    while output.recv().await.is_some() {}
    let used = engine
        .observe(resident.resident_id.clone())
        .await
        .unwrap()
        .last_used_at_ms;
    assert!(used >= before);
    assert_eq!(
        engine
            .observe(resident.resident_id.clone())
            .await
            .unwrap()
            .last_used_at_ms,
        used
    );
    assert!(
        engine
            .restart(ironloom_core::Counter::new(2))
            .await
            .is_err()
    );
    engine.unload(resident.resident_id.clone()).await.unwrap();
    let state = engine
        .restart(ironloom_core::Counter::new(1))
        .await
        .unwrap();
    assert_eq!(state.state, EngineState::Stopped);
    assert_eq!(state.generation.get(), 2);
}

struct SelectedAuthority {
    inner: std::sync::Arc<Authority>,
    selection: ModelSelection,
}
impl ironloom_models::engines::runtime::EngineAuthority for SelectedAuthority {
    fn artifact<'a>(
        &'a self,
        request: &'a EngineLoadRequest,
    ) -> ironloom_core::BoxFuture<'a, Result<Artifact, AdapterError>> {
        Box::pin(async move {
            if request.selection != self.selection {
                return Err(AdapterError::Interrupted);
            }
            ironloom_models::engines::runtime::EngineAuthority::artifact(
                self.inner.as_ref(),
                request,
            )
            .await
        })
    }
    fn load<'a>(
        &'a self,
        request: &'a EngineLoadRequest,
        reservations: &'a [ironloom_policy::factory::ResourceReservation],
    ) -> ironloom_core::BoxFuture<'a, Result<ironloom_core::ResidentModelId, AdapterError>> {
        Box::pin(async move {
            if request.selection != self.selection {
                return Err(AdapterError::Interrupted);
            }
            ironloom_models::engines::runtime::EngineAuthority::load(
                self.inner.as_ref(),
                request,
                reservations,
            )
            .await
        })
    }
    fn inference<'a>(
        &'a self,
        request: &'a InferenceRequest,
        resident: &'a Residency,
    ) -> ironloom_core::BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            if request.selection != self.selection {
                return Err(AdapterError::Interrupted);
            }
            ironloom_models::engines::runtime::EngineAuthority::inference(
                self.inner.as_ref(),
                request,
                resident,
            )
            .await
        })
    }
    fn unload<'a>(
        &'a self,
        resident: &'a Residency,
    ) -> ironloom_core::BoxFuture<'a, Result<(), AdapterError>> {
        ironloom_models::engines::runtime::EngineAuthority::unload(self.inner.as_ref(), resident)
    }
    fn spawn_helper<'a>(
        &'a self,
        request: &'a EngineLoadRequest,
        resident: ironloom_core::ResidentModelId,
        launch: ironloom_models::engines::runtime::HelperLaunch,
    ) -> ironloom_core::BoxFuture<
        'a,
        Result<ironloom_models::engines::runtime::OwnedHelper, AdapterError>,
    > {
        ironloom_models::engines::runtime::EngineAuthority::spawn_helper(
            self.inner.as_ref(),
            request,
            resident,
            launch,
        )
    }
    fn helper_connection<'a>(
        &'a self,
        process: &'a ironloom_core::ActorId,
        local: std::net::SocketAddr,
        remote: std::net::SocketAddr,
    ) -> ironloom_core::BoxFuture<'a, Result<(), AdapterError>> {
        ironloom_models::engines::runtime::EngineAuthority::helper_connection(
            self.inner.as_ref(),
            process,
            local,
            remote,
        )
    }
    fn helper_stopped(
        &self,
        process: ironloom_core::ActorId,
    ) -> ironloom_core::BoxFuture<'_, Result<(), AdapterError>> {
        ironloom_models::engines::runtime::EngineAuthority::helper_stopped(
            self.inner.as_ref(),
            process,
        )
    }
    fn resources(
        &self,
        engine: EngineIdentity,
    ) -> ironloom_core::BoxFuture<'_, Result<Vec<DeviceResourceObservation>, AdapterError>> {
        ironloom_models::engines::runtime::EngineAuthority::resources(self.inner.as_ref(), engine)
    }
}

#[tokio::test]
async fn authorized_provider_facades_reuse_one_owned_helper_without_changing_transport_or_active_request()
 {
    let _alone = ALONE.lock().await;
    use ironloom_models::{
        engines::{Engine, runtime::LocalEngine},
        providers::Provider,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let (root, driver, first_load, artifact) = fixture();
    let first_authority = Arc::new(Authority {
        artifact: artifact.clone(),
        allowed: AtomicBool::new(true),
    });
    let engine = LocalEngine::new(
        Arc::new(driver),
        Arc::new(SelectedAuthority {
            inner: first_authority.clone(),
            selection: first_load.selection.clone(),
        }),
    );
    let first_resident = engine
        .load(first_load.clone(), vec![reservation()])
        .await
        .unwrap();
    let original_helper = std::fs::read(root.path().join("owned-process.json")).unwrap();
    let mut second_selection = (*first_load.selection).clone();
    second_selection.provider = ironloom_core::ActorId::new("another-local-provider").unwrap();
    second_selection.profile_id =
        ironloom_core::ModelProfileId::new("another-local-profile").unwrap();
    let second_selection = ModelSelection::new(second_selection).unwrap();
    let second_authority = Arc::new(Authority {
        artifact,
        allowed: AtomicBool::new(true),
    });
    let second = engine.with_authority(Arc::new(SelectedAuthority {
        inner: second_authority.clone(),
        selection: second_selection.clone(),
    }));
    let second_load = EngineLoadRequest::new(EngineLoadRequestData {
        selection: second_selection.clone(),
        options: first_load.options.clone(),
    })
    .unwrap();
    assert_eq!(
        second
            .load(second_load, vec![reservation()])
            .await
            .unwrap()
            .resident_id,
        first_resident.resident_id
    );
    std::fs::write(root.path().join(HOLD_COMPLETION), b"hold").unwrap();
    let mut first_output = engine.stream(request()).await.unwrap();
    read_to_text(&mut first_output).await;
    let mut second_request = (*request()).clone();
    second_request.inference_id = InferenceId::new("other-provider-request").unwrap();
    second_request.selection = second_selection;
    let second_request = InferenceRequest::new(second_request).unwrap();
    assert!(second.stream(second_request.clone()).await.is_err());
    assert!(
        second
            .cancel(second_request.inference_id.clone())
            .await
            .is_err(),
        "a rejected second request cannot cancel the first active request"
    );
    assert_eq!(
        engine
            .owned_execution(&first_resident.resident_id)
            .await
            .unwrap()
            .active,
        Some(vec![request().inference_id.clone()])
    );
    assert!(
        engine.stream(second_request.clone()).await.is_err(),
        "another facade cannot borrow the original provider authority"
    );
    std::fs::remove_file(root.path().join(HOLD_COMPLETION)).unwrap();
    while first_output.recv().await.is_some() {}
    first_authority.allowed.store(false, Ordering::SeqCst);
    let mut output = second.stream(second_request.clone()).await.unwrap();
    for event in read_to_completion(&mut output).await {
        assert_eq!(
            event.inference_id.as_ref(),
            Some(&second_request.inference_id)
        );
    }
    assert!(engine.stream(request()).await.is_err());
    assert_eq!(
        std::fs::read(root.path().join("owned-process.json")).unwrap(),
        original_helper,
        "same original helper generation, identity, endpoint and key path must be retained"
    );
    second
        .unload(first_resident.resident_id.clone())
        .await
        .unwrap();
}

fn gguf(shards: u16) -> Vec<u8> {
    let mut bytes = b"GGUF".to_vec();
    bytes.extend(3u32.to_le_bytes());
    bytes.extend(0u64.to_le_bytes());
    bytes.extend(1u64.to_le_bytes());
    let key = b"split.count";
    bytes.extend((key.len() as u64).to_le_bytes());
    bytes.extend(key);
    bytes.extend(2u32.to_le_bytes());
    bytes.extend(shards.to_le_bytes());
    bytes
}
#[tokio::test]
async fn implicit_gguf_sibling_shards_are_rejected_before_any_helper_process() {
    let _alone = ALONE.lock().await;
    let (root, driver, load, artifact) = fixture();
    std::fs::write(root.path().join("fixture.gguf"), gguf(2)).unwrap();
    assert!(matches!(
        driver
            .load(
                &load,
                artifact,
                ironloom_core::ResidentModelId::new("resident").unwrap()
            )
            .await,
        Err(AdapterError::Unsupported)
    ));
    assert!(!root.path().join("helper.pid").exists());
    std::fs::write(root.path().join("fixture.gguf"), gguf(0)).unwrap();
    let (_, _, _, mut artifact) = fixture();
    artifact.root = root.path().into();
    assert!(
        driver
            .load(
                &load,
                artifact,
                ironloom_core::ResidentModelId::new("resident").unwrap()
            )
            .await
            .is_err()
    );
    assert!(!root.path().join("helper.pid").exists());
}

#[test]
fn fixture_parent_service() {
    let Ok(path) = std::env::var("IRONLOOM_FIXTURE_PARENT_ROOT") else {
        return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let (_unused, _, request, mut artifact) = fixture();
        artifact.root = path.clone().into();
        let authority = std::sync::Arc::new(Authority {
            artifact: artifact.clone(),
            allowed: std::sync::atomic::AtomicBool::new(true),
        });
        let script = include_bytes!("fixtures/llama_helper.py");
        let driver = LlamaDriver::new(
            std::path::Path::new(&path).join("scripted-helper"),
            Sha256::digest(script).into(),
            capabilities(),
            authority,
        )
        .unwrap();
        let _kernel = driver
            .load(
                &request,
                artifact,
                ironloom_core::ResidentModelId::new("resident").unwrap(),
            )
            .await
            .unwrap();
        std::fs::write(
            std::path::Path::new(&path).join("parent-ready"),
            b"registered",
        )
        .unwrap();
        std::future::pending::<()>().await;
    });
}

#[tokio::test]
async fn killed_service_leaves_durable_identity_and_parent_death_stops_only_its_helper() {
    let _alone = ALONE.lock().await;
    let (root, _, _, _) = fixture();
    let sleep = ["/usr/bin/sleep", "/bin/sleep"]
        .into_iter()
        .map(std::path::Path::new)
        .find(|path| path.is_file())
        .expect("fixture requires the installed sleep utility");
    let mut unrelated = tokio::process::Command::new(sleep)
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut parent = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "fixture_parent_service", "--nocapture"])
        .env("IRONLOOM_FIXTURE_PARENT_ROOT", root.path())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !root.path().join("parent-ready").exists() {
            assert!(parent.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let record: Value =
        serde_json::from_slice(&std::fs::read(root.path().join("owned-process.json")).unwrap())
            .unwrap();
    assert_eq!(record["resident"], "resident");
    assert_eq!(record["state"], "running");
    assert!(!record["boot"].as_str().unwrap().trim().is_empty());
    assert!(!record["start"].as_str().unwrap().is_empty());
    let pid = record["pid"].as_u64().unwrap();
    parent.kill().await.unwrap();
    parent.wait().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"));
            if state.is_err() || state.unwrap().rsplit_once(") ").unwrap().1.starts_with('Z') {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // A service crash does not run the stopped callback. Durable recovery must reconcile this
    // exact boot/start identity; it must not infer free reservations solely from parent death.
    let remaining: Value =
        serde_json::from_slice(&std::fs::read(root.path().join("owned-process.json")).unwrap())
            .unwrap();
    assert_eq!(remaining, record);
    assert!(unrelated.try_wait().unwrap().is_none());
    unrelated.kill().await.unwrap();
    unrelated.wait().await.unwrap();
    let owned_key = std::path::Path::new(record["credential_file"].as_str().unwrap());
    assert!(owned_key.exists());
    // Disposable restart recovery removes only the exact protected path recorded by this fixture.
    std::fs::remove_file(owned_key).unwrap();
    assert!(root.path().join("scripted-helper").exists());
}

#[tokio::test]
async fn failed_stop_persistence_keeps_ownership_uncertain_until_reconciled() {
    let _alone = ALONE.lock().await;
    let (root, kernel) = setup().await;
    let path = root.path().join("owned-process.json");
    let record = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(kernel.stop().await.is_err());
    assert!(kernel.state().await.is_err());
    std::fs::write(&path, record).unwrap();
    kernel.stop().await.unwrap();
    assert!(!kernel.state().await.unwrap().alive);
    let confirmed: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(confirmed["state"], "stopped");
}

#[tokio::test]
async fn explicit_cuda_placement_masks_exact_uuid_in_inert_helper_and_rejects_missing_binding() {
    let _alone = ALONE.lock().await;
    use ironloom_models::{devices::native::NativeAddress, engines::runtime::NativePlacement};
    let (root, _, mut load, mut artifact) = fixture();
    let mut caps = capabilities();
    let mut value = serde_json::to_value(&caps).unwrap();
    value["engine"]["backend"] = "cuda".into();
    caps = decode(&serde_json::to_vec(&value).unwrap()).unwrap();
    let mut value = serde_json::to_value(&load).unwrap();
    value["selection"]["engine"] = serde_json::to_value(&caps.engine).unwrap();
    value["selection"]["devices"][0] = json!({"device_id":"canonical-gpu","host_id":"host","hardware_key":"physical-gpu","reconciled":true});
    load = decode(&serde_json::to_vec(&value).unwrap()).unwrap();
    let uuid = "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    std::fs::write(root.path().join("expected-cuda-uuid"), uuid).unwrap();
    let authority = std::sync::Arc::new(Authority {
        artifact: artifact.clone(),
        allowed: std::sync::atomic::AtomicBool::new(true),
    });
    let driver = LlamaDriver::new(
        root.path().join("scripted-helper"),
        Sha256::digest(include_bytes!("fixtures/llama_helper.py")).into(),
        caps,
        authority,
    )
    .unwrap();
    let resident = ironloom_core::ResidentModelId::new("resident").unwrap();
    assert!(matches!(
        driver.load(&load, artifact.clone(), resident.clone()).await,
        Err(AdapterError::Unsupported)
    ));
    assert!(!root.path().join("helper.pid").exists());
    artifact.native_device = Some(NativePlacement {
        device: request().selection.devices[0].clone(),
        address: NativeAddress::Cuda { uuid: uuid.into() },
    });
    assert!(matches!(
        driver.load(&load, artifact.clone(), resident.clone()).await,
        Err(AdapterError::Unsupported)
    ));
    assert!(!root.path().join("helper.pid").exists());
    artifact.native_device.as_mut().unwrap().device = load.selection.devices[0].clone();
    let kernel = driver.load(&load, artifact, resident).await.unwrap();
    assert!(kernel.state().await.unwrap().alive);
    kernel.stop().await.unwrap();
    assert!(!kernel.state().await.unwrap().alive);
}

#[tokio::test]
async fn selected_effort_requires_known_matching_facts_before_helper_side_effects() {
    let _alone = ALONE.lock().await;
    let (root, driver, load, artifact) = fixture();
    let mut changed = (*load).clone();
    let mut selection = (*changed.selection).clone();
    selection.reasoning_effort = Some(ironloom_core::ActorId::new("high").unwrap());
    changed.selection = ModelSelection::new(selection).unwrap();
    let load = EngineLoadRequest::new(changed).unwrap();
    for efforts in [Some(vec![]), Some(vec!["low".into()])] {
        let mut rejected = artifact.clone();
        rejected.reasoning_efforts = efforts;
        // A nonexistent root would fail later with Unavailable; Unsupported proves
        // selection is rejected before filesystem reads or owned helper startup.
        rejected.root = root.path().join("missing-installation");
        assert!(matches!(
            driver
                .load(
                    &load,
                    rejected,
                    ironloom_core::ResidentModelId::new("resident").unwrap()
                )
                .await,
            Err(AdapterError::Unsupported)
        ));
    }
}

fn props(default: &str, tool_use: Option<&str>) -> Value {
    let mut props = json!({"chat_template":default,"chat_template_caps":{"supports_tools":true,"supports_tool_calls":true,"supports_reasoning_effort":true,"reasoning_effort_levels":["high"],"reasoning_effort_rejected":["low"]}});
    if let Some(source) = tool_use {
        props["chat_template_tool_use"] = json!(source);
    }
    props
}
fn template_fixture(
    default: &str,
    tool_use: Option<&str>,
    explicit: Option<&str>,
) -> (tempfile::TempDir, LlamaDriver, EngineLoadRequest, Artifact) {
    let (root, _driver, load, mut artifact) = fixture();
    let mut bytes = gguf(1);
    bytes[16..24].copy_from_slice(&(2u64 + u64::from(tool_use.is_some())).to_le_bytes());
    for (key, source) in [
        ("tokenizer.chat_template", Some(default)),
        ("tokenizer.chat_template.tool_use", tool_use),
    ] {
        if let Some(source) = source {
            bytes.extend((key.len() as u64).to_le_bytes());
            bytes.extend(key.as_bytes());
            bytes.extend(8u32.to_le_bytes());
            bytes.extend((source.len() as u64).to_le_bytes());
            bytes.extend(source.as_bytes());
        }
    }
    std::fs::write(root.path().join("fixture.gguf"), bytes).unwrap();
    artifact.selected_files = vec![selected_file(root.path(), "fixture.gguf")];
    artifact.tools = CapabilitySupport::Unknown;
    artifact.reasoning_efforts = None;
    if let Some(source) = explicit {
        std::fs::write(root.path().join("selected.jinja"), source).unwrap();
        artifact.template = Some("selected.jinja".into());
        artifact
            .selected_files
            .push(selected_file(root.path(), "selected.jinja"));
    }
    let script = include_bytes!("fixtures/llama_helper.py");
    let driver = LlamaDriver::new(
        root.path().join("scripted-helper"),
        Sha256::digest(script).into(),
        capabilities(),
        std::sync::Arc::new(Authority {
            artifact: artifact.clone(),
            allowed: std::sync::atomic::AtomicBool::new(true),
        }),
    )
    .unwrap();
    (root, driver, load, artifact)
}
fn inference(effort: Option<&str>, tools: bool) -> InferenceRequest {
    let mut input = serde_json::to_value(request()).unwrap();
    input["selection"]["reasoning_effort"] = json!(effort);
    if tools {
        input["tools"] = json!([{"name":"scripted_tool","description":"Synthetic schema only","input_schema":{"type":"object","properties":{}}}]);
    }
    decode(&serde_json::to_vec(&input).unwrap()).unwrap()
}
async fn scripted_completion(
    kernel: &std::sync::Arc<dyn ironloom_models::engines::runtime::Kernel>,
    request: InferenceRequest,
) {
    read_to_completion(&mut kernel.stream(request).await.unwrap()).await;
}

#[tokio::test]
async fn owned_props_bind_verified_default_and_explicit_template_before_effort_generation() {
    let _alone = ALONE.lock().await;
    for explicit in [None, Some(" explicit override\r\n{{ messages }} café ")] {
        let default = " default GGUF template\n{{ messages }} ";
        let (root, driver, mut load, artifact) = template_fixture(
            default,
            explicit.map(|_| "unselected embedded tool source"),
            explicit,
        );
        // An explicit override suppresses the model's named tool_use source upstream.
        let response = if let Some(source) = explicit {
            props(source, None)
        } else {
            props(default, None)
        };
        std::fs::write(
            root.path().join("helper-props.json"),
            serde_json::to_vec(&response).unwrap(),
        )
        .unwrap();
        std::fs::write(root.path().join("expected-effort"), "high").unwrap();
        let request = inference(Some("high"), false);
        let mut changed = (*load).clone();
        changed.selection = request.selection.clone();
        load = EngineLoadRequest::new(changed).unwrap();
        let kernel = driver
            .load(
                &load,
                artifact,
                ironloom_core::ResidentModelId::new("resident").unwrap(),
            )
            .await
            .unwrap();
        let record: Value =
            serde_json::from_slice(&std::fs::read(root.path().join("owned-process.json")).unwrap())
                .unwrap();
        assert_eq!(record["resident"], "resident");
        assert_eq!(
            record["pid"].as_u64().unwrap().to_string(),
            std::fs::read_to_string(root.path().join("helper.pid")).unwrap()
        );
        let endpoint = url::Url::parse(record["endpoint"].as_str().unwrap())
            .unwrap()
            .join("../props")
            .unwrap();
        assert_eq!(
            reqwest::get(endpoint).await.unwrap().status(),
            reqwest::StatusCode::FORBIDDEN
        );
        scripted_completion(&kernel, request).await;
        assert!(root.path().join("generation-requested").exists());
        kernel.stop().await.unwrap();
    }
}

#[tokio::test]
async fn distinct_tool_variant_never_authorizes_default_effort_but_exact_tool_source_does() {
    let _alone = ALONE.lock().await;
    let default = "default without aggregate tool facts";
    let tools = "exact named tool source";
    let (root, driver, load, artifact) = template_fixture(default, Some(tools), None);
    std::fs::write(
        root.path().join("helper-props.json"),
        serde_json::to_vec(&props(default, Some(tools))).unwrap(),
    )
    .unwrap();
    let kernel = driver
        .load(
            &load,
            artifact,
            ironloom_core::ResidentModelId::new("resident").unwrap(),
        )
        .await
        .unwrap();
    assert!(matches!(
        kernel.stream(inference(Some("high"), false)).await,
        Err(AdapterError::Unsupported)
    ));
    assert!(!root.path().join("generation-requested").exists());
    std::fs::write(root.path().join("expected-tools"), []).unwrap();
    std::fs::write(root.path().join("expected-effort"), "high").unwrap();
    scripted_completion(&kernel, inference(Some("high"), true)).await;
    assert!(root.path().join("generation-requested").exists());
    kernel.stop().await.unwrap();
}

#[tokio::test]
async fn missing_malformed_failed_or_mismatched_props_cannot_authorize_generation_controls() {
    let _alone = ALONE.lock().await;
    let source = "verified exact default source";
    let mut malformed = props(source, None);
    malformed["chat_template_caps"]["supports_tools"] = json!("not a boolean");
    let mut failed = props(source, None);
    failed["chat_template_caps"]["reasoning_effort_levels"] = json!([]);
    failed["chat_template_caps"]["reasoning_effort_rejected"] = json!([]);
    let mut known_none = props(source, None);
    known_none["chat_template_caps"]["supports_reasoning_effort"] = json!(false);
    known_none["chat_template_caps"]["reasoning_effort_levels"] = json!([]);
    known_none["chat_template_caps"]["reasoning_effort_rejected"] = json!([]);
    let mut wrong_effort = props(source, None);
    wrong_effort["chat_template_caps"]["reasoning_effort_levels"] = json!(["low"]);
    wrong_effort["chat_template_caps"]["reasoning_effort_rejected"] = json!([]);
    let mut oversized = props(source, None);
    // Larger than the owned producer's 4 MiB metadata response bound.
    oversized["fixture_padding"] = json!("x".repeat(4 * 1024 * 1024));
    for response in [
        json!({}),
        oversized,
        malformed,
        failed,
        known_none,
        props("foreign effective template", None),
        wrong_effort,
    ] {
        let (root, driver, load, artifact) = template_fixture(source, None, None);
        std::fs::write(
            root.path().join("helper-props.json"),
            serde_json::to_vec(&response).unwrap(),
        )
        .unwrap();
        let kernel = driver
            .load(
                &load,
                artifact,
                ironloom_core::ResidentModelId::new("resident").unwrap(),
            )
            .await
            .unwrap();
        assert!(matches!(
            kernel.stream(inference(Some("high"), false)).await,
            Err(AdapterError::Unsupported)
        ));
        if response.get("fixture_padding").is_some()
            || response["chat_template_caps"]["supports_tools"].as_bool() != Some(true)
            || response["chat_template"] != source
        {
            assert!(matches!(
                kernel.stream(inference(None, true)).await,
                Err(AdapterError::Unsupported)
            ));
        }
        assert!(!root.path().join("generation-requested").exists());
        if response["chat_template_caps"]["supports_reasoning_effort"] == true
            && response["chat_template_caps"]["reasoning_effort_levels"] == json!([])
        {
            // Failed effort analysis does not erase independently valid tool facts.
            std::fs::write(root.path().join("expected-tools"), []).unwrap();
            scripted_completion(&kernel, inference(None, true)).await;
            assert!(root.path().join("generation-requested").exists());
        }
        kernel.stop().await.unwrap();
    }
}

#[tokio::test]
async fn captured_full_engine_mismatch_never_starts_or_attaches_a_helper() {
    let _alone = ALONE.lock().await;
    let (root, driver, load, artifact) = template_fixture("verified source", None, None);
    let mut changed = (*load).clone();
    let mut selection = (*changed.selection).clone();
    let mut engine = (*selection.engine.clone().unwrap()).clone();
    engine.configuration_hash = ironloom_core::ActorId::new("foreign-configuration").unwrap();
    selection.engine = Some(EngineIdentity::new(engine).unwrap());
    changed.selection = ModelSelection::new(selection).unwrap();
    assert!(matches!(
        driver
            .load(
                &EngineLoadRequest::new(changed).unwrap(),
                artifact,
                ironloom_core::ResidentModelId::new("resident").unwrap()
            )
            .await,
        Err(AdapterError::Unsupported)
    ));
    assert!(!root.path().join("helper.pid").exists());
    assert!(!root.path().join("generation-requested").exists());
}

async fn wait_fixture_file(root: &std::path::Path, name: &str) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !root.join(name).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
fn foreign_listener(root: &std::path::Path) -> tokio::net::TcpListener {
    let record: Value =
        serde_json::from_slice(&std::fs::read(root.join("owned-process.json")).unwrap()).unwrap();
    let endpoint = url::Url::parse(record["endpoint"].as_str().unwrap()).unwrap();
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket
        .bind((std::net::Ipv4Addr::LOCALHOST, endpoint.port().unwrap()).into())
        .unwrap();
    socket.listen(8).unwrap()
}
async fn foreign_connection_bytes(listener: tokio::net::TcpListener) -> Vec<u8> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut connection, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            assert!(bytes.len() < 1024);
            bytes.push(connection.read_u8().await.unwrap());
        }
        // A foreign server can successfully answer health but still cannot pass original proof.
        connection
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        let mut extra = Vec::new();
        connection.take(1024).read_to_end(&mut extra).await.unwrap();
        assert!(
            extra.is_empty(),
            "foreign peer received traffic after its public HEAD"
        );
        bytes
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn live_unbound_helper_sends_only_public_head_to_a_foreign_listener() {
    let _alone = ALONE.lock().await;
    let (root, driver, load, artifact) = fixture();
    std::fs::write(root.path().join("hold-startup"), []).unwrap();
    std::fs::write(root.path().join("startup-mode"), "early").unwrap();
    let task = tokio::spawn(async move {
        driver
            .load(
                &load,
                artifact,
                ironloom_core::ResidentModelId::new("resident").unwrap(),
            )
            .await
    });
    wait_fixture_file(root.path(), "helper.pid").await;
    let listener = foreign_listener(root.path());
    std::fs::remove_file(root.path().join("hold-startup")).unwrap();
    // The original captured child is still alive, but has never bound its endpoint.
    let pid = std::fs::read_to_string(root.path().join("helper.pid")).unwrap();
    assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
    let bytes = foreign_connection_bytes(listener).await;
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while std::path::Path::new(&format!("/proc/{pid}")).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        bytes == b"HEAD /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n",
        "foreign listener received data beyond the fixed public handshake"
    );
    assert!(!root.path().join("generation-requested").exists());
}

#[tokio::test]
async fn reconnect_sends_only_public_head_to_a_replacement_listener_while_helper_lives() {
    let _alone = ALONE.lock().await;
    let source = "exact verified source before endpoint replacement";
    let (root, driver, load, artifact) = template_fixture(source, None, None);
    std::fs::write(
        root.path().join("helper-props.json"),
        serde_json::to_vec(&props(source, None)).unwrap(),
    )
    .unwrap();
    let kernel = driver
        .load(
            &load,
            artifact,
            ironloom_core::ResidentModelId::new("resident").unwrap(),
        )
        .await
        .unwrap();
    std::fs::write(root.path().join("close-listener"), []).unwrap();
    wait_fixture_file(root.path(), "listener-closed").await;
    assert!(kernel.state().await.unwrap().alive);
    let listener = foreign_listener(root.path());
    let observation = tokio::spawn(foreign_connection_bytes(listener));
    // HTTP/1.0 fixture responses close their connections: this must reconnect, not borrow a pool.
    let mut output = kernel.stream(inference(Some("high"), false)).await.unwrap();
    let bytes = observation.await.unwrap();
    let completed = tokio::time::timeout(Duration::from_secs(5), async {
        let mut completed = false;
        while let Some(event) = output.recv().await {
            completed |= event.kind == StreamKind::Completed;
        }
        completed
    })
    .await
    .unwrap();
    kernel.stop().await.unwrap();
    assert!(
        bytes == b"HEAD /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n",
        "replacement listener received data beyond the fixed public handshake"
    );
    assert!(!completed);
    assert!(!root.path().join("generation-requested").exists());
}

#[tokio::test]
async fn original_output_hint_confirms_once_and_failed_confirmation_never_retries() {
    let _alone = ALONE.lock().await;
    for (mode, success) in [("duplicate", true), ("fail-confirmation", false)] {
        let (root, driver, load, artifact) = fixture();
        std::fs::write(root.path().join("startup-mode"), mode).unwrap();
        let result = driver
            .load(
                &load,
                artifact,
                ironloom_core::ResidentModelId::new("resident").unwrap(),
            )
            .await;
        assert_eq!(result.is_ok(), success, "{mode}");
        assert_eq!(
            std::fs::read_to_string(root.path().join("metadata-requests")).unwrap(),
            "models\n"
        );
        if let Ok(kernel) = result {
            kernel.stop().await.unwrap();
        }
        assert!(!root.path().join("generation-requested").exists());
    }
}

#[tokio::test]
async fn original_output_exit_eof_malformed_or_oversize_never_queries_metadata() {
    let _alone = ALONE.lock().await;
    for mode in ["exit", "stdout-eof", "malformed", "oversized"] {
        let (root, driver, load, artifact) = fixture();
        std::fs::write(root.path().join("startup-mode"), mode).unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_secs(3),
                driver.load(
                    &load,
                    artifact,
                    ironloom_core::ResidentModelId::new("resident").unwrap()
                )
            )
            .await
            .unwrap()
            .is_err(),
            "{mode}"
        );
        assert!(!root.path().join("metadata-requests").exists(), "{mode}");
        let record: Value =
            serde_json::from_slice(&std::fs::read(root.path().join("owned-process.json")).unwrap())
                .unwrap();
        assert!(
            !std::path::Path::new(&format!("/proc/{}", record["pid"])).exists(),
            "{mode}"
        );
        assert_eq!(record["state"], "stopped", "{mode}");
    }
}

#[tokio::test]
async fn absent_original_hint_never_queries_and_caller_loss_reaps_and_drains() {
    let _alone = ALONE.lock().await;
    let (root, driver, load, artifact) = fixture();
    std::fs::write(root.path().join("startup-mode"), "no-hint").unwrap();
    let task = tokio::spawn(async move {
        driver
            .load(
                &load,
                artifact,
                ironloom_core::ResidentModelId::new("resident").unwrap(),
            )
            .await
    });
    wait_fixture_file(root.path(), "listener-ready").await;
    assert!(!root.path().join("metadata-requests").exists());
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let record: Value = serde_json::from_slice(
                &std::fs::read(root.path().join("owned-process.json")).unwrap(),
            )
            .unwrap();
            if record["state"] == "stopped" {
                assert!(!std::path::Path::new(&format!("/proc/{}", record["pid"])).exists());
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!root.path().join("metadata-requests").exists());
}
