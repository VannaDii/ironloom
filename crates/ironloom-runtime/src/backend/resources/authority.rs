//! Original claimed-role authorization shared by metadata, load and inference callbacks.
use super::state::LoadRecord;
use super::*;
use crate::backend::{assignments::stored_run, model_files::InventoryFiles};
use ironloom_core::{ReservationId, ResidentModelId};
use ironloom_models::engines::runtime::Artifact;
use ironloom_models::factory::Compatibility;
use ironloom_models::factory::{
    DeviceIdentityData, EngineRequirements, ModelCard, ModelFileMetadata,
};
use ironloom_policy::{
    factory::ResourceReservation,
    resources::{
        AdmissionFailure, PoolDemand,
        ledger::{LoadIntent, PoolAllocation, ResidentOwner, ResidentState},
    },
};
use ironloom_queue::factory::ExecutionState;
use sha2::{Digest, Sha256};

struct Origin<'a> {
    session: &'a AuthenticatedSession,
    claim: &'a DispatchLease,
    worker: &'a WorkerId,
    role: &'a ActorId,
}
struct Context {
    transaction: ResourceTransaction,
    previous: Option<u64>,
    catalog: ResourceCatalog,
    load: EngineLoadRequest,
    binding: ironloom_config::factory::LocalModelBinding,
    model: ModelCard,
    files: Vec<ModelFileMetadata>,
    source_binding: ActorId,
    configuration_binding: ActorId,
    capabilities: EngineCapabilities,
    placement: NativePlacement,
}
/// Exact centrally retained allocation. Adapters verify this before loading; it is not a new grant.
#[derive(Clone, Debug)]
pub struct EngineLoadAdmission {
    /// Stable loaded-instance identity, reused only after current caller authority is checked.
    pub resident_id: ResidentModelId,
    /// Original service process and centrally issued residency generation.
    pub owner: ResidentOwner,
    /// Exact atomic claims against physical pools, not separately counted aliases.
    pub reservations: Vec<ResourceReservation>,
}
/// Internal admission outcome keeps capacity shortage distinct from stale authority or CAS.
pub(crate) enum EngineReservation {
    Admitted(EngineLoadAdmission),
    /// Only this successful transaction created the never-launched allocation.
    Fresh(EngineLoadAdmission),
    Missing,
    Observation(Counter),
    Capacity(AdmissionFailure, Counter),
}
impl FactoryBackend {
    /// Returns the exact currently bound driver manifest without starting a device or model.
    pub(crate) async fn engine_driver_capabilities(
        &self,
        binding: &EngineRequestBinding,
    ) -> Result<EngineCapabilities, ServiceError> {
        let context = self.checked_engine_context(binding).await?;
        let capabilities = context.capabilities.clone();
        context.transaction.commit().await.map_err(database)?;
        Ok(capabilities)
    }

