//! Physical engine composition over existing central reservations and original owned lifetimes.
#[cfg(target_os = "linux")]
use crate::backend::EngineHelperPolicy;
use crate::backend::telemetry;
use crate::{
    backend::{
        EngineCallbacks, EngineLoadAdmission, EngineReservation, FactoryBackend,
        ResourceWaitCapacity,
    },
    engine_lifetimes::{OwnedEngine, OwnedEngineProvider},
};
use futures_util::{FutureExt, future::Shared};
use ironloom_core::{ActorId, BoxFuture, DeviceId, ResidentModelId, WorkerId};
use ironloom_models::{
    engines::runtime::{Artifact, Driver, EngineAuthority, LocalEngine},
    factory::{EngineCapabilities, EngineRequirements},
    providers::AdapterError,
};
use ironloom_policy::resources::AdmissionFailure;
use ironloom_service::factory::ServiceError;
use ironloom_storage::postgres::dispatch::DispatchLease;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex as ResidentMutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::RwLock;
use tracing::{Instrument, instrument::WithSubscriber};

/// The only resource shortages eligible for a durable unadmitted-role wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResourceWaitReason {
    Memory,
    Concurrency,
    Observation,
}
impl ResourceWaitReason {
    /// Safe durable explanation; it carries no inferred model or replacement placement.
    pub(crate) fn explanation(self) -> &'static str {
        match self {
            Self::Observation => {
                "The selected registered host needs a fresh current-owner pressure publication; no model demand or capacity is inferred."
            }
            Self::Memory => {
                "Selected pool memory remains unavailable; active, uncertain or unreachable original owners are protected."
            }
            Self::Concurrency => {
                "Selected pool concurrency is occupied; idle weight eviction cannot provide request capacity."
            }
        }
    }
}
/// Physical preparation result before any inference identity is admitted.
pub(crate) enum LocalPreparation {
    Ready(Arc<OwnedEngineProvider>),
    Waiting(ResourceWaitReason, Box<ResourceWaitCapacity>),
}
/// Trusted installed driver constructor. Neither construction nor requirements may load weights,
/// initialize a backend or infer defaults. Fixture implementations use explicit scripted demand.
pub trait LocalEngineInstallation: Send + Sync {
    /// Exact installed engine/backend capability manifest, compared with the current configuration.
    fn capabilities(&self) -> EngineCapabilities;
    /// Existing selected-driver demand; unknown components remain unknown and cannot reserve.
    fn requirements(&self, artifact: &Artifact) -> Result<EngineRequirements, AdapterError> {
        Ok(artifact.requirements.clone())
    }
    /// Constructs an inert driver with this original admission's captured callbacks.
    fn driver(&self, authority: Arc<dyn EngineAuthority>) -> Result<Arc<dyn Driver>, AdapterError>;
    /// Supplies the same original executable pins for helper admission, or no helper for an SDK.
    #[cfg(target_os = "linux")]
    fn helper(&self) -> Option<EngineHelperPolicy>;
}

/// Inert existing embedded adapter; absent compiled support is explicitly unavailable.
/// Construction never initializes an SDK worker or selects a model/device fallback.
pub struct PinnedMistralInstallation {
    driver: Arc<dyn Driver>,
}
impl PinnedMistralInstallation {
    /// Accepts only the existing compiled adapter's exact version/backend contract.
    pub fn new(capabilities: EngineCapabilities) -> Result<Self, ServiceError> {
        let driver = ironloom_models::engines::compiled_mistral_driver(capabilities)
            .map_err(|_| ServiceError::Unavailable)?;
        Ok(Self { driver })
    }
}
impl LocalEngineInstallation for PinnedMistralInstallation {
    fn capabilities(&self) -> EngineCapabilities {
        self.driver.capabilities()
    }
    fn driver(
        &self,
        _authority: Arc<dyn EngineAuthority>,
    ) -> Result<Arc<dyn Driver>, AdapterError> {
        Ok(self.driver.clone())
    }
    #[cfg(target_os = "linux")]
    fn helper(&self) -> Option<EngineHelperPolicy> {
        None
    }
}

