//! Scripted lifecycle reuse and captured authority isolation; no engine or model is loaded.
use ironloom_core::{ActorId, BoxFuture, InferenceId, ResidentModelId, validation::decode};
use ironloom_models::{
    engines::{Engine, runtime::*},
    factory::*,
    providers::{AdapterError, InferenceStream, Provider},
};
use ironloom_policy::factory::ResourceReservation;
use ironloom_workers::factory::{StreamKind, WorkerEvent, WorkerEventData};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

fn capabilities() -> EngineCapabilities {
    decode(&serde_json::to_vec(&json!({"engine":{"name":"scripted","version":"pinned","backend":"cpu","configuration_hash":"configured"},"architectures":[],"formats":[],"quantizations":[],"streaming":true,"tools":true,"draft_models":"unsupported","context_cache":"unsupported","batching":"unsupported","multi_gpu":"unsupported","accelerators":[]})).unwrap()).unwrap()
}
fn request(name: &str) -> InferenceRequest {
    let corpus: Value =
        serde_json::from_str(include_str!("../../../fixtures/contracts/decode.json")).unwrap();
    let mut value = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "role-and-tool-roundtrip")
        .unwrap()["input"]
        .clone();
    value["inference_id"] = name.into();
    value["worker_id"] = format!("worker-{name}").into();
    value["assignment_id"] = format!("assignment-{name}").into();
    value["selection"] = json!({"profile_id":name,"provider":"scripted","billing":"local_estimate","model_id":"shared","revision":"pinned","checkpoint_hash":"verified","engine":capabilities().engine,"devices":[{"device_id":"cpu","host_id":"host","hardware_key":"cpu","reconciled":true}]});
    value["engine_options"] = json!({"context_tokens":"512","concurrency":"1","accelerators":[]});
    value["messages"] = json!([{"role":"user","text":name,"tool_calls":[]}]);
    decode(&serde_json::to_vec(&value).unwrap()).unwrap()
}
fn load(request: &InferenceRequest) -> EngineLoadRequest {
    EngineLoadRequest::new(EngineLoadRequestData {
        selection: request.selection.clone(),
        options: request.engine_options.clone().unwrap(),
    })
    .unwrap()
}
fn reservations() -> Vec<ResourceReservation> {
    vec![decode(&serde_json::to_vec(&json!({"reservation_id":"reservation","authority_id":"authority","node_id":"node","device_id":"cpu","fence":"1","bytes":"100","concurrency":"1","expires_at_ms":"1"})).unwrap()).unwrap()]
}
struct Authority {
    expected: InferenceRequest,
    allowed: AtomicBool,
    checks: AtomicUsize,
}
impl Authority {
    fn new(expected: InferenceRequest) -> Self {
        Self {
            expected,
            allowed: AtomicBool::new(true),
            checks: AtomicUsize::new(0),
        }
    }
}
impl EngineAuthority for Authority {
    fn artifact<'a>(
        &'a self,
        _: &'a EngineLoadRequest,
    ) -> BoxFuture<'a, Result<Artifact, AdapterError>> {
        Box::pin(async {
            Ok(Artifact {
                root: "/scripted-no-io".into(),
                native_device: None,
                weights: vec!["weight".into()],
                selected_files: vec![],
                tokenizer: None,
                template: None,
                requirements: EngineRequirements::new(EngineRequirementsData {
                    compatibility: Compatibility::Supported,
                    reason: "Scripted driver fixture only".into(),
                    target_weight_bytes: None,
                    draft_weight_bytes: None,
                    cache_bytes: None,
                    runtime_overhead_bytes: None,
                    accelerator_bytes: None,
                })
                .unwrap(),
                tools: CapabilitySupport::Supported,
                reasoning_efforts: None,
            })
        })
    }
    fn load<'a>(
        &'a self,
        request: &'a EngineLoadRequest,
        _: &'a [ResourceReservation],
    ) -> BoxFuture<'a, Result<ResidentModelId, AdapterError>> {
        Box::pin(async move {
            if !self.allowed.load(Ordering::SeqCst) || request != &load(&self.expected) {
                return Err(AdapterError::Unavailable);
            }
            Ok(ResidentModelId::new("shared-resident").unwrap())
        })
    }
    fn inference<'a>(
        &'a self,
        request: &'a InferenceRequest,
        _: &'a Residency,
    ) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            self.checks.fetch_add(1, Ordering::SeqCst);
            if self.allowed.load(Ordering::SeqCst) && request == &self.expected {
                Ok(())
            } else {
                Err(AdapterError::Unavailable)
            }
        })
    }
    fn unload<'a>(&'a self, _: &'a Residency) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async {
            if self.allowed.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(AdapterError::Unavailable)
            }
        })
    }
    fn spawn_helper<'a>(
        &'a self,
        _: &'a EngineLoadRequest,
        _: ResidentModelId,
        _: HelperLaunch,
    ) -> BoxFuture<'a, Result<OwnedHelper, AdapterError>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }
    fn helper_connection<'a>(
        &'a self,
        _: &'a ActorId,
        _: std::net::SocketAddr,
        _: std::net::SocketAddr,
    ) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }
    fn helper_stopped(&self, _: ActorId) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }
    fn resources(
        &self,
        _: EngineIdentity,
    ) -> BoxFuture<'_, Result<Vec<DeviceResourceObservation>, AdapterError>> {
        Box::pin(async { Ok(vec![]) })
    }
}
#[derive(Default)]
struct ScriptedKernel {
    active: Mutex<Option<InferenceId>>,
    received: Mutex<Vec<InferenceRequest>>,
    cancelled: Mutex<Vec<InferenceId>>,
}
impl Provider for ScriptedKernel {
    fn stream(
        &self,
        request: InferenceRequest,
    ) -> BoxFuture<'_, Result<InferenceStream, AdapterError>> {
        Box::pin(async move {
            *self.active.lock().unwrap() = Some(request.inference_id.clone());
            self.received.lock().unwrap().push(request.clone());
            let (sender, receiver) = tokio::sync::mpsc::channel(1);
            sender
                .send(
                    WorkerEvent::new(WorkerEventData {
                        worker_id: request.worker_id.clone(),
                        turn_id: request.turn_id.clone(),
                        item_id: request.item_id.clone(),
                        assignment_id: request.assignment_id.clone(),
                        inference_id: Some(request.inference_id.clone()),
                        tool_call_id: None,
                        kind: StreamKind::TextDelta,
                        text: request.messages[0].text.clone().unwrap(),
                        usage: None,
                        state: None,
                    })
                    .unwrap(),
                )
                .await
                .unwrap();
            Ok(receiver)
        })
    }
    fn cancel(&self, id: InferenceId) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async move {
            let mut active = self.active.lock().unwrap();
            if active.as_ref() != Some(&id) {
                return Err(AdapterError::Unavailable);
            }
            *active = None;
            self.cancelled.lock().unwrap().push(id);
            Ok(())
        })
    }
}
impl Kernel for ScriptedKernel {
    fn state(&self) -> BoxFuture<'_, Result<KernelState, AdapterError>> {
        Box::pin(async {
            Ok(KernelState {
                alive: true,
                active: Some(self.active.lock().unwrap().clone().into_iter().collect()),
                cache_bytes: None,
                last_used_at_ms: None,
            })
        })
    }
    fn stop(&self) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}
