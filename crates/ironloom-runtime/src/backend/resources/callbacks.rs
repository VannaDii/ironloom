//! Thin adapter callbacks captured from one actual role binding and central residency admission.
use super::*;
use ironloom_core::{BoxFuture, ResidentModelId};
use ironloom_models::{
    engines::runtime::{Artifact, EngineAuthority, HelperLaunch, OwnedHelper},
    factory::{InferenceRequest, Residency},
    providers::AdapterError,
};
use ironloom_policy::factory::ResourceReservation;

/// Original request-scoped callbacks; cloning a facade never changes physical helper ownership.
pub struct EngineCallbacks {
    backend: Arc<FactoryBackend>,
    binding: EngineRequestBinding,
    admission: EngineLoadAdmission,
    inference_admission: Option<Arc<InferenceAdmission>>,
    eviction: bool,
    stop_admission: Option<Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(target_os = "linux")]
    helper: Option<EngineHelperPolicy>,
}
impl EngineCallbacks {
    /// Captures existing service authority without discovery, admission, loading or inference.
    pub fn new(
        backend: Arc<FactoryBackend>,
        binding: EngineRequestBinding,
        admission: EngineLoadAdmission,
    ) -> Self {
        Self {
            backend,
            binding,
            admission,
            inference_admission: None,
            eviction: false,
            stop_admission: None,
            #[cfg(target_os = "linux")]
            helper: None,
        }
    }
    /// Records successful stop admission before calling the original kernel's stop operation.
    pub(crate) fn with_stop_admission(
        mut self,
        admitted: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.stop_admission = Some(admitted);
        self
    }
    /// Restricts this facade to relinquishing an idle original physical residency.
    pub(crate) fn for_eviction(mut self) -> Self {
        self.eviction = true;
        self
    }
    /// Tracks only successful admission of this exact opening before kernel side effects.
    pub(crate) fn with_inference_admission(mut self, admission: Arc<InferenceAdmission>) -> Self {
        self.inference_admission = Some(admission);
        self
    }
    /// Selects the exact trusted helper pins; no process is opened or started here.
    #[cfg(target_os = "linux")]
    pub fn with_helper(mut self, helper: EngineHelperPolicy) -> Self {
        self.helper = Some(helper);
        self
    }
    fn request(&self, request: &EngineLoadRequest) -> Result<(), AdapterError> {
        if self.eviction || request != &self.binding.load {
            return Err(AdapterError::Interrupted);
        }
        Ok(())
    }
}
/// Per-opening provenance; a rejected callback never grants cancellation or uncertainty ownership.
pub(crate) struct InferenceAdmission {
    /// The original complete request for this opening.
    pub(crate) request: InferenceRequest,
    /// Set only after the owning backend has durably admitted the exact request.
    pub(crate) admitted: std::sync::atomic::AtomicBool,
    pub(crate) requests:
        Arc<tokio::sync::Mutex<std::collections::BTreeSet<ironloom_core::InferenceId>>>,
}
fn adapter(error: ServiceError) -> AdapterError {
    match error {
        ServiceError::Unavailable => AdapterError::Unavailable,
        _ => AdapterError::Interrupted,
    }
}
impl EngineAuthority for EngineCallbacks {
    fn artifact<'a>(
        &'a self,
        request: &'a EngineLoadRequest,
    ) -> BoxFuture<'a, Result<Artifact, AdapterError>> {
        Box::pin(async move {
            self.request(request)?;
            self.backend
                .engine_artifact(&self.binding)
                .await
                .map_err(adapter)
        })
    }
    fn load<'a>(
        &'a self,
        request: &'a EngineLoadRequest,
        reservations: &'a [ResourceReservation],
    ) -> BoxFuture<'a, Result<ResidentModelId, AdapterError>> {
        Box::pin(async move {
            self.request(request)?;
            if reservations != self.admission.reservations {
                return Err(AdapterError::Interrupted);
            }
            let resident = self
                .backend
                .engine_load_owned(&self.binding, &self.admission)
                .await
                .map_err(adapter)?;
            if resident != self.admission.resident_id {
                return Err(AdapterError::Interrupted);
            }
            Ok(resident)
        })
    }
    fn inference<'a>(
        &'a self,
        request: &'a InferenceRequest,
        resident: &'a Residency,
    ) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            if self.eviction || resident.resident_id != self.admission.resident_id {
                return Err(AdapterError::Interrupted);
            }
            if let Some(admission) = &self.inference_admission
                && request != &admission.request
            {
                return Err(AdapterError::Interrupted);
            }
            self.backend
                .engine_inference(&self.binding, request, resident)
                .await
                .map_err(adapter)?;
            if let Some(admission) = &self.inference_admission {
                admission
                    .requests
                    .lock()
                    .await
                    .insert(request.inference_id.clone());
                admission
                    .admitted
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            Ok(())
        })
    }
    fn unload<'a>(&'a self, resident: &'a Residency) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            if resident.resident_id != self.admission.resident_id {
                return Err(AdapterError::Interrupted);
            }
            if self.eviction {
                self.backend
                    .engine_evict(&self.admission, resident)
                    .await
                    .map_err(adapter)?;
            } else {
                self.backend
                    .engine_unload(&self.binding, resident)
                    .await
                    .map_err(adapter)?;
            }
            if let Some(admitted) = &self.stop_admission {
                admitted.store(true, std::sync::atomic::Ordering::Release);
            }
            Ok(())
        })
    }
    fn spawn_helper<'a>(
        &'a self,
        request: &'a EngineLoadRequest,
        resident: ResidentModelId,
        launch: HelperLaunch,
    ) -> BoxFuture<'a, Result<OwnedHelper, AdapterError>> {
        Box::pin(async move {
            self.request(request)?;
            if resident != self.admission.resident_id {
                return Err(AdapterError::Interrupted);
            }
            #[cfg(target_os = "linux")]
            {
                let policy = self.helper.clone().ok_or(AdapterError::Unavailable)?;
                self.backend
                    .clone()
                    .spawn_engine_helper(
                        self.binding.clone(),
                        self.admission.clone(),
                        policy,
                        launch,
                    )
                    .await
                    .map_err(adapter)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = launch;
                Err(AdapterError::Unsupported)
            }
        })
    }
    fn helper_connection<'a>(
        &'a self,
        process: &'a ActorId,
        local: std::net::SocketAddr,
        remote: std::net::SocketAddr,
    ) -> BoxFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            if self.eviction {
                return Err(AdapterError::Interrupted);
            }
            #[cfg(target_os = "linux")]
            {
                self.backend
                    .engine_helper_connection(&self.admission, process, local, remote)
                    .await
                    .map_err(adapter)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (process, local, remote);
                Err(AdapterError::Unsupported)
            }
        })
    }
    fn helper_stopped(&self, process: ActorId) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            {
                self.backend
                    .engine_helper_stopped(&self.admission, &process)
                    .await
                    .map_err(adapter)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = process;
                Err(AdapterError::Unsupported)
            }
        })
    }
    fn resources(
        &self,
        engine: EngineIdentity,
    ) -> BoxFuture<'_, Result<Vec<DeviceResourceObservation>, AdapterError>> {
        Box::pin(async move {
            if self.eviction {
                return Err(AdapterError::Interrupted);
            }
            self.backend
                .engine_resources(&self.binding, &engine)
                .await
                .map_err(adapter)
        })
    }
}