/// Explicit llama.cpp installation; the driver and helper policy share these exact pins.
#[cfg(target_os = "linux")]
pub struct PinnedLlamaInstallation {
    capabilities: EngineCapabilities,
    executable: PathBuf,
    sha256: [u8; 32],
    helper: EngineHelperPolicy,
}
#[cfg(target_os = "linux")]
impl PinnedLlamaInstallation {
    /// Binds an already selected GPU driver without opening files, starting a helper or probing.
    /// CPU dispatch composition remains unsupported; capability declarations are not qualification.
    pub fn new(
        capabilities: EngineCapabilities,
        executable: PathBuf,
        sha256: [u8; 32],
        guard: PathBuf,
    ) -> Result<Self, ServiceError> {
        let engine = &capabilities.engine;
        if engine.name.as_str() != "llama.cpp"
            || engine.version.as_str() != ironloom_models::engines::llama::REVISION
            || engine.backend.as_str() != "cuda"
        {
            return Err(ServiceError::Unavailable);
        }
        let helper = EngineHelperPolicy::new(engine.clone(), executable.clone(), sha256, guard)?;
        Ok(Self {
            capabilities,
            executable,
            sha256,
            helper,
        })
    }
}
#[cfg(target_os = "linux")]
impl LocalEngineInstallation for PinnedLlamaInstallation {
    fn capabilities(&self) -> EngineCapabilities {
        self.capabilities.clone()
    }
    fn driver(&self, authority: Arc<dyn EngineAuthority>) -> Result<Arc<dyn Driver>, AdapterError> {
        Ok(Arc::new(ironloom_models::engines::llama::LlamaDriver::new(
            self.executable.clone(),
            self.sha256,
            self.capabilities.clone(),
            authority,
        )?))
    }
    #[cfg(target_os = "linux")]
    fn helper(&self) -> Option<EngineHelperPolicy> {
        Some(self.helper.clone())
    }
}

/// Service-owned physical handles, not an allocator or durable authority. A reconstructed service
/// cannot adopt a Ready record whose original handle is missing. Keep one instance per service.
enum PressureSource {
    Unconfigured,
    Unregistered(Arc<ironloom_models::devices::native::NativeDevices>),
    Registered,
}
// Both entries retain only this service's exact original work, never historical adoption.
#[derive(Clone)]
enum ResidentHandle {
    Unstarted(Arc<FactoryBackend>, EngineLoadAdmission),
    Engine(Arc<OwnedEngine>),
}
type Shutdown = Shared<BoxFuture<'static, Result<(), ServiceError>>>;

/// Service-owned original engine handles with an explicitly selected pressure source mode.
pub struct LocalEngineOwners {
    installations: Vec<Arc<dyn LocalEngineInstallation>>,
    observer: PressureSource,
    residents: Arc<ResidentMutex<BTreeMap<ResidentModelId, ResidentHandle>>>,
    closing: AtomicBool,
    preparations: Arc<RwLock<()>>,
    shutdown: ResidentMutex<Option<Shutdown>>,
}
impl LocalEngineOwners {
    /// Captures explicitly installed drivers without discovery, reservation or model execution.
    /// Duplicate identities are rejected rather than selecting a constructor by list order.
    pub fn new(installations: Vec<Arc<dyn LocalEngineInstallation>>) -> Result<Self, ServiceError> {
        for (index, installation) in installations.iter().enumerate() {
            if installations[..index].iter().any(|existing| {
                existing.capabilities().engine == installation.capabilities().engine
            }) {
                return Err(ServiceError::Conflict);
            }
        }
        Ok(Self {
            installations,
            observer: PressureSource::Unconfigured,
            residents: Arc::new(ResidentMutex::new(BTreeMap::new())),
            closing: AtomicBool::new(false),
            preparations: Arc::new(RwLock::new(())),
            shutdown: ResidentMutex::new(None),
        })
    }

    /// Captures the explicitly selected service metadata mechanism, never browser/worker input.
    /// Construction starts no utility; new allocations require its fresh revision-bound capture.
    /// Ready reuse continues to use the existing original handle without another capture.
    pub fn with_observer(
        mut self,
        observer: Arc<ironloom_models::devices::native::NativeDevices>,
    ) -> Self {
        self.observer = PressureSource::Unregistered(observer);
        self
    }

