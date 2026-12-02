//! Current canonical resource catalog and claimed-role local execution authority.
use super::*;
mod authority;
mod callbacks;
mod changes;
mod eviction;
#[cfg(target_os = "linux")]
mod helpers;
mod lifecycle;
mod observations;
mod ownership;
mod state;
mod templates;
pub use authority::EngineLoadAdmission;
pub(crate) use authority::EngineReservation;
pub use callbacks::EngineCallbacks;
pub(crate) use callbacks::InferenceAdmission;
#[cfg(target_os = "linux")]
pub use helpers::EngineHelperPolicy;
use ironloom_core::validation::ValidationErrors;
use ironloom_models::{
    devices::native::{DeviceView, NativeAddress, NativeObserverDescriptor},
    engines::runtime::NativePlacement,
    factory::{DeviceResourceObservation, EngineCapabilities, EngineLoadRequest},
};
use ironloom_policy::resources::{
    identity::{DeviceEvidence, HardwareScope, reconcile},
    ledger::{PoolRecord, ResourceLedger, ResourceLedgerData},
};
use ironloom_storage::postgres::{dispatch::DispatchLease, resources::ResourceTransaction};
pub use observations::ResourceObserverOwner;
use state::{ResourceCatalog, ResourceCatalogData};

/// Explicit infrastructure policy for an enabled physical pool; device preferences are not capacity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PoolPolicy {
    /// Discovered view whose canonical parent receives this policy.
    pub device_id: DeviceId,
    /// Reserved memory margin for unrelated pressure and allocation overhead.
    pub headroom_bytes: Counter,
    /// Shared concurrent-request limit across all engines and aliases.
    pub concurrency: Counter,
    /// Maximum acceptable observation age for new admission to this pool.
    pub observation_max_age_ms: Counter,
}
#[derive(Clone)]
struct BoundDevice {
    placement: NativePlacement,
    observation: DeviceResourceObservation,
    scope: HardwareScope,
}
/// Inert trusted local bindings. Construction reads no hardware or model contents and starts nothing.
/// A new discovery snapshot requires a new binding and current durable reconciliation before use.
#[derive(Clone)]
pub struct LocalResources {
    root: PathBuf,
    engines: Vec<EngineCapabilities>,
    devices: Vec<BoundDevice>,
    policies: Vec<PoolPolicy>,
    owner_lease_ms: Counter,
    registered: Option<NativeObserverDescriptor>,
}
impl LocalResources {
    /// Returns only already-bound driver metadata; never discovers or probes an engine.
    pub(super) fn assessment_capabilities(
        &self,
        engine: &EngineIdentity,
    ) -> Option<&EngineCapabilities> {
        self.engines.iter().find(|item| &item.engine == engine)
    }
    /// Retains only the profile’s explicitly enabled device observations, without reserving them.
    pub(super) fn assessment_devices(
        &self,
        profile: &ModelProfileConfiguration,
        preferences: &[ironloom_config::factory::DevicePreference],
    ) -> Vec<DeviceResourceObservation> {
        self.devices
            .iter()
            .filter(|item| {
                profile
                    .device_bindings
                    .contains(&item.placement.device.device_id)
                    && preferences.iter().any(|preference| {
                        preference.device_id == item.placement.device.device_id
                            && preference.enabled
                    })
            })
            .map(|item| item.observation.clone())
            .collect()
    }
    /// Binds an existing model root, explicitly selected engine/device metadata and resource policy.
    /// Unknown observations stay unknown; no engine/device/default provider is selected here.
    pub fn new(
        root: PathBuf,
        engines: Vec<EngineCapabilities>,
        devices: Vec<DeviceView>,
        policies: Vec<PoolPolicy>,
        owner_lease_ms: Counter,
    ) -> Result<Self, ServiceError> {
        if !root.is_absolute()
            || owner_lease_ms.get() == 0
            || policies.iter().any(|policy| {
                policy.concurrency.get() == 0 || policy.observation_max_age_ms.get() == 0
            })
        {
            return Err(ServiceError::Validation(ValidationErrors::field(
                "resources",
                "invalid_configuration",
            )));
        }
        let root = root.canonicalize().map_err(|_| ServiceError::Unavailable)?;
        if !root.is_dir() {
            return Err(ServiceError::Unavailable);
        }
        let mut bound = Vec::new();
        for view in devices {
            if view.resources.device_id != view.identity.device_id {
                return Err(ServiceError::Conflict);
            }
            let scope = match &view.address {
                NativeAddress::Cuda { .. } => HardwareScope::Global,
                NativeAddress::Metal { .. } | NativeAddress::HostMemory => HardwareScope::Host,
            };
            if view.identity.hardware_key
                != view
                    .address
                    .hardware_key()
                    .map_err(|_| ServiceError::Conflict)?
            {
                return Err(ServiceError::Conflict);
            }
            bound.push(BoundDevice {
                placement: NativePlacement {
                    device: view.identity,
                    address: view.address,
                },
                observation: view.resources,
                scope,
            });
        }
        if engines.iter().enumerate().any(|(index, item)| {
            engines[..index]
                .iter()
                .any(|previous| previous.engine == item.engine)
        }) || bound
            .iter()
            .map(|item| &item.placement.device.device_id)
            .collect::<BTreeSet<_>>()
            .len()
            != bound.len()
            || policies
                .iter()
                .map(|item| &item.device_id)
                .collect::<BTreeSet<_>>()
                .len()
                != policies.len()
        {
            return Err(ServiceError::Conflict);
        }
        Ok(Self {
            root,
            engines,
            devices: bound,
            policies,
            owner_lease_ms,
            registered: None,
        })
    }
    /// Binds immutable installed metadata; device mappings and explicit installation policy are
    /// resolved from their current durable records at each owning transaction boundary.
    /// Construction performs no probe, creates no pool and initializes no engine.
    pub fn registered(
        root: PathBuf,
        engines: Vec<EngineCapabilities>,
        descriptor: NativeObserverDescriptor,
        owner_lease_ms: Counter,
    ) -> Result<Self, ServiceError> {
        let mut value = Self::new(root, engines, vec![], vec![], owner_lease_ms)?;
        value.registered = Some(descriptor);
        Ok(value)
    }
}
/// Original service-created role/load binding; browser input never supplies execution authority.
#[derive(Clone)]
pub struct EngineRequestBinding {
    /// Existing authenticated human session, never a newly minted engine identity.
    pub session: AuthenticatedSession,
    /// Exact original assignment/node/process/fence.
    pub claim: DispatchLease,
    /// Original worker with current assignment-scoped grants.
    pub worker_id: WorkerId,
    /// Exact configured role, rechecked before allocation and request dispatch.
    pub role_id: ActorId,
    /// Exact selected engine, checkpoint, options and placement; no fallback choices.
    pub load: EngineLoadRequest,
    /// Exact effective configuration and current source revision namespace captured by the service.
    pub configuration_binding: ActorId,
}
impl FactoryBackend {
    /// Adds already selected local execution bindings without discovery, loading or inference.
    pub fn with_local_resources(mut self, resources: Arc<LocalResources>) -> Self {
        self.local_resources = Some(resources);
        self
    }
    /// Borrows the immutable selected binding without introducing an unregistered fallback.
    pub(super) fn selected_local_resources(&self) -> Option<&Arc<LocalResources>> {
        self.local_resources
            .as_ref()
            .or_else(|| self.deferred_local_resources.get())
    }
    /// Distinguishes durable server bindings from the existing explicit fixture constructor.
    pub(super) fn registered_local_resources(&self) -> bool {
        self.deferred_resource_source
            || self
                .selected_local_resources()
                .is_some_and(|local| local.registered.is_some())
    }
    /// Projects canonical enrolled-host identities only; it never supplies allocation pressure.
    pub(super) fn configuration_catalog_devices(
        &self,
        catalog: Option<Record>,
        enrollment: Option<ironloom_storage::factory::NodeEnrollment>,
    ) -> Result<Vec<DeviceIdentity>, ServiceError> {
        let Some(descriptor) = self
            .selected_local_resources()
            .and_then(|local| local.registered.as_ref())
        else {
            // Pending packaged selection is not an execution fallback or discovered capacity.
            return Ok(vec![]);
        };
        let enrollment = enrollment.ok_or_else(forbidden)?;
        if enrollment.host_id != descriptor.host
            || enrollment.installation_id.as_str() != self.installation.as_str()
        {
            return Err(ServiceError::Conflict);
        }
        let Some(record) = catalog else {
            return Ok(vec![]);
        };
        let catalog: ResourceCatalog = read(record.body)?;
        if record.project.is_some()
            || record.assignment.is_some()
            || catalog.ledger.installation_id != self.installation
        {
            return Err(ServiceError::Unavailable);
        }
        let mut devices = BTreeMap::new();
        for mapping in catalog
            .ledger
            .devices
            .iter()
            .filter(|mapping| mapping.evidence.host_id == descriptor.host)
        {
            let raw = &mapping.evidence;
            let identity = DeviceIdentity::new(ironloom_models::factory::DeviceIdentityData {
                device_id: if raw.parent_id.is_some() {
                    raw.view_id.clone()
                } else {
                    mapping.pool_id.clone()
                },
                host_id: raw.host_id.clone(),
                parent_id: raw.parent_id.as_ref().map(|_| mapping.pool_id.clone()),
                hardware_key: raw.hardware_key.clone(),
                reconciled: true,
            })
            .map_err(ServiceError::Validation)?;
            if let Some(previous) = devices.insert(identity.device_id.clone(), identity.clone())
                && previous != identity
            {
                return Err(ServiceError::Conflict);
            }
        }
        Ok(devices.into_values().collect())
    }
    /// Reads device identity on the same already-authorized configuration command connection.
    pub(super) async fn configuration_batch_devices(
        &self,
        batch: &mut Batch,
    ) -> Result<Vec<DeviceIdentity>, ServiceError> {
        let enrollment = batch
            .node_enrollment(&self.infrastructure.node_id)
            .await
            .map_err(database)?;
        let catalog = batch.resource_catalog().await.map_err(database)?;
        self.configuration_catalog_devices(catalog, enrollment)
    }
    /// Holds the canonical registry while checking an installation configuration mutation.
    pub(super) async fn validate_configured_pool_policies(
        &self,
        batch: &mut Batch,
        policies: &[ironloom_config::factory::PoolPolicyConfiguration],
    ) -> Result<(), ServiceError> {
        let row = batch.resource_catalog().await.map_err(database)?;
        let catalog: Option<ResourceCatalog> = row.map(|row| read(row.body)).transpose()?;
        for policy in policies {
            let known = catalog.as_ref().is_some_and(|catalog| {
                catalog.ledger.devices.iter().any(|mapping| {
                    mapping.pool_id == policy.pool_id
                        && mapping.evidence.view_id == policy.pool_id
                        && mapping.evidence.parent_id.is_none()
                })
            });
            if !known {
                return Err(ServiceError::Validation(ValidationErrors::field(
                    "changes.pool_policies",
                    "canonical_root_pool_required",
                )));
            }
        }
        Ok(())
    }
    /// Applies only saved installation policy to already discovered physical pools.
    /// New/changed pools carry unknown pressure until the live mapped observer publishes; original
    /// allocations, residents and uncertain outcomes are retained unchanged.
    pub async fn prepare_registered_resource_policies(&self) -> Result<(), ServiceError> {
        let mut tx = self
            .store
            .resource_configuration()
            .await
            .map_err(database)?;
        let (previous, catalog) = resource_state(&mut tx).await?;
        let local = self.current_local_resources(&mut tx, &catalog).await?;
        if self
            .selected_local_resources()
            .is_none_or(|installed| installed.registered.is_none())
        {
            return Err(ServiceError::Unavailable);
        }
        let mut next = (*catalog).clone();
        let mut ledger = (*next.ledger).clone();
        for policy in &local.policies {
            let existing = ledger
                .pools
                .iter_mut()
                .find(|pool| pool.device_id == policy.device_id);
            if let Some(pool) = existing {
                if pool.headroom_bytes != policy.headroom_bytes
                    || pool.concurrency != policy.concurrency
                    || pool.max_age_ms != policy.observation_max_age_ms
                {
                    pool.headroom_bytes = policy.headroom_bytes;
                    pool.concurrency = policy.concurrency;
                    pool.max_age_ms = policy.observation_max_age_ms;
                    pool.total_bytes = None;
                    pool.used_bytes = None;
                    pool.external_used_bytes = None;
                    pool.observed_at_ms = Counter::new(0);
                }
            } else {
                ledger.pools.push(PoolRecord {
                    device_id: policy.device_id.clone(),
                    total_bytes: None,
                    used_bytes: None,
                    external_used_bytes: None,
                    observed_at_ms: Counter::new(0),
                    max_age_ms: policy.observation_max_age_ms,
                    headroom_bytes: policy.headroom_bytes,
                    concurrency: policy.concurrency,
                });
            }
        }
        next.ledger = ResourceLedger::new(ledger).map_err(ServiceError::Validation)?;
        let next = ResourceCatalog::new(next).map_err(ServiceError::Validation)?;
        if next == catalog {
            return tx.commit().await.map_err(database);
        }
        self.append_resource_catalog(&mut tx, previous, &next)
            .await?;
        tx.commit().await.map_err(database)
    }
    /// Reconciles a trusted discovery snapshot against enrolled physical-host identity and one
    /// durable capacity registry. Ambiguous identity never creates another physical pool.
    pub async fn reconcile_resource_catalog(
        &self,
        session: &AuthenticatedSession,
    ) -> Result<(), ServiceError> {
        self.authenticated(session).await?;
        let local = self
            .selected_local_resources()
            .ok_or(ServiceError::Unavailable)?;
        let enrollment = self
            .store
            .node_enrollment(&self.infrastructure.node_id)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if enrollment.installation_id.as_str() != self.installation.as_str() {
            return Err(forbidden());
        }
        let mut transaction = self.resource_management(session).await?;
        let (previous, catalog) = resource_state(&mut transaction).await?;
        let ledger = &catalog.ledger;
        let evidence: Vec<_> = local
            .devices
            .iter()
            .map(|view| DeviceEvidence {
                view_id: view.placement.device.device_id.clone(),
                host_id: view.placement.device.host_id.clone(),
                hardware_key: view.placement.device.hardware_key.clone(),
                scope: view.scope,
                parent_id: view.placement.device.parent_id.clone(),
            })
            .collect();
        let mut next = (**ledger).clone();
        next.devices = reconcile(&ledger.devices, &enrollment.host_id, &evidence)
            .map_err(|_| ServiceError::Conflict)?;
        let now = transaction.database_time_ms().await.map_err(database)?;
        let mut updated = BTreeSet::new();
        for policy in &local.policies {
            let mapping = next
                .devices
                .iter()
                .find(|item| {
                    item.evidence.view_id == policy.device_id && evidence.contains(&item.evidence)
                })
                .ok_or(ServiceError::Unavailable)?;
            if !updated.insert(mapping.pool_id.clone()) {
                return Err(ServiceError::Conflict);
            }
            let observations: Vec<_> = local
                .devices
                .iter()
                .filter(|view| {
                    view.placement.device.parent_id.is_none()
                        && next.devices.iter().any(|item| {
                            item.evidence.view_id == view.placement.device.device_id
                                && item.pool_id == mapping.pool_id
                        })
                })
                .collect();
            if observations.is_empty() {
                return Err(ServiceError::Unavailable);
            }
            let first = &observations[0].observation;
            if observations.iter().any(|view| {
                view.observation.total_bytes != first.total_bytes
                    || view.observation.used_bytes != first.used_bytes
                    || view.observation.external_used_bytes != first.external_used_bytes
            }) || first.observed_at_ms.get() > now
            {
                return Err(ServiceError::Conflict);
            }
            let record = PoolRecord {
                device_id: mapping.pool_id.clone(),
                total_bytes: first.total_bytes,
                used_bytes: first.used_bytes,
                external_used_bytes: first.external_used_bytes,
                observed_at_ms: first.observed_at_ms,
                max_age_ms: policy.observation_max_age_ms,
                headroom_bytes: policy.headroom_bytes,
                concurrency: policy.concurrency,
            };
            if let Some(existing) = next
                .pools
                .iter_mut()
                .find(|pool| pool.device_id == record.device_id)
            {
                // This inert configured snapshot may predate a physical stop. Policy changes
                // cannot replace the existing authoritative observation, even with a later
                // node timestamp. Only a revision-bound fresh capture may refresh pressure.
                existing.max_age_ms = record.max_age_ms;
                existing.headroom_bytes = record.headroom_bytes;
                existing.concurrency = record.concurrency;
            } else {
                next.pools.push(record);
            }
        }
        let next = ResourceLedger::new(next).map_err(ServiceError::Validation)?;
        let next = ResourceCatalog::new(ResourceCatalogData {
            ledger: next,
            loads: catalog.loads.clone(),
        })
        .map_err(ServiceError::Validation)?;
        self.append_resource_catalog(&mut transaction, previous, &next)
            .await?;
        self.require_resource_management(session).await?;
        transaction.commit().await.map_err(database)
    }
    async fn resource_management(
        &self,
        session: &AuthenticatedSession,
    ) -> Result<ResourceTransaction, ServiceError> {
        self.authenticated(session).await?;
        self.require_resource_management(session).await?;
        let mut transaction = self
            .store
            .resource_configuration()
            .await
            .map_err(database)?;
        if !transaction
            .session_active(&session.operator_id, &session.session_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        self.require_resource_management(session).await?;
        Ok(transaction)
    }
    /// Reads current canonical pool interests; no observation or admission is performed.
    pub(super) async fn resource_wait_pools(&self) -> Result<Vec<DeviceId>, ServiceError> {
        let mut tx = self.store.resource_observation().await.map_err(database)?;
        let (_, catalog) = resource_state(&mut tx).await?;
        let pools = catalog
            .ledger
            .pools
            .iter()
            .map(|pool| pool.device_id.clone())
            .collect();
        tx.commit().await.map_err(database)?;
        Ok(pools)
    }
    async fn require_resource_management(
        &self,
        session: &AuthenticatedSession,
    ) -> Result<(), ServiceError> {
        let management = Resource::new(ResourceData {
            kind: ResourceKind::Installation,
            id: self.installation.clone(),
            project_id: None,
        })
        .map_err(ServiceError::Validation)?;
        self.require(&session.operator_id, management, Permission::Manage)
            .await
    }
}
async fn resource_state(
    transaction: &mut ResourceTransaction,
) -> Result<(Option<u64>, ResourceCatalog), ServiceError> {
    let Some(record) = transaction.state().await.map_err(database)? else {
        return Ok((
            None,
            ResourceCatalog::new(ResourceCatalogData {
                ledger: ResourceLedgerData::empty(transaction.installation().clone())
                    .map_err(ServiceError::Validation)?,
                loads: vec![],
            })
            .map_err(ServiceError::Validation)?,
        ));
    };
    if record.project.is_some() || record.assignment.is_some() {
        return Err(ServiceError::Unavailable);
    }
    let catalog: ResourceCatalog = read(record.body)?;
    if catalog.ledger.installation_id != *transaction.installation() {
        return Err(ServiceError::Unavailable);
    }
    Ok((Some(record.revision), catalog))
}