struct ScriptedDriver {
    loads: AtomicUsize,
    kernel: Arc<ScriptedKernel>,
}
impl Driver for ScriptedDriver {
    fn capabilities(&self) -> EngineCapabilities {
        capabilities()
    }
    fn load<'a>(
        &'a self,
        _: &'a EngineLoadRequest,
        _: Artifact,
        _: ResidentModelId,
    ) -> BoxFuture<'a, Result<Arc<dyn Kernel>, AdapterError>> {
        Box::pin(async {
            self.loads.fetch_add(1, Ordering::SeqCst);
            Ok(self.kernel.clone() as Arc<dyn Kernel>)
        })
    }
}
#[tokio::test]
async fn shared_resident_keeps_two_original_request_authorities_and_content_isolated() {
    let request_a = request("first");
    let request_b = request("second");
    let authority_a = Arc::new(Authority::new(request_a.clone()));
    let authority_b = Arc::new(Authority::new(request_b.clone()));
    let kernel = Arc::new(ScriptedKernel::default());
    let driver = Arc::new(ScriptedDriver {
        loads: AtomicUsize::new(0),
        kernel: kernel.clone(),
    });
    let first = LocalEngine::new(driver.clone(), authority_a.clone());
    let second = first.with_authority(authority_b.clone());
    // A detached load captures A even though B already shares the same lifecycle slot.
    let resident_a = first.load(load(&request_a), reservations()).await.unwrap();
    let resident_b = second.load(load(&request_b), reservations()).await.unwrap();
    assert_eq!(resident_a.resident_id, resident_b.resident_id);
    assert_eq!(driver.loads.load(Ordering::SeqCst), 1);
    assert!(first.stream(request_b.clone()).await.is_err());
    assert!(second.stream(request_a.clone()).await.is_err());
    let mut output_a = first.stream(request_a.clone()).await.unwrap();
    assert!(
        second.stream(request_b.clone()).await.is_err(),
        "shared active state must prevent a second concurrent kernel request"
    );
    assert!(second.cancel(request_b.inference_id.clone()).await.is_err());
    first.cancel(request_a.inference_id.clone()).await.unwrap();
    let mut output_b = second.stream(request_b.clone()).await.unwrap();
    assert!(first.cancel(request_a.inference_id.clone()).await.is_err());
    second.cancel(request_b.inference_id.clone()).await.unwrap();
    for (output, request) in [(&mut output_a, &request_a), (&mut output_b, &request_b)] {
        let event = output.recv().await.unwrap();
        assert_eq!(event.inference_id.as_ref(), Some(&request.inference_id));
        assert_eq!(event.assignment_id, request.assignment_id);
        assert_eq!(event.worker_id, request.worker_id);
        assert_eq!(
            Some(event.text.as_str()),
            request.messages[0].text.as_deref()
        );
        assert!(output.recv().await.is_none());
    }
    authority_a.allowed.store(false, Ordering::SeqCst);
    assert!(first.stream(request_a.clone()).await.is_err());
    assert!(first.load(load(&request_a), reservations()).await.is_err());
    assert!(first.unload(resident_a.resident_id.clone()).await.is_err());
    let mut output_b = second.stream(request_b.clone()).await.unwrap();
    assert_eq!(
        output_b.recv().await.unwrap().inference_id,
        Some(request_b.inference_id.clone())
    );
    second.cancel(request_b.inference_id.clone()).await.unwrap();
    assert_eq!(driver.loads.load(Ordering::SeqCst), 1);
    assert_eq!(
        *kernel.received.lock().unwrap(),
        vec![request_a.clone(), request_b.clone(), request_b.clone()]
    );
    assert_eq!(
        *kernel.cancelled.lock().unwrap(),
        vec![
            request_a.inference_id.clone(),
            request_b.inference_id.clone(),
            request_b.inference_id.clone()
        ]
    );
    assert!(
        authority_a.checks.load(Ordering::SeqCst) > 0
            && authority_b.checks.load(Ordering::SeqCst) > 0
    );
    second.unload(resident_b.resident_id.clone()).await.unwrap();
    assert!(first.observe(resident_a.resident_id.clone()).await.is_err());
}