    /// Selects shared registered-host pressure, never per-request probes or outage fallback.
    /// Ownership is composed separately through the service's shared observer task.
    pub fn with_registered_observer(mut self) -> Self {
        self.observer = PressureSource::Registered;
        self
    }
    /// Current explicit service composition; record absence never selects this mode.
    pub(crate) fn uses_registered_observer(&self) -> bool {
        matches!(self.observer, PressureSource::Registered)
    }

    async fn reserve_capacity(
        &self,
        backend: &FactoryBackend,
        binding: &crate::backend::EngineRequestBinding,
        requirements: &EngineRequirements,
    ) -> Result<EngineReservation, ServiceError> {
        self.require_open()?;
        match &self.observer {
            PressureSource::Registered => {
                backend
                    .reserve_registered_engine_capacity(binding, requirements)
                    .await
            }
            _ => backend.reserve_engine_capacity(binding, requirements).await,
        }
    }

    /// Routes one centrally ordered idle victim to its retained original handle. No missing or
    /// foreign handle is adopted. Confirmed stop invalidates pressure; callers need a fresh trusted
    /// observation before testing fit again. This does not choose a replacement model or device.
    pub async fn evict_idle(
        &self,
        backend: &FactoryBackend,
        constrained: &[DeviceId],
    ) -> Result<bool, ServiceError> {
        self.require_open()?;
        let _preparation = self.preparations.read().await;
        self.require_open()?;
        for candidate in backend.engine_eviction_order(constrained).await? {
            self.require_open()?;
            let owner = self
                .residents
                .lock()
                .map_err(|_| ServiceError::Unavailable)?
                .get(&candidate.resident_id)
                .cloned();
            let Some(ResidentHandle::Engine(owner)) = owner else {
                continue;
            };
            owner.evict().await.map_err(|_| ServiceError::Unavailable)?;
            self.residents
                .lock()
                .map_err(|_| ServiceError::Unavailable)?
                .remove(&candidate.resident_id);
            return Ok(true);
        }
        Ok(false)
    }

    /// Requires both central original ownership and the same retained physical handle for reuse.
    pub(crate) async fn has_ready_owner(
        &self,
        backend: &FactoryBackend,
        load: &ironloom_models::factory::EngineLoadRequest,
        binding: &ironloom_config::factory::LocalModelBinding,
    ) -> Result<bool, ServiceError> {
        let Some(resident) = backend.resource_wait_ready_resident(load, binding).await? else {
            return Ok(false);
        };
        Ok(matches!(
            self.residents
                .lock()
                .map_err(|_| ServiceError::Unavailable)?
                .get(&resident),
            Some(ResidentHandle::Engine(_))
        ))
    }

    /// Refreshes invalidated wait pressure through this service's existing selected observer.
    pub(crate) async fn refresh_wait_pressure(
        &self,
        backend: &FactoryBackend,
    ) -> Result<(), ServiceError> {
        match &self.observer {
            PressureSource::Registered => Ok(()),
            PressureSource::Unregistered(observer) => {
                backend.refresh_service_resource_catalog(observer).await
            }
            PressureSource::Unconfigured => Err(ServiceError::Unavailable),
        }
    }