    /// Only original Loading authority may construct a new physical handle. Missing Ready handles
    /// require owner reconciliation; they never authorize a duplicate kernel load.
    pub(crate) async fn engine_original_loading(
        &self,
        binding: &EngineRequestBinding,
        admission: &EngineLoadAdmission,
    ) -> Result<(), ServiceError> {
        self.engine_load_owned(binding, admission).await?;
        let context = self.checked_engine_context(binding).await?;
        let loading = context.catalog.ledger.residents.iter().any(|resident| {
            resident.resident_id == admission.resident_id
                && resident.state == ResidentState::Loading
        });
        context.transaction.commit().await.map_err(database)?;
        if loading {
            Ok(())
        } else {
            Err(ServiceError::Unavailable)
        }
    }
    /// Prepares the actual claimed role dialog and original worker grants before local loading.
    /// No inference identity is invented and no model, process or device is started by this method.
    pub async fn prepare_role_engine(
        &self,
        claim: DispatchLease,
        worker: WorkerId,
        role: ActorId,
        brief: &str,
    ) -> Result<EngineRequestBinding, ServiceError> {
        let original = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?,
            &claim.assignment_id,
        )?;
        self.authenticated(&original.origin_session).await?;
        let (run, _) = self.role_dialog(&claim, &worker, &role, brief).await?;
        if run.origin_session != original.origin_session {
            return Err(ServiceError::Conflict);
        }
        self.authorize_role_worker(&claim, &run, &role, &worker)
            .await?;
        self.bind_engine_request(run.origin_session.clone(), claim, worker, role)
            .await
    }
    /// Captures the actual claimed role/worker and exact current local selection before load.
    /// It creates no inference, replacement claim or fallback model, and performs no engine I/O.
    pub async fn bind_engine_request(
        &self,
        session: AuthenticatedSession,
        claim: DispatchLease,
        worker: WorkerId,
        role: ActorId,
    ) -> Result<EngineRequestBinding, ServiceError> {
        let context = self
            .engine_context(&Origin {
                session: &session,
                claim: &claim,
                worker: &worker,
                role: &role,
            })
            .await?;
        let load = context.load.clone();
        let configuration_binding = context.configuration_binding.clone();
        context.transaction.commit().await.map_err(database)?;
        Ok(EngineRequestBinding {
            session,
            claim,
            worker_id: worker,
            role_id: role,
            load,
            configuration_binding,
        })
    }
    /// Resolves current verified installation metadata and exact selected paths without loading.
    /// All control/configuration/resource guards are dropped before filesystem or engine work.
    pub async fn engine_artifact(
        &self,
        binding: &EngineRequestBinding,
    ) -> Result<Artifact, ServiceError> {
        let context = self.checked_engine_context(binding).await?;
        let selected: Vec<_> = context
            .files
            .iter()
            .filter(|file| context.binding.weights.contains(&file.path))
            .cloned()
            .collect();
        let requirements = ironloom_models::engines::requirements::from_metadata(
            &context.load,
            &context.capabilities,
            &context.model,
            &selected,
        )
        .map_err(|_| ServiceError::Unavailable)?;
        let installation =
            ironloom_models::sources::downloads::installation_key(&context.model.source);
        let root = self
            .local_resources
            .as_ref()
            .ok_or(ServiceError::Unavailable)?
            .root
            .join(installation);
        let weights = context.binding.weights.iter().map(PathBuf::from).collect();
        let tokenizer = context.binding.tokenizer.as_ref().map(PathBuf::from);
        let template = context.binding.template.as_ref().map(PathBuf::from);
        let selected_files = context
            .files
            .iter()
            .filter(|file| {
                context.binding.weights.contains(&file.path)
                    || context.binding.tokenizer.as_ref() == Some(&file.path)
                    || context.binding.template.as_ref() == Some(&file.path)
            })
            .cloned()
            .collect();
        let placement = context.placement;
        context.transaction.commit().await.map_err(database)?;
        let canonical = tokio::fs::canonicalize(&root)
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        let configured = &self
            .local_resources
            .as_ref()
            .ok_or(ServiceError::Unavailable)?
            .root;
        if !canonical.starts_with(configured) || !canonical.is_dir() {
            return Err(ServiceError::Unavailable);
        }
        let (tools, reasoning_efforts) = super::templates::selected(
            &canonical,
            template.as_deref(),
            &context.files,
            &context.model,
            context
                .load
                .selection
                .engine
                .as_ref()
                .ok_or(ServiceError::Unavailable)?,
        )
        .await?;
        Ok(Artifact {
            root: canonical,
            native_device: Some(placement),
            weights,
            selected_files,
            tokenizer,
            template,
            requirements,
            tools,
            reasoning_efforts,
        })
    }
    /// Atomically reserves complete selected-driver demand before any load side effect.
    /// Requirements are supplied by the selected trusted engine operation, never HTTP input.
    pub async fn reserve_engine(
        &self,
        binding: &EngineRequestBinding,
        requirements: &EngineRequirements,
    ) -> Result<EngineLoadAdmission, ServiceError> {
        match self.reserve_engine_capacity(binding, requirements).await? {
            EngineReservation::Admitted(admission) | EngineReservation::Fresh(admission) => {
                Ok(admission)
            }
            EngineReservation::Capacity(_, _) => Err(ServiceError::Conflict),
            EngineReservation::Missing | EngineReservation::Observation(_) => {
                Err(ServiceError::Unavailable)
            }
        }
    }

    /// Resolves only an already Ready original allocation; it never tests fit or reserves bytes.
    /// Existing weights do not need a new pressure observation merely to check current reuse.
    pub(crate) async fn reuse_ready_engine(
        &self,
        binding: &EngineRequestBinding,
        requirements: &EngineRequirements,
    ) -> Result<Option<EngineLoadAdmission>, ServiceError> {
        match self
            .reserve_engine_with(binding, requirements, false, false)
            .await?
        {
            EngineReservation::Admitted(admission) => Ok(Some(admission)),
            EngineReservation::Missing => Ok(None),
            EngineReservation::Capacity(_, _) => Err(ServiceError::Conflict),
            EngineReservation::Observation(_) | EngineReservation::Fresh(_) => {
                Err(ServiceError::Unavailable)
            }
        }
    }

    /// Preserves only the central capacity refusal; authority/configuration/ownership failures
    /// remain errors and never authorize eviction or a resource-wait transition.
    pub(crate) async fn reserve_engine_capacity(
        &self,
        binding: &EngineRequestBinding,
        requirements: &EngineRequirements,
    ) -> Result<EngineReservation, ServiceError> {
        self.reserve_engine_with(binding, requirements, true, false)
            .await
    }

    /// Registered composition cannot infer an unregistered mode from an absent owner record.
    pub(crate) async fn reserve_registered_engine_capacity(
        &self,
        binding: &EngineRequestBinding,
        requirements: &EngineRequirements,
    ) -> Result<EngineReservation, ServiceError> {
        self.reserve_engine_with(binding, requirements, true, true)
            .await
    }
    async fn reserve_engine_with(
        &self,
        binding: &EngineRequestBinding,
        requirements: &EngineRequirements,
        create: bool,
        registered: bool,
    ) -> Result<EngineReservation, ServiceError> {
        let mut context = self.checked_engine_context(binding).await?;
        if requirements.compatibility != Compatibility::Supported {
            return Err(ServiceError::Unavailable);
        }
        let demand = capacity_demand(&context.load, requirements)?;
        let measured = context
            .binding
            .weights
            .iter()
            .try_fold(0_u64, |sum, path| {
                let file = context
                    .files
                    .iter()
                    .find(|file| &file.path == path)
                    .ok_or(ServiceError::Unavailable)?;
                if !matches!(
                    file.checksum_provenance,
                    ironloom_models::factory::FileChecksumProvenance::Computed
                        | ironloom_models::factory::FileChecksumProvenance::PublisherVerified
                ) {
                    return Err(ServiceError::Unavailable);
                }
                sum.checked_add(file.bytes.ok_or(ServiceError::Unavailable)?.get())
                    .ok_or(ServiceError::Unavailable)
            })?;
        if requirements
            .target_weight_bytes
            .is_none_or(|weight| weight.get() < measured)
        {
            return Err(ServiceError::Unavailable);
        }
        let now = context
            .transaction
            .database_time_ms()
            .await
            .map_err(database)?;
        let origin = LoadRecord {
            resident_id: ResidentModelId::new(uuid::Uuid::new_v4().to_string())
                .map_err(|_| ServiceError::Unavailable)?,
            load: context.load.clone(),
            inventory_id: context.binding.inventory_id.clone(),
            weights: context.binding.weights.clone(),
            tokenizer: context.binding.tokenizer.clone(),
            template: context.binding.template.clone(),
            configuration_binding: binding.configuration_binding.clone(),
            source_binding: context.source_binding.clone(),
            operator_id: binding.session.operator_id.clone(),
            session_id: binding.session.session_id.clone(),
            assignment_id: binding.claim.assignment_id.clone(),
            worker_id: binding.worker_id.clone(),
            role_id: binding.role_id.clone(),
            dispatch_fence: binding.claim.fence,
            process_owner: super::ownership::capture_owner()?,
            helper: None,
            dispatched_inferences: Vec::new(),
        };
        let key = origin.key().map_err(ServiceError::Validation)?;
        if let Some(existing) = context
            .catalog
            .ledger
            .residents
            .iter()
            .find(|resident| resident.key == key && resident.state != ResidentState::Stopped)
        {
            if existing.state != ResidentState::Ready
                || existing.owner.node_id != binding.claim.node_id
                || existing.owner.instance != binding.claim.instance
                || existing.owner.expires_at_ms.get() <= now
            {
                return Err(ServiceError::Conflict);
            }
            let load = context
                .catalog
                .loads
                .iter()
                .find(|load| load.resident_id == existing.resident_id)
                .ok_or(ServiceError::Conflict)?;
            super::ownership::require_current(&load.process_owner)?;
            let result = allocation(&context.catalog.ledger, existing)?;
            context.transaction.commit().await.map_err(database)?;
            return Ok(EngineReservation::Admitted(result));
        }
        if !create {
            context.transaction.commit().await.map_err(database)?;
            return Ok(EngineReservation::Missing);
        }
        let selected = &context.load.selection.devices[0];
        let expires_at_ms = Counter::new(
            now.checked_add(
                self.local_resources
                    .as_ref()
                    .ok_or(ServiceError::Unavailable)?
                    .owner_lease_ms
                    .get(),
            )
            .ok_or(ServiceError::Unavailable)?,
        );
        let requested = vec![PoolAllocation {
            reservation_id: ReservationId::new(uuid::Uuid::new_v4().to_string())
                .map_err(|_| ServiceError::Unavailable)?,
            demand,
            partition_id: selected
                .parent_id
                .as_ref()
                .map(|_| selected.device_id.clone()),
        }];
        let demand: Vec<_> = requested.iter().map(|item| item.demand.clone()).collect();
        for request in &demand {
            if observation_missing(
                &mut context.transaction,
                &context.catalog,
                &request.device_id,
                registered,
                now,
            )
            .await?
            {
                let revision = Counter::new(context.previous.ok_or(ServiceError::Unavailable)?);
                context.transaction.commit().await.map_err(database)?;
                return Ok(EngineReservation::Observation(revision));
            }
        }
        if let Err(reason) = context
            .catalog
            .ledger
            .check_capacity(&demand, Counter::new(now))
        {
            context.transaction.commit().await.map_err(database)?;
            return Ok(EngineReservation::Capacity(
                reason,
                Counter::new(context.previous.ok_or(ServiceError::Unavailable)?),
            ));
        }
        let ledger = context
            .catalog
            .ledger
            .reserve(
                &LoadIntent {
                    resident_id: origin.resident_id.clone(),
                    key,
                    node_id: binding.claim.node_id.clone(),
                    instance: binding.claim.instance.clone(),
                    expires_at_ms,
                    requested,
                },
                Counter::new(now),
            )
            .map_err(|_| ServiceError::Conflict)?;
        let resident = ledger
            .residents
            .iter()
            .find(|resident| resident.resident_id == origin.resident_id)
            .ok_or(ServiceError::Unavailable)?;
        let result = allocation(&ledger, resident)?;
        let mut loads = context.catalog.loads.clone();
        loads.push(origin);
        let catalog = ResourceCatalog::new(ResourceCatalogData { ledger, loads })
            .map_err(ServiceError::Validation)?;
        self.commit_engine_resource_catalog(
            context,
            binding,
            &catalog,
            Some(&demand),
            result.owner.expires_at_ms,
        )
        .await?;
        Ok(EngineReservation::Fresh(result))
    }
    /// Rechecks the exact service-issued reservation set and returns its original resident identity.
    /// This does not allocate, launch, silently reuse an uncertain owner, or extend an expired lease.
    pub async fn engine_load(
        &self,
        binding: &EngineRequestBinding,
        request: &EngineLoadRequest,
        reservations: &[ResourceReservation],
    ) -> Result<ResidentModelId, ServiceError> {
        self.verify_engine_load(binding, request, reservations, None)
            .await
    }
    /// Rechecks an original service-owned admission while its lease is legitimately renewed.
    /// Immutable reservation fields and node/instance/fence must match; only stored deadlines
    /// may advance. Current DB state/lease and current role authority remain authoritative.
    pub async fn engine_load_owned(
        &self,
        binding: &EngineRequestBinding,
        admission: &EngineLoadAdmission,
    ) -> Result<ResidentModelId, ServiceError> {
        self.verify_engine_load(
            binding,
            &binding.load,
            &admission.reservations,
            Some(admission),
        )
        .await
    }
    async fn verify_engine_load(
        &self,
        binding: &EngineRequestBinding,
        request: &EngineLoadRequest,
        reservations: &[ResourceReservation],
        original: Option<&EngineLoadAdmission>,
    ) -> Result<ResidentModelId, ServiceError> {
        if request != &binding.load {
            return Err(ServiceError::Conflict);
        }
        let mut context = self.checked_engine_context(binding).await?;
        let now = context
            .transaction
            .database_time_ms()
            .await
            .map_err(database)?;
        let key = LoadRecord::selection_key(
            request,
            &context.binding.inventory_id,
            &context.binding.weights,
            &context.binding.tokenizer,
            &context.binding.template,
        )
        .map_err(ServiceError::Validation)?;
        let matching = context
            .catalog
            .loads
            .iter()
            .find(|load| {
                load.key().is_ok_and(|stored| stored == key)
                    && load.inventory_id == context.binding.inventory_id
                    && load.weights == context.binding.weights
                    && load.tokenizer == context.binding.tokenizer
                    && load.template == context.binding.template
                    && context.catalog.ledger.residents.iter().any(|resident| {
                        resident.resident_id == load.resident_id
                            && matches!(
                                resident.state,
                                ResidentState::Loading | ResidentState::Ready
                            )
                            && resident.owner.node_id == binding.claim.node_id
                            && resident.owner.instance == binding.claim.instance
                            && resident.owner.expires_at_ms.get() > now
                            && (resident.state == ResidentState::Ready
                                || (load.assignment_id == binding.claim.assignment_id
                                    && load.worker_id == binding.worker_id
                                    && load.role_id == binding.role_id
                                    && load.dispatch_fence == binding.claim.fence
                                    && load.operator_id == binding.session.operator_id
                                    && load.session_id == binding.session.session_id
                                    && load.load == binding.load
                                    && load.configuration_binding == binding.configuration_binding
                                    && load.source_binding == context.source_binding))
                    })
            })
            .ok_or(ServiceError::Conflict)?;
        super::ownership::require_current(&matching.process_owner)?;
        let resident = context
            .catalog
            .ledger
            .residents
            .iter()
            .find(|resident| resident.resident_id == matching.resident_id)
            .ok_or(ServiceError::Unavailable)?;
        let expected = allocation(&context.catalog.ledger, resident)?;
        if let Some(original) = original {
            if !original_reservations(original, &expected) {
                return Err(ServiceError::Conflict);
            }
        } else if expected.reservations != reservations {
            return Err(ServiceError::Conflict);
        }
        context.transaction.commit().await.map_err(database)?;
        Ok(expected.resident_id)
    }
    /// Protects one exact persisted local inference before any kernel request is dispatched.
    /// Current caller authority is independent from the resident's original loading assignment.
    pub async fn engine_inference(
        &self,
        binding: &EngineRequestBinding,
        request: &ironloom_models::factory::InferenceRequest,
        residency: &ironloom_models::factory::Residency,
    ) -> Result<EngineLoadAdmission, ServiceError> {
        if request.assignment_id != binding.claim.assignment_id
            || request.worker_id != binding.worker_id
            || request.selection != binding.load.selection
            || request.engine_options.as_ref() != Some(&binding.load.options)
        {
            return Err(ServiceError::Conflict);
        }
        let mut context = self.checked_engine_context(binding).await?;
        if context
            .catalog
            .loads
            .iter()
            .any(|load| load.dispatched_inferences.contains(&request.inference_id))
        {
            return Err(ServiceError::Conflict);
        }
        let original = context
            .transaction
            .inference_record(&request.inference_id)
            .await
            .map_err(database)?;
        if original.request != value(request)?
            || original.worker != binding.worker_id
            || original.node != binding.claim.node_id
            || original.instance != binding.claim.instance
            || original.fence != binding.claim.fence
            || original.state != ironloom_storage::postgres::requests::InferenceState::Running
        {
            return Err(ServiceError::Conflict);
        }
        let load = context
            .catalog
            .loads
            .iter()
            .find(|load| load.resident_id == residency.resident_id)
            .ok_or(ServiceError::Conflict)?;
        let key = LoadRecord::selection_key(
            &binding.load,
            &context.binding.inventory_id,
            &context.binding.weights,
            &context.binding.tokenizer,
            &context.binding.template,
        )
        .map_err(ServiceError::Validation)?;
        let resident = context
            .catalog
            .ledger
            .residents
            .iter()
            .find(|resident| {
                resident.resident_id == residency.resident_id
                    && resident.key == key
                    && resident.owner.node_id == binding.claim.node_id
                    && resident.owner.instance == binding.claim.instance
            })
            .ok_or(ServiceError::Conflict)?;
        super::ownership::require_current(&load.process_owner)?;
        if load.key().map_err(ServiceError::Validation)? != key
            || residency.draft != binding.load.options.draft
            || residency.selection.model_id != binding.load.selection.model_id
            || residency.selection.revision != binding.load.selection.revision
            || residency.selection.checkpoint_hash != binding.load.selection.checkpoint_hash
            || residency.selection.quantization != binding.load.selection.quantization
            || residency.selection.engine != binding.load.selection.engine
            || residency.selection.devices != binding.load.selection.devices
        {
            return Err(ServiceError::Conflict);
        }
        let admission = allocation(&context.catalog.ledger, resident)?;
        let reserved = admission
            .reservations
            .iter()
            .try_fold(0_u64, |sum, claim| sum.checked_add(claim.bytes.get()))
            .ok_or(ServiceError::Unavailable)?;
        if residency.reserved_bytes.get() != reserved {
            return Err(ServiceError::Conflict);
        }
        let now = Counter::new(
            context
                .transaction
                .database_time_ms()
                .await
                .map_err(database)?,
        );
        let ledger = context
            .catalog
            .ledger
            .begin_inference(
                &admission.resident_id,
                &admission.owner,
                request.inference_id.clone(),
                now,
            )
            .map_err(|_| ServiceError::Conflict)?;
        let mut loads = context.catalog.loads.clone();
        loads
            .iter_mut()
            .find(|load| load.resident_id == admission.resident_id)
            .ok_or(ServiceError::Conflict)?
            .dispatched_inferences
            .push(request.inference_id.clone());
        let catalog = ResourceCatalog::new(ResourceCatalogData { ledger, loads })
            .map_err(ServiceError::Validation)?;
        self.commit_engine_resource_catalog(
            context,
            binding,
            &catalog,
            None,
            admission.owner.expires_at_ms,
        )
        .await?;
        Ok(admission)
    }
    /// Admits an idle unload without releasing reservations before actual engine/helper stop.
    /// A repeated attempt may continue the same Unloading resident; it never adopts another owner.
    pub async fn engine_unload(
        &self,
        binding: &EngineRequestBinding,
        residency: &ironloom_models::factory::Residency,
    ) -> Result<EngineLoadAdmission, ServiceError> {
        let mut context = self.checked_engine_context(binding).await?;
        let key = LoadRecord::selection_key(
            &binding.load,
            &context.binding.inventory_id,
            &context.binding.weights,
            &context.binding.tokenizer,
            &context.binding.template,
        )
        .map_err(ServiceError::Validation)?;
        let resident = context
            .catalog
            .ledger
            .residents
            .iter()
            .find(|resident| {
                resident.resident_id == residency.resident_id
                    && resident.key == key
                    && resident.owner.node_id == binding.claim.node_id
                    && resident.owner.instance == binding.claim.instance
            })
            .ok_or(ServiceError::Conflict)?;
        let now = Counter::new(
            context
                .transaction
                .database_time_ms()
                .await
                .map_err(database)?,
        );
        let load = context
            .catalog
            .loads
            .iter()
            .find(|load| load.resident_id == resident.resident_id)
            .ok_or(ServiceError::Conflict)?;
        super::ownership::require_current(&load.process_owner)?;
        if residency.active_requests.get() != 0
            || !resident.active.is_empty()
            || resident.owner.expires_at_ms <= now
        {
            return Err(ServiceError::Conflict);
        }
        let admission = allocation(&context.catalog.ledger, resident)?;
        if resident.state == ResidentState::Unloading {
            context.transaction.commit().await.map_err(database)?;
            return Ok(admission);
        }
        let ledger = context
            .catalog
            .ledger
            .unloading(&admission.resident_id, &admission.owner, now)
            .map_err(|_| ServiceError::Conflict)?;
        let catalog = ResourceCatalog::new(ResourceCatalogData {
            ledger,
            loads: context.catalog.loads.clone(),
        })
        .map_err(ServiceError::Validation)?;
        self.commit_engine_resource_catalog(
            context,
            binding,
            &catalog,
            None,
            admission.owner.expires_at_ms,
        )
        .await?;
        Ok(admission)
    }

    /// Returns only selected canonical pools from the cached authorized catalog, without probes.
    pub async fn engine_resources(
        &self,
        binding: &EngineRequestBinding,
        engine: &EngineIdentity,
    ) -> Result<Vec<DeviceResourceObservation>, ServiceError> {
        if binding.load.selection.engine.as_ref() != Some(engine) {
            return Err(ServiceError::Conflict);
        }
        let context = self.checked_engine_context(binding).await?;
        let selected: BTreeSet<_> = binding
            .load
            .selection
            .devices
            .iter()
            .map(|device| device.parent_id.as_ref().unwrap_or(&device.device_id))
            .collect();
        let observations = context
            .catalog
            .ledger
            .pools
            .iter()
            .filter(|pool| selected.contains(&pool.device_id))
            .map(|pool| {
                ironloom_models::factory::DeviceResourceObservation::new(
                    ironloom_models::factory::DeviceResourceObservationData {
                        device_id: pool.device_id.clone(),
                        total_bytes: pool.total_bytes,
                        used_bytes: pool.used_bytes,
                        external_used_bytes: pool.external_used_bytes,
                        observed_at_ms: pool.observed_at_ms,
                    },
                )
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(ServiceError::Validation)?;
        if observations.len() != selected.len() {
            return Err(ServiceError::Unavailable);
        }
        context.transaction.commit().await.map_err(database)?;
        Ok(observations)
    }
    async fn commit_engine_resource_catalog(
        &self,
        mut context: Context,
        binding: &EngineRequestBinding,
        next: &ResourceCatalog,
        new_demand: Option<&[PoolDemand]>,
        original_owner_expires: Counter,
    ) -> Result<(), ServiceError> {
        self.append_resource_catalog(&mut context.transaction, context.previous, next)
            .await?;
        // Keep the original transaction and request. The append can wait after any of the
        // initial current-grant checks; no new context, request, selection or reservation is made.
        let run = stored_run(
            context
                .transaction
                .get("assignment", &actor(binding.claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?,
            &binding.claim.assignment_id,
        )?;
        self.role_authority(&binding.claim, &run).await?;
        self.require_worker(
            &run.operator_id,
            &binding.worker_id,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        let source = self
            .source_access(
                &binding.session,
                Some(&run.project_id),
                &context.model.source.host,
            )
            .await?;
        let (global, project) = self.configuration_records(Some(&run.project_id)).await?;
        let current = actor(&hex::encode(Sha256::digest(
            serde_json::to_vec(&(&global, &project, &source.binding, &binding.load))
                .map_err(|_| ServiceError::Unavailable)?,
        )))?;
        if source.binding != context.source_binding || current != binding.configuration_binding {
            return Err(ServiceError::Conflict);
        }
        if let Some(demand) = new_demand {
            for request in demand {
                require_current_observer(
                    &mut context.transaction,
                    &context.catalog,
                    &request.device_id,
                )
                .await?;
            }
        }
        let now = Counter::new(
            context
                .transaction
                .database_time_ms()
                .await
                .map_err(database)?,
        );
        if original_owner_expires <= now {
            return Err(ServiceError::Conflict);
        }
        if let Some(demand) = new_demand {
            // The untouched pre-reservation ledger excludes this candidate; its exact demand
            // must remain eligible at final DB time, without double-counting its staged claims.
            context
                .catalog
                .ledger
                .check_capacity(demand, now)
                .map_err(|_| ServiceError::Conflict)?;
        }
        context.transaction.commit().await.map_err(database)
    }

    async fn checked_engine_context(
        &self,
        binding: &EngineRequestBinding,
    ) -> Result<Context, ServiceError> {
        let context = self
            .engine_context(&Origin {
                session: &binding.session,
                claim: &binding.claim,
                worker: &binding.worker_id,
                role: &binding.role_id,
            })
            .await?;
        if context.load != binding.load
            || context.configuration_binding != binding.configuration_binding
        {
            return Err(ServiceError::Conflict);
        }
        Ok(context)
    }
    async fn engine_context(&self, origin: &Origin<'_>) -> Result<Context, ServiceError> {
        let original = stored_run(
            self.store
                .get("assignment", &actor(origin.claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?,
            &origin.claim.assignment_id,
        )?;
        let mut transaction = self
            .store
            .resource_admission(&original.conversation_id, origin.claim)
            .await
            .map_err(database)?;
        if !transaction
            .session_active(&origin.session.operator_id, &origin.session.session_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        let run = stored_run(
            transaction
                .get("assignment", &actor(origin.claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?,
            &origin.claim.assignment_id,
        )?;
        if run.conversation_id != original.conversation_id
            || run.project_id != original.project_id
            || run.operator_id != origin.session.operator_id
            || run.origin_session != *origin.session
            || run.owner_node != self.infrastructure.node_id
            || !matches!(run.state, ExecutionState::Queued | ExecutionState::Running)
            || run.pause_requested
            || !run.next_roles.contains(origin.role)
        {
            return Err(forbidden());
        }
        self.role_authority(origin.claim, &run).await?;
        self.require_worker(
            &run.operator_id,
            origin.worker,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        let dialog = transaction
            .get("role_dialog", &actor(origin.worker.as_str())?)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        let dialog_body: crate::backend::roles::RoleDialog =
            serde_json::from_value(dialog.body).map_err(|_| ServiceError::Unavailable)?;
        if dialog.project.as_ref() != Some(&run.project_id)
            || dialog.assignment.as_ref() != Some(&run.assignment_id)
            || dialog_body.worker_id != *origin.worker
            || dialog_body.assignment_id != run.assignment_id
            || dialog_body.role_id != *origin.role
        {
            return Err(forbidden());
        }
        let snapshot = conversations::stored_snapshot(
            transaction
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?,
            &run.conversation_id,
        )?;
        if snapshot.active_assignment_id.as_ref() != Some(&run.assignment_id)
            || snapshot.session.active_turn_id.as_ref() != Some(&run.turn_id)
            || !snapshot.pending_questions.is_empty()
        {
            return Err(ServiceError::Conflict);
        }
        let (global, project) = self.configuration_records(Some(&run.project_id)).await?;
        let current = self
            .effective_configuration(
                &run.operator_id,
                Some(&run.project_id),
                global.as_ref(),
                project.as_ref(),
                None,
            )
            .await?;
        let (configured, profile) =
            ironloom_supervisor::workflow::configured_role(&run.roles, &run.models, origin.role)
                .map_err(ServiceError::Validation)?;
        let (current_role, current_profile) = ironloom_supervisor::workflow::configured_role(
            &current.roles,
            &current.models,
            origin.role,
        )
        .map_err(ServiceError::Validation)?;
        if configured != current_role
            || profile != current_profile
            || !self.infrastructure.providers.contains(&profile.provider)
            || !profile
                .engine
                .as_ref()
                .is_some_and(|engine| self.infrastructure.engines.contains(engine))
        {
            return Err(ServiceError::Conflict);
        }
        let binding = profile
            .local_binding
            .clone()
            .ok_or(ServiceError::Unavailable)?;
        let inventory_record = transaction
            .get("inventory", &binding.inventory_id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        if inventory_record.project.is_some() || inventory_record.assignment.is_some() {
            return Err(ServiceError::Unavailable);
        }
        let inventory: ModelInventoryItem = read(inventory_record.body)?;
        if inventory.inventory_id != binding.inventory_id
            || inventory.verification != ModelVerification::Verified
            || !inventory.transfer_complete
            || !inventory.storage_available
            || inventory.model.source.access != ironloom_models::factory::SourceAccess::Accessible
        {
            return Err(ServiceError::Unavailable);
        }
        let manifest_record = transaction
            .get("inventory_files", &binding.inventory_id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        if manifest_record.project.is_some() || manifest_record.assignment.is_some() {
            return Err(ServiceError::Unavailable);
        }
        let manifest: InventoryFiles =
            serde_json::from_value(manifest_record.body).map_err(|_| ServiceError::Unavailable)?;
        if manifest.inventory_id != inventory.inventory_id
            || manifest.source != inventory.model.source
            || inventory.verified_manifest_hash.as_ref() != Some(&manifest.manifest_hash)
            || inventory.model.source.checksum.as_ref() != Some(&manifest.manifest_hash)
            || manifest.files.is_empty()
        {
            return Err(ServiceError::Unavailable);
        }
        for path in binding
            .weights
            .iter()
            .chain(binding.tokenizer.iter())
            .chain(binding.template.iter())
        {
            let selected = manifest
                .files
                .iter()
                .find(|file| &file.path == path)
                .ok_or(ServiceError::Unavailable)?;
            if selected.bytes.is_none()
                || selected.sha256.is_none()
                || !matches!(
                    selected.checksum_provenance,
                    ironloom_models::factory::FileChecksumProvenance::Computed
                        | ironloom_models::factory::FileChecksumProvenance::PublisherVerified
                )
            {
                return Err(ServiceError::Unavailable);
            }
        }
        let source = self
            .source_access(
                origin.session,
                Some(&run.project_id),
                &inventory.model.source.host,
            )
            .await?;
        let (previous, catalog) = resource_state(&mut transaction).await?;
        let local = self
            .current_local_resources(&mut transaction, &catalog)
            .await?;
        let mut canonical = Vec::new();
        let mut placements = Vec::new();
        for device in &local.devices {
            if matches!(device.placement.address, NativeAddress::HostMemory) {
                continue;
            }
            let mapping = catalog
                .ledger
                .devices
                .iter()
                .find(|mapping| {
                    mapping.evidence.view_id == device.placement.device.device_id
                        && mapping.evidence.host_id == device.placement.device.host_id
                        && mapping.evidence.hardware_key == device.placement.device.hardware_key
                        && mapping.evidence.scope == device.scope
                        && mapping.evidence.parent_id == device.placement.device.parent_id
                })
                .ok_or(ServiceError::Unavailable)?;
            if local.registered.is_some()
                && !local
                    .policies
                    .iter()
                    .any(|policy| policy.device_id == mapping.pool_id)
            {
                continue;
            }
            let raw = &device.placement.device;
            let identity = ironloom_models::factory::DeviceIdentity::new(DeviceIdentityData {
                device_id: if raw.parent_id.is_some() {
                    raw.device_id.clone()
                } else {
                    mapping.pool_id.clone()
                },
                host_id: raw.host_id.clone(),
                parent_id: raw.parent_id.as_ref().map(|_| mapping.pool_id.clone()),
                hardware_key: raw.hardware_key.clone(),
                reconciled: true,
            })
            .map_err(ServiceError::Validation)?;
            if !canonical
                .iter()
                .any(|existing: &DeviceIdentity| existing.device_id == identity.device_id)
            {
                placements.push(NativePlacement {
                    device: identity.clone(),
                    address: device.placement.address.clone(),
                });
                canonical.push(identity);
            }
        }
        let permitted = ironloom_config::team::permitted_devices(
            profile,
            Some(configured),
            &current.device_preferences,
            &canonical,
        );
        let selected: Vec<_> = canonical
            .into_iter()
            .filter(|device| permitted.contains(&device.device_id))
            .collect();
        let load = ironloom_supervisor::local_models::selection(
            configured,
            profile,
            &inventory.inventory_id,
            &inventory.model,
            &manifest.manifest_hash,
            &selected,
        )
        .map_err(ServiceError::Validation)?;
        // The initial concrete drivers expose one exact native placement; a multi-device group is
        // not replaced by the first device or treated as a sum of capacities.
        if selected.len() != 1 {
            return Err(ServiceError::Unavailable);
        }
        let placement = placements
            .into_iter()
            .find(|placement| placement.device == selected[0])
            .ok_or(ServiceError::Unavailable)?;
        let capabilities = local
            .engines
            .iter()
            .find(|engine| Some(&engine.engine) == profile.engine.as_ref())
            .cloned()
            .ok_or(ServiceError::Unavailable)?;
        let configuration_binding = actor(&hex::encode(Sha256::digest(
            serde_json::to_vec(&(&global, &project, &source.binding, &load))
                .map_err(|_| ServiceError::Unavailable)?,
        )))?;
        transaction.require_live().await.map_err(database)?;
        Ok(Context {
            transaction,
            previous,
            catalog,
            load,
            binding,
            model: inventory.model.clone(),
            files: manifest.files,
            source_binding: source.binding,
            configuration_binding,
            capabilities,
            placement,
        })
    }
}

/// Returns the exact currently retained claims for one original residency owner.
pub(super) fn allocation(
    ledger: &ResourceLedger,
    resident: &ironloom_policy::resources::ledger::ResidentRecord,
) -> Result<EngineLoadAdmission, ServiceError> {
    let reservations: Vec<_> = resident
        .reservations
        .iter()
        .map(|id| {
            ledger
                .reservations
                .iter()
                .find(|claim| &claim.reservation_id == id)
                .cloned()
                .ok_or(ServiceError::Unavailable)
        })
        .collect::<Result<_, _>>()?;
    Ok(EngineLoadAdmission {
        resident_id: resident.resident_id.clone(),
        owner: resident.owner.clone(),
        reservations,
    })
}

/// Accepts only the same original immutable reservation scope and a stored deadline advance.
pub(super) fn original_reservations(
    original: &EngineLoadAdmission,
    current: &EngineLoadAdmission,
) -> bool {
    original.resident_id == current.resident_id
        && original.owner.node_id == current.owner.node_id
        && original.owner.instance == current.owner.instance
        && original.owner.fence == current.owner.fence
        && original.owner.expires_at_ms <= current.owner.expires_at_ms
        && original.reservations.len() == current.reservations.len()
        && original
            .reservations
            .iter()
            .zip(&current.reservations)
            .all(|(previous, current)| {
                if previous.expires_at_ms != original.owner.expires_at_ms {
                    return false;
                }
                let mut renewed = (**previous).clone();
                renewed.expires_at_ms = current.expires_at_ms;
                renewed == **current
            })
}

/// Uses the same selected-pool demand for actual reservation and non-admitting wake checks.
pub(super) fn capacity_demand(
    load: &EngineLoadRequest,
    requirements: &EngineRequirements,
) -> Result<PoolDemand, ServiceError> {
    if requirements.compatibility != Compatibility::Supported || load.selection.devices.len() != 1 {
        return Err(ServiceError::Unavailable);
    }
    let device = &load.selection.devices[0];
    Ok(PoolDemand {
        device_id: device
            .parent_id
            .as_ref()
            .unwrap_or(&device.device_id)
            .clone(),
        bytes: requirements
            .reservation_bytes(load.options.memory_allowance_bytes)
            .ok_or(ServiceError::Unavailable)?
            .get(),
        concurrency: load.options.concurrency.get(),
    })
}

impl FactoryBackend {
    /// Finds only an idle Ready original owned selection; this is a non-admitting wake hint.
    pub(crate) async fn resource_wait_ready_resident(
        &self,
        load: &EngineLoadRequest,
        binding: &ironloom_config::factory::LocalModelBinding,
    ) -> Result<Option<ResidentModelId>, ServiceError> {
        let key = LoadRecord::selection_key(
            load,
            &binding.inventory_id,
            &binding.weights,
            &binding.tokenizer,
            &binding.template,
        )
        .map_err(ServiceError::Validation)?;
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (_, catalog) = resource_state(&mut transaction).await?;
        let now = Counter::new(transaction.database_time_ms().await.map_err(database)?);
        let ready = catalog
            .ledger
            .residents
            .iter()
            .find(|resident| {
                resident.key == key
                    && resident.state == ResidentState::Ready
                    && resident.active.is_empty()
                    && resident.owner.node_id == self.infrastructure.node_id
                    && resident.owner.expires_at_ms > now
                    && catalog.loads.iter().any(|original| {
                        original.resident_id == resident.resident_id
                            && super::ownership::require_current(&original.process_owner).is_ok()
                    })
            })
            .map(|resident| resident.resident_id.clone());
        transaction.commit().await.map_err(database)?;
        Ok(ready)
    }

    /// Reads central capacity only; this creates no reservation, claim or execution authority.
    pub(in crate::backend) async fn resource_wait_capacity(
        &self,
        load: &EngineLoadRequest,
        requirements: &EngineRequirements,
        registered: bool,
    ) -> Result<(Counter, Result<(), AdmissionFailure>, bool), ServiceError> {
        let demand = capacity_demand(load, requirements)?;
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (revision, catalog) = resource_state(&mut transaction).await?;
        let now = Counter::new(transaction.database_time_ms().await.map_err(database)?);
        let expired = catalog.ledger.pools.iter().any(|pool| {
            pool.device_id == demand.device_id
                && now
                    .get()
                    .checked_sub(pool.observed_at_ms.get())
                    .is_none_or(|age| age > pool.max_age_ms.get())
        });
        let missing = observation_missing(
            &mut transaction,
            &catalog,
            &demand.device_id,
            registered,
            now.get(),
        )
        .await?;
        let result = if missing {
            Err(AdmissionFailure::Unknown)
        } else {
            catalog.ledger.check_capacity(&[demand], now)
        };
        transaction.commit().await.map_err(database)?;
        Ok((
            Counter::new(revision.ok_or(ServiceError::Unavailable)?),
            result,
            expired || missing,
        ))
    }
}

// Called only after the exact configured demand/authority has been established.
async fn observation_missing(
    transaction: &mut ResourceTransaction,
    catalog: &ResourceCatalogData,
    pool: &DeviceId,
    registered: bool,
    now: u64,
) -> Result<bool, ServiceError> {
    use ironloom_storage::postgres::resource_observers::ObserverPressure;
    let hosts = catalog
        .ledger
        .devices
        .iter()
        .filter(|mapping| mapping.pool_id == *pool)
        .map(|mapping| mapping.evidence.host_id.clone())
        .collect::<BTreeSet<_>>();
    if hosts.is_empty() {
        return Err(ServiceError::Conflict);
    }
    let mut current = false;
    for host in hosts {
        match transaction
            .resource_observer_pressure(&host, pool)
            .await
            .map_err(database)?
        {
            ObserverPressure::Absent if registered => return Ok(true),
            ObserverPressure::Absent => {}
            ObserverPressure::Missing => return Ok(true),
            ObserverPressure::Current => current = true,
        }
    }
    let pool = catalog
        .ledger
        .pools
        .iter()
        .find(|record| record.device_id == *pool)
        .ok_or(ServiceError::Conflict)?;
    Ok(current
        && now
            .checked_sub(pool.observed_at_ms.get())
            .is_none_or(|age| age > pool.max_age_ms.get()))
}

// Registered hosts never substitute historical pressure or an unowned fallback for a NEW fit.
async fn require_current_observer(
    transaction: &mut ResourceTransaction,
    catalog: &ResourceCatalogData,
    pool: &DeviceId,
) -> Result<(), ServiceError> {
    let hosts = catalog
        .ledger
        .devices
        .iter()
        .filter(|mapping| mapping.pool_id == *pool)
        .map(|mapping| mapping.evidence.host_id.clone())
        .collect::<BTreeSet<_>>();
    if hosts.is_empty() {
        return Err(ServiceError::Conflict);
    }
    for host in hosts {
        transaction
            .resource_observer_current(&host, pool)
            .await
            .map_err(database)?;
    }
    Ok(())
}

#[cfg(test)]
mod owned_reservation_tests {
    use super::*;
    fn admission(deadline: u64) -> EngineLoadAdmission {
        EngineLoadAdmission {
            resident_id: ResidentModelId::new("resident").unwrap(),
            owner: ResidentOwner {
                node_id: NodeId::new("node").unwrap(),
                instance: ActorId::new("instance").unwrap(),
                fence: Counter::new(7),
                expires_at_ms: Counter::new(deadline),
            },
            reservations: vec![
                serde_json::from_value(serde_json::json!({
                    "reservation_id":"reservation","authority_id":"installation","node_id":"node",
                    "device_id":"physical-pool","partition_id":null,"fence":"7","bytes":"60",
                    "concurrency":"1","expires_at_ms":deadline.to_string()
                }))
                .unwrap(),
            ],
        }
    }
    #[test]
    fn deadline_renewal_never_changes_original_generation_or_reserved_physical_scope() {
        let original = admission(100);
        let current = admission(200);
        assert!(original_reservations(&original, &current));
        assert!(
            !original_reservations(&current, &original),
            "a caller cannot invent a later deadline"
        );
        let mut changed = current.clone();
        changed.owner.instance = ActorId::new("replacement").unwrap();
        assert!(!original_reservations(&original, &changed));
        changed = current.clone();
        changed.owner.fence = Counter::new(8);
        assert!(!original_reservations(&original, &changed));
        changed = current.clone();
        changed.resident_id = ResidentModelId::new("replacement").unwrap();
        assert!(!original_reservations(&original, &changed));
        for (field, value) in [
            ("reservation_id", "replacement"),
            ("authority_id", "other-installation"),
            ("node_id", "other-node"),
            ("device_id", "other-pool"),
            ("partition_id", "other-partition"),
            ("fence", "8"),
            ("bytes", "59"),
            ("concurrency", "2"),
        ] {
            let mut changed = current.clone();
            let mut reservation = serde_json::to_value(&changed.reservations[0]).unwrap();
            reservation[field] = serde_json::json!(value);
            changed.reservations[0] = serde_json::from_value(reservation).unwrap();
            assert!(
                !original_reservations(&original, &changed),
                "changed {field} cannot borrow original authority"
            );
        }
    }
}