    /// Reports only a retained original eligible handle; this is a scheduling hint, not admission.
    pub(crate) async fn has_idle_owner(
        &self,
        backend: &FactoryBackend,
        constrained: &[DeviceId],
    ) -> Result<bool, ServiceError> {
        for candidate in backend.engine_eviction_order(constrained).await? {
            if self
                .residents
                .lock()
                .map_err(|_| ServiceError::Unavailable)?
                .contains_key(&candidate.resident_id)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Uses the actual claimed role/worker before inference preparation. Central reservation
    /// precedes driver construction/load; all external waits occur outside resource transactions.
    pub async fn prepare_role(
        &self,
        backend: Arc<FactoryBackend>,
        claim: DispatchLease,
        worker: WorkerId,
        role: ActorId,
        brief: &str,
    ) -> Result<Arc<OwnedEngineProvider>, ServiceError> {
        match self
            .prepare_role_state(backend, claim, worker, role, brief)
            .await?
        {
            LocalPreparation::Ready(provider) => Ok(provider),
            LocalPreparation::Waiting(_, _) => Err(ServiceError::Conflict),
        }
    }

    /// Tries only bounded original-owner reclamation for central memory shortage; other
    /// refusals preserve their own typed meaning and never authorize a replacement load.
    pub(crate) async fn prepare_role_state(
        &self,
        backend: Arc<FactoryBackend>,
        claim: DispatchLease,
        worker: WorkerId,
        role: ActorId,
        brief: &str,
    ) -> Result<LocalPreparation, ServiceError> {
        let span = telemetry::worker_span(telemetry::ENGINE_PREPARATION, &claim, &worker, &role);
        async {
            let timing =
                ironloom_observability::telemetry::Operation::start(telemetry::ENGINE_PREPARATION);
            let mut reuse_timing = None;
            let result = async {
                self.require_open()?;
                let _preparation = self.preparations.read().await;
                self.require_open()?;
                let binding = backend
                    .prepare_role_engine(claim, worker, role, brief)
                    .await?;
                backend.record_engine_context(&binding).await;
                let capabilities = backend.engine_driver_capabilities(&binding).await?;
                let installed = self
                    .installations
                    .iter()
                    .find(|installed| installed.capabilities() == capabilities)
                    .ok_or(ServiceError::Unavailable)?;
                let artifact = backend.engine_artifact(&binding).await?;
                let requirements = installed
                    .requirements(&artifact)
                    .map_err(|_| ServiceError::Unavailable)?;
                self.require_open()?;
                let reuse_started =
                    ironloom_observability::telemetry::Operation::start(telemetry::ENGINE_REUSE);
                let admission = match backend.reuse_ready_engine(&binding, &requirements).await? {
                    Some(admission) => {
                        reuse_timing = Some(reuse_started);
                        admission
                    }
                    None => {
                        self.refresh_wait_pressure(&backend).await?;
                        let mut attempt = self
                            .reserve_capacity(&backend, &binding, &requirements)
                            .await?;
                        if matches!(
                            attempt,
                            EngineReservation::Capacity(AdmissionFailure::Memory, _)
                        ) {
                            let constrained: Vec<_> = binding
                                .load
                                .selection
                                .devices
                                .iter()
                                .map(|device| {
                                    device
                                        .parent_id
                                        .as_ref()
                                        .unwrap_or(&device.device_id)
                                        .clone()
                                })
                                .collect();
                            // Snapshot the existing central order once. Every original victim is tried
                            // at most once; a racing active/uncertain owner stays protected.
                            let candidates = backend.engine_eviction_order(&constrained).await?;
                            for candidate in candidates {
                                let owner = self
                                    .residents
                                    .lock()
                                    .map_err(|_| ServiceError::Unavailable)?
                                    .get(&candidate.resident_id)
                                    .cloned();
                                let Some(ResidentHandle::Engine(owner)) = owner else {
                                    continue;
                                };
                                if owner.evict().await.is_err() {
                                    continue;
                                }
                                self.residents
                                    .lock()
                                    .map_err(|_| ServiceError::Unavailable)?
                                    .remove(&candidate.resident_id);
                                self.refresh_wait_pressure(&backend).await?;
                                attempt = self
                                    .reserve_capacity(&backend, &binding, &requirements)
                                    .await?;
                                if !matches!(
                                    attempt,
                                    EngineReservation::Capacity(AdmissionFailure::Memory, _)
                                ) {
                                    break;
                                }
                            }
                        }
                        match attempt {
                            EngineReservation::Admitted(admission) => admission,
                            EngineReservation::Fresh(admission) => {
                                // No await between the committing result and retaining its no-start proof.
                                self.residents
                                    .lock()
                                    .map_err(|_| ServiceError::Unavailable)?
                                    .insert(
                                        admission.resident_id.clone(),
                                        ResidentHandle::Unstarted(
                                            backend.clone(),
                                            admission.clone(),
                                        ),
                                    );
                                admission
                            }
                            EngineReservation::Capacity(AdmissionFailure::Memory, revision) => {
                                return Ok(LocalPreparation::Waiting(
                                    ResourceWaitReason::Memory,
                                    Box::new(ResourceWaitCapacity::new(
                                        &binding,
                                        requirements,
                                        revision,
                                    )),
                                ));
                            }
                            EngineReservation::Capacity(
                                AdmissionFailure::Concurrency,
                                revision,
                            ) => {
                                return Ok(LocalPreparation::Waiting(
                                    ResourceWaitReason::Concurrency,
                                    Box::new(ResourceWaitCapacity::new(
                                        &binding,
                                        requirements,
                                        revision,
                                    )),
                                ));
                            }
                            EngineReservation::Observation(revision) => {
                                return Ok(LocalPreparation::Waiting(
                                    ResourceWaitReason::Observation,
                                    Box::new(ResourceWaitCapacity::new(
                                        &binding,
                                        requirements,
                                        revision,
                                    )),
                                ));
                            }
                            EngineReservation::Capacity(AdmissionFailure::Unknown, _)
                            | EngineReservation::Missing => return Err(ServiceError::Unavailable),
                            EngineReservation::Capacity(AdmissionFailure::Invalid, _) => {
                                return Err(ServiceError::Conflict);
                            }
                        }
                    }
                };
                let retained = self
                    .residents
                    .lock()
                    .map_err(|_| ServiceError::Unavailable)?
                    .get(&admission.resident_id)
                    .cloned();
                let owner = match retained {
                    Some(ResidentHandle::Engine(owner)) => owner,
                    None => return Err(ServiceError::Unavailable),
                    Some(ResidentHandle::Unstarted(_, _)) => {
                        // A missing historical handle cannot be turned into no-start proof.
                        // Keep a freshly committed entry even if closing/authority/constructor fails.
                        self.require_open()?;
                        backend
                            .engine_original_loading(&binding, &admission)
                            .await?;
                        self.require_open()?;
                        let callbacks = EngineCallbacks::new(
                            backend.clone(),
                            binding.clone(),
                            admission.clone(),
                        );
                        #[cfg(target_os = "linux")]
                        let callbacks = match installed.helper() {
                            Some(helper) => callbacks.with_helper(helper),
                            None => callbacks,
                        };
                        let callbacks = Arc::new(callbacks);
                        let driver = installed
                            .driver(callbacks.clone())
                            .map_err(|_| ServiceError::Unavailable)?;
                        if driver.capabilities() != capabilities {
                            return Err(ServiceError::Conflict);
                        }
                        let engine = Arc::new(LocalEngine::new(driver, callbacks));
                        let owner =
                            OwnedEngine::new(backend, binding.clone(), admission.clone(), engine);
                        let mut residents = self
                            .residents
                            .lock()
                            .map_err(|_| ServiceError::Unavailable)?;
                        // Existing Ready reuse is handled above; a missing historical Loading handle
                        // still requires the existing original-loading check, never a guessed release.
                        if let Some(ResidentHandle::Engine(existing)) =
                            residents.get(&admission.resident_id)
                        {
                            existing.clone()
                        } else {
                            residents.insert(
                                admission.resident_id,
                                ResidentHandle::Engine(owner.clone()),
                            );
                            owner
                        }
                    }
                };
                if self.closing.load(Ordering::Acquire) {
                    owner.close().map_err(|_| ServiceError::Unavailable)?;
                    return Err(ServiceError::Unavailable);
                }
                owner
                    .provider(binding)
                    .await
                    .map(LocalPreparation::Ready)
                    .map_err(|_| ServiceError::Unavailable)
            }
            .await;
            if let Some(reuse) = reuse_timing {
                // Ready metadata is only a candidate: settle after the original handle and
                // current provider checks, including missing-handle and closing failures.
                telemetry::finish(reuse, &result);
            }
            telemetry::finish(timing, &result);
            result
        }
        .instrument(span)
        .await
    }

    fn require_open(&self) -> Result<(), ServiceError> {
        if self.closing.load(Ordering::Acquire) {
            Err(ServiceError::Unavailable)
        } else {
            Ok(())
        }
    }

    /// Prevents new preparations/openings and joins every retained original load, output drain,
    /// physical stop and residency renewal before service storage may close. The original cleanup
    /// starts before awaiting preparations; caller cancellation cannot discard that continuation.
    /// Later callers join its same result. Failure retains uncertainty; it is not release proof.
    pub async fn shutdown(&self) -> Result<(), ServiceError> {
        let cleanup = {
            let mut retained = self
                .shutdown
                .lock()
                .map_err(|_| ServiceError::Unavailable)?;
            match &*retained {
                Some(cleanup) => cleanup.clone(),
                None => {
                    self.closing.store(true, Ordering::Release);
                    {
                        let residents = self
                            .residents
                            .lock()
                            .map_err(|_| ServiceError::Unavailable)?;
                        for handle in residents.values() {
                            if let ResidentHandle::Engine(owner) = handle {
                                owner.close().map_err(|_| ServiceError::Unavailable)?;
                            }
                        }
                    }
                    let residents = self.residents.clone();
                    let preparations = self.preparations.clone();
                    // Start the same original cleanup before its caller can disappear at an await.
                    let original = tokio::spawn(
                        async move {
                            let _preparations = preparations.write_owned().await;
                            let originals: Vec<_> = residents
                                .lock()
                                .map_err(|_| ServiceError::Unavailable)?
                                .values()
                                .cloned()
                                .collect();
                            let outcomes = futures_util::future::join_all(
                                originals.into_iter().map(|handle| async move {
                                    match handle {
                                        ResidentHandle::Engine(owner) => owner
                                            .shutdown()
                                            .await
                                            .map_err(|_| ServiceError::Unavailable),
                                        // Only our exact newly committed reservation can reach this entry. The closed
                                        // admission gate and joined preparation prove no load can still begin.
                                        ResidentHandle::Unstarted(backend, admission) => {
                                            backend.engine_unloaded(&admission).await
                                        }
                                    }
                                }),
                            )
                            .await;
                            if outcomes.iter().any(Result::is_err) {
                                Err(ServiceError::Unavailable)
                            } else {
                                residents
                                    .lock()
                                    .map_err(|_| ServiceError::Unavailable)?
                                    .clear();
                                Ok(())
                            }
                        }
                        .in_current_span()
                        .with_current_subscriber(),
                    );
                    let cleanup =
                        async move { original.await.map_err(|_| ServiceError::Unavailable)? }
                            .boxed()
                            .shared();
                    *retained = Some(cleanup.clone());
                    cleanup
                }
            }
        };
        cleanup.await
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use serde_json::json;

    fn capabilities() -> EngineCapabilities {
        serde_json::from_value(json!({
            "engine":{"name":"llama.cpp","version":ironloom_models::engines::llama::REVISION,"backend":"cuda","configuration_hash":"configured"},
            "architectures":["fixture"],"formats":["gguf"],"quantizations":["q4"],
            "streaming":true,"tools":false,"draft_models":"unsupported","context_cache":"unsupported",
            "batching":"unsupported","multi_gpu":"unsupported","accelerators":[],"max_context_tokens":"4096"
        })).unwrap()
    }
    #[test]
    fn installed_pins_are_inert_and_unsupported_or_relative_bindings_deny() {
        let caps = capabilities();
        assert!(
            PinnedLlamaInstallation::new(
                caps.clone(),
                "/missing/helper".into(),
                [0; 32],
                "/missing/service".into()
            )
            .is_ok()
        );
        assert!(
            PinnedLlamaInstallation::new(
                caps.clone(),
                "helper".into(),
                [0; 32],
                "/missing/service".into()
            )
            .is_err()
        );
        for (field, value) in [
            ("version", "unknown"),
            ("backend", "cpu"),
            ("backend", "metal"),
        ] {
            let mut changed = serde_json::to_value(&caps).unwrap();
            changed["engine"][field] = json!(value);
            assert!(
                PinnedLlamaInstallation::new(
                    serde_json::from_value(changed).unwrap(),
                    "/missing/helper".into(),
                    [0; 32],
                    "/missing/service".into()
                )
                .is_err()
            );
        }
    }
    #[test]
    fn duplicate_installed_identity_never_selects_by_list_order() {
        let installed = Arc::new(
            PinnedLlamaInstallation::new(
                capabilities(),
                "/missing/helper".into(),
                [0; 32],
                "/missing/service".into(),
            )
            .unwrap(),
        );
        assert!(LocalEngineOwners::new(vec![installed.clone(), installed]).is_err());
        assert!(LocalEngineOwners::new(vec![]).is_ok());
    }
}
