//! Fresh observations ordered by the existing catalog revision, never by two machines' clocks.
use super::*;
use ironloom_models::devices::native::{DeviceView, NativeDevices};
use ironloom_storage::postgres::resource_observers::{
    ObserverBinding, ObserverDeadline, ObserverTarget,
};
use sha2::{Digest, Sha256};

/// One service-owned readonly observer participant; viewers never acquire or renew this handle.
pub struct ResourceObserverOwner {
    claim: ObserverDeadline,
    lease: super::super::owner_lease::OwnerLease,
}
impl ResourceObserverOwner {
    /// Original immutable owner, not a replacement captured when an operation resumes.
    pub fn claim(&self) -> &ObserverDeadline {
        &self.claim
    }
    /// Waits for latched owner loss; late captures still have no publication authority.
    pub async fn lost(&self) {
        self.lease.lost().await
    }
    /// Releases only this exact host fence, after the caller stops starting new readonly captures.
    pub async fn finish(self, service: &FactoryBackend) -> Result<(), ServiceError> {
        let result = service
            .store
            .release_resource_observer(&self.claim)
            .await
            .map_err(database);
        self.lease.finish().await;
        result
    }
}

impl FactoryBackend {
    /// Resolves selected publication and installation policy on the existing owning connection.
    /// Historical discovery supplies identity/address only; allocation still needs mapped pressure.
    pub(super) async fn current_local_resources(
        &self,
        tx: &mut ResourceTransaction,
        catalog: &ResourceCatalogData,
    ) -> Result<Arc<LocalResources>, ServiceError> {
        let installed = self
            .local_resources
            .as_ref()
            .ok_or(ServiceError::Unavailable)?;
        let Some(descriptor) = &installed.registered else {
            return Ok(installed.clone());
        };
        let enrollment = tx
            .node_enrollment(&self.infrastructure.node_id)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if enrollment.host_id != descriptor.host
            || enrollment.installation_id.as_str() != self.installation.as_str()
        {
            return Err(ServiceError::Conflict);
        }
        let policies = tx
            .configuration_record(&configuration_key(None)?)
            .await
            .map_err(database)?
            .map(|record| configuration_record(record, None))
            .transpose()?
            .and_then(|state| state.changes.pool_policies.clone())
            .unwrap_or_default();
        let configuration = descriptor_configuration(descriptor)?;
        let publication = tx
            .resource_discovery(&descriptor.host, &configuration)
            .await
            .map_err(database)?;
        let views = if let Some((_, payload)) = publication {
            let snapshot: DiscoverySnapshot =
                serde_json::from_value(payload).map_err(|_| ServiceError::Unavailable)?;
            if snapshot.descriptor != *descriptor || snapshot.received_at_ms.get() == 0 {
                return Err(ServiceError::Conflict);
            }
            validate_discovery(descriptor, &snapshot.views)?;
            snapshot.views
        } else {
            vec![]
        };
        // Retain every actual view for exact capture validation, including unconfigured pools.
        // Only explicit canonical policies select publication/allocation interests below.
        let mut configured = Vec::new();
        for policy in policies {
            let Some(mapping) = catalog.ledger.devices.iter().find(|mapping| {
                mapping.pool_id == policy.pool_id
                    && mapping.evidence.view_id == policy.pool_id
                    && mapping.evidence.parent_id.is_none()
            }) else {
                continue;
            };
            if !views.iter().any(|view| {
                view.identity.parent_id.is_none()
                    && view.identity.host_id == descriptor.host
                    && view.identity.hardware_key == mapping.evidence.hardware_key
            }) {
                continue;
            }
            configured.push(PoolPolicy {
                device_id: policy.pool_id.clone(),
                headroom_bytes: policy.headroom_bytes,
                concurrency: policy.concurrency,
                observation_max_age_ms: policy.observation_max_age_ms,
            });
        }
        let mut resolved = LocalResources::new(
            installed.root.clone(),
            installed.engines.clone(),
            views,
            configured,
            installed.owner_lease_ms,
        )?;
        resolved.registered = Some(descriptor.clone());
        Ok(Arc::new(resolved))
    }
    /// Claims this installation's enrolled physical host and selected immutable observer.
    /// This starts only the common lease runner, never a device capture or polling loop.
    pub async fn start_resource_observer(
        &self,
        devices: &NativeDevices,
        instance: &ActorId,
    ) -> Result<ResourceObserverOwner, ServiceError> {
        let mut tx = self.store.resource_observation().await.map_err(database)?;
        let (_, catalog) = resource_state(&mut tx).await?;
        let binding = self
            .resource_observer_binding(&mut tx, devices, instance, &catalog)
            .await?;
        tx.commit().await.map_err(database)?;
        let claim = self
            .store
            .claim_resource_observer(
                &devices.descriptor().host,
                &binding,
                super::super::owner_lease::observer_ttl(),
            )
            .await
            .map_err(database)?
            .claim;
        let lease = self
            .owner_leases
            .acquire_observer(&self.store, &claim)
            .await?;
        Ok(ResourceObserverOwner { claim, lease })
    }
    /// Performs one readonly capture and publishes only under the exact current original fence.
    /// The caller chooses scheduling separately; this port never retries or substitutes a device.
    pub async fn refresh_owned_resource_catalog(
        &self,
        owner: &ResourceObserverOwner,
        devices: &NativeDevices,
    ) -> Result<(), ServiceError> {
        owner.lease.require_active()?;
        if owner.claim.binding.target == ObserverTarget::Discovery {
            return self.discover_owned_resource_catalog(owner, devices).await;
        }
        self.refresh_resource_capture(None, devices, Some(owner))
            .await
    }
    async fn resource_observer_binding(
        &self,
        tx: &mut ResourceTransaction,
        devices: &NativeDevices,
        instance: &ActorId,
        catalog: &ResourceCatalogData,
    ) -> Result<ObserverBinding, ServiceError> {
        let host = &devices.descriptor().host;
        let mapped = catalog
            .ledger
            .devices
            .iter()
            .any(|mapping| mapping.evidence.host_id == *host);
        let local = match self.local_resources.as_ref() {
            Some(_) => Some(self.current_local_resources(tx, catalog).await?),
            None => None,
        };
        let Some(local) = local.filter(|local| mapped && !local.policies.is_empty()) else {
            return Ok(ObserverBinding {
                node_id: self.infrastructure.node_id.clone(),
                instance: instance.clone(),
                configuration: discovery_configuration(devices)?,
                target: ObserverTarget::Discovery,
            });
        };
        let mut pools = BTreeSet::new();
        let mut views = Vec::new();
        for view in &local.devices {
            if view.placement.device.host_id != *host {
                return Err(ServiceError::Conflict);
            }
            let mapping = catalog
                .ledger
                .devices
                .iter()
                .find(|mapping| {
                    mapping.evidence.host_id == *host
                        && mapping.evidence.view_id == view.placement.device.device_id
                        && mapping.evidence.hardware_key == view.placement.device.hardware_key
                        && mapping.evidence.parent_id == view.placement.device.parent_id
                        && mapping.evidence.scope == view.scope
                })
                .ok_or(ServiceError::Conflict)?;
            if local.policies.iter().any(|policy| {
                policy.device_id == mapping.pool_id || policy.device_id == mapping.evidence.view_id
            }) {
                pools.insert(mapping.pool_id.clone());
            }
            views.push(mapping);
        }
        for policy in &local.policies {
            let mapping = views
                .iter()
                .find(|mapping| {
                    mapping.evidence.view_id == policy.device_id
                        || mapping.pool_id == policy.device_id
                })
                .ok_or(ServiceError::Conflict)?;
            let pool = catalog
                .ledger
                .pools
                .iter()
                .find(|pool| pool.device_id == mapping.pool_id)
                .ok_or(ServiceError::Conflict)?;
            if pool.headroom_bytes != policy.headroom_bytes
                || pool.concurrency != policy.concurrency
                || pool.max_age_ms != policy.observation_max_age_ms
            {
                return Err(ServiceError::Conflict);
            }
        }
        let policies = local
            .policies
            .iter()
            .map(|policy| {
                (
                    &policy.device_id,
                    policy.headroom_bytes,
                    policy.concurrency,
                    policy.observation_max_age_ms,
                )
            })
            .collect::<Vec<_>>();
        let configuration = actor(&hex::encode(Sha256::digest(
            serde_json::to_vec(&(devices.descriptor(), views, policies))
                .map_err(|_| ServiceError::Unavailable)?,
        )))?;
        Ok(ObserverBinding {
            node_id: self.infrastructure.node_id.clone(),
            instance: instance.clone(),
            configuration,
            target: ObserverTarget::Mapped {
                pools: pools.into_iter().collect(),
            },
        })
    }
    /// Reads only the immutable selected mapping/policy at an actual composition/capture boundary.
    /// Successful publication schedules from its real receipt; failures never refresh old pressure.
    pub(in crate::backend) async fn resource_observer_schedule(
        &self,
        devices: &NativeDevices,
        instance: &ActorId,
        received: bool,
    ) -> Result<(ObserverBinding, Option<std::time::Duration>), ServiceError> {
        let mut tx = self.store.resource_observation().await.map_err(database)?;
        let (_, catalog) = resource_state(&mut tx).await?;
        let binding = self
            .resource_observer_binding(&mut tx, devices, instance, &catalog)
            .await?;
        let now = tx.database_time_ms().await.map_err(database)?;
        let mut delay = None;
        for id in binding.target.pools() {
            let pool = catalog
                .ledger
                .pools
                .iter()
                .find(|pool| pool.device_id == *id)
                .ok_or(ServiceError::Conflict)?;
            let age = pool.max_age_ms.get();
            if age == 0 {
                return Err(ServiceError::Conflict);
            }
            let millis = if received {
                pool.observed_at_ms
                    .get()
                    .checked_add(age)
                    .ok_or(ServiceError::Conflict)?
                    .saturating_sub(now)
            } else {
                age
            };
            delay = Some(delay.map_or(millis, |previous: u64| previous.min(millis)));
        }
        let delay = delay.map(std::time::Duration::from_millis);
        tx.commit().await.map_err(database)?;
        Ok((binding, delay))
    }
    /// Captures initial metadata under the existing exact host owner without capacity defaults.
    /// Only canonical identities and a retained typed observation are published. No PoolRecord,
    /// reservation, new model operation or allocation pressure authority is created.
    pub async fn discover_owned_resource_catalog(
        &self,
        owner: &ResourceObserverOwner,
        devices: &NativeDevices,
    ) -> Result<(), ServiceError> {
        owner.lease.require_active()?;
        if owner.claim.binding.target != ObserverTarget::Discovery
            || owner.claim.binding.configuration != discovery_configuration(devices)?
        {
            return Err(ServiceError::Conflict);
        }
        let mut tx = self.store.resource_observation().await.map_err(database)?;
        let (revision, catalog) = resource_state(&mut tx).await?;
        if self
            .resource_observer_binding(&mut tx, devices, &owner.claim.binding.instance, &catalog)
            .await?
            != owner.claim.binding
        {
            return Err(ServiceError::Conflict);
        }
        tx.require_resource_capture(&devices.descriptor().host, Some(&owner.claim))
            .await
            .map_err(database)?;
        tx.commit().await.map_err(database)?;
        let views = devices
            .observe()
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        validate_discovery(devices.descriptor(), &views)?;
        owner.lease.require_active()?;
        let mut tx = self.store.resource_observation().await.map_err(database)?;
        let (current, catalog) = resource_state(&mut tx).await?;
        if current != revision
            || self
                .resource_observer_binding(
                    &mut tx,
                    devices,
                    &owner.claim.binding.instance,
                    &catalog,
                )
                .await?
                != owner.claim.binding
        {
            return Err(ServiceError::Conflict);
        }
        let evidence = views
            .iter()
            .map(|view| DeviceEvidence {
                view_id: view.identity.device_id.clone(),
                host_id: view.identity.host_id.clone(),
                hardware_key: view.identity.hardware_key.clone(),
                scope: match view.address {
                    NativeAddress::Cuda { .. } => HardwareScope::Global,
                    NativeAddress::Metal { .. } | NativeAddress::HostMemory => HardwareScope::Host,
                },
                parent_id: view.identity.parent_id.clone(),
            })
            .collect::<Vec<_>>();
        let mut ledger = (*catalog.ledger).clone();
        ledger.devices = reconcile(&ledger.devices, &devices.descriptor().host, &evidence)
            .map_err(|_| ServiceError::Conflict)?;
        let next = ResourceCatalog::new(ResourceCatalogData {
            ledger: ResourceLedger::new(ledger).map_err(ServiceError::Validation)?,
            loads: catalog.loads.clone(),
        })
        .map_err(ServiceError::Validation)?;
        let received_at_ms = Counter::new(tx.database_time_ms().await.map_err(database)?);
        let snapshot = DiscoverySnapshot {
            descriptor: devices.descriptor().clone(),
            views,
            received_at_ms,
        };
        self.append_resource_catalog_discovery(
            &mut tx,
            revision,
            &next,
            Some(&devices.descriptor().host),
        )
        .await?;
        tx.require_resource_capture(&devices.descriptor().host, Some(&owner.claim))
            .await
            .map_err(database)?;
        tx.publish_resource_discovery(
            &owner.claim,
            revision
                .unwrap_or(0)
                .checked_add(1)
                .ok_or(ServiceError::Conflict)?,
            &value(&snapshot)?,
        )
        .await
        .map_err(database)?;
        owner.lease.require_active()?;
        tx.commit().await.map_err(database)
    }
    /// Reads retained real discovery metadata for this exact adapter configuration.
    /// The snapshot is historical metadata, never current capacity or permission to load.
    pub async fn discovered_resource_views(
        &self,
        devices: &NativeDevices,
    ) -> Result<Option<Vec<DeviceView>>, ServiceError> {
        let mut tx = self.store.resource_observation().await.map_err(database)?;
        let snapshot = tx
            .resource_discovery(
                &devices.descriptor().host,
                &discovery_configuration(devices)?,
            )
            .await
            .map_err(database)?;
        let views = match snapshot {
            None => None,
            Some((_, payload)) => {
                let snapshot: DiscoverySnapshot =
                    serde_json::from_value(payload).map_err(|_| ServiceError::Unavailable)?;
                if snapshot.descriptor != *devices.descriptor()
                    || snapshot.received_at_ms.get() == 0
                {
                    return Err(ServiceError::Conflict);
                }
                validate_discovery(devices.descriptor(), &snapshot.views)?;
                Some(snapshot.views)
            }
        };
        tx.commit().await.map_err(database)?;
        Ok(views)
    }
    /// Captures fresh pressure through the explicitly selected native metadata adapter outside
    /// database locks. Rechecks current management authority and the exact pre-capture catalog
    /// revision before publishing. Concurrent invalidation rejects the capture; node wall-clock
    /// timestamps never establish that an observation occurred after an original engine stopped.
    /// Tests use the existing scripted native runner; this operation does not qualify hardware.
    pub async fn refresh_resource_catalog(
        &self,
        session: &AuthenticatedSession,
        devices: &NativeDevices,
    ) -> Result<(), ServiceError> {
        self.refresh_resource_capture(Some(session), devices, None)
            .await
    }

    /// Uses only the service-installed metadata observer; no worker receives configuration Manage.
    /// The immutable local view binding and exact catalog revision fence publication independently
    /// of the role's current use authority, which reservation and inference recheck separately.
    pub(crate) async fn refresh_service_resource_catalog(
        &self,
        devices: &NativeDevices,
    ) -> Result<(), ServiceError> {
        self.refresh_resource_capture(None, devices, None).await
    }

    async fn refresh_resource_capture(
        &self,
        session: Option<&AuthenticatedSession>,
        devices: &NativeDevices,
        owner: Option<&ResourceObserverOwner>,
    ) -> Result<(), ServiceError> {
        if let Some(owner) = owner {
            owner.lease.require_active()?;
        }
        let claim = owner.map(|owner| &owner.claim);
        let local = self
            .local_resources
            .as_ref()
            .ok_or(ServiceError::Unavailable)?;
        let enrollment = self
            .store
            .node_enrollment(&self.infrastructure.node_id)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if enrollment.installation_id.as_str() != self.installation.as_str()
            || local
                .devices
                .iter()
                .any(|view| view.placement.device.host_id != enrollment.host_id)
        {
            return Err(ServiceError::Conflict);
        }
        let mut transaction = self.refresh_transaction(session).await?;
        let (captured, captured_catalog) = resource_state(&mut transaction).await?;
        let local = self
            .current_local_resources(&mut transaction, &captured_catalog)
            .await?;
        transaction
            .require_resource_capture(&enrollment.host_id, claim)
            .await
            .map_err(database)?;
        if let Some(owner) = claim
            && self
                .resource_observer_binding(
                    &mut transaction,
                    devices,
                    &owner.binding.instance,
                    &captured_catalog,
                )
                .await?
                != owner.binding
        {
            return Err(ServiceError::Conflict);
        }
        if captured.is_none() {
            return Err(ServiceError::Unavailable);
        }
        transaction.commit().await.map_err(database)?;
        // The existing runner performs a new read after this revision was captured. No source,
        // dispatch, session or catalog guard is held while the metadata operation is awaited.
        let observed = devices
            .observe()
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        if let Some(owner) = owner {
            owner.lease.require_active()?;
        }
        if observed.len() != local.devices.len() || observed.is_empty() {
            return Err(ServiceError::Conflict);
        }
        for expected in &local.devices {
            let matching: Vec<_> = observed
                .iter()
                .filter(|view| same_placement(view, expected))
                .collect();
            if matching.len() != 1 {
                return Err(ServiceError::Conflict);
            }
        }
        let mut transaction = self.refresh_transaction(session).await?;
        let (revision, catalog) = resource_state(&mut transaction).await?;
        if revision != captured {
            return Err(ServiceError::Conflict);
        }
        let current = self
            .store
            .node_enrollment(&self.infrastructure.node_id)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if current.installation_id != enrollment.installation_id
            || current.host_id != enrollment.host_id
            || current.node_id != enrollment.node_id
            || observed
                .iter()
                .any(|view| view.identity.host_id != enrollment.host_id)
        {
            return Err(ServiceError::Conflict);
        }
        let received = Counter::new(transaction.database_time_ms().await.map_err(database)?);
        let mut ledger = (*catalog.ledger).clone();
        for policy in &local.policies {
            let mapping = ledger
                .devices
                .iter()
                .find(|item| {
                    item.evidence.view_id == policy.device_id
                        && item.evidence.host_id == enrollment.host_id
                })
                .ok_or(ServiceError::Conflict)?;
            let roots: Vec<&DeviceView> = observed
                .iter()
                .filter(|view| {
                    view.identity.parent_id.is_none()
                        && ledger.devices.iter().any(|item| {
                            item.pool_id == mapping.pool_id
                                && local.devices.iter().any(|expected| {
                                    item.evidence.view_id == expected.placement.device.device_id
                                        && same_placement(view, expected)
                                })
                                && item.evidence.host_id == view.identity.host_id
                                && item.evidence.hardware_key == view.identity.hardware_key
                        })
                })
                .collect();
            let first = roots.first().ok_or(ServiceError::Unavailable)?;
            if roots.iter().any(|view| {
                view.resources.total_bytes != first.resources.total_bytes
                    || view.resources.used_bytes != first.resources.used_bytes
                    || view.resources.external_used_bytes != first.resources.external_used_bytes
            }) {
                return Err(ServiceError::Conflict);
            }
            let pool = ledger
                .pools
                .iter_mut()
                .find(|pool| pool.device_id == mapping.pool_id)
                .ok_or(ServiceError::Conflict)?;
            pool.total_bytes = first.resources.total_bytes;
            pool.used_bytes = first.resources.used_bytes;
            pool.external_used_bytes = first.resources.external_used_bytes;
            pool.observed_at_ms = received;
        }
        let ledger = ResourceLedger::new(ledger).map_err(ServiceError::Validation)?;
        let next = ResourceCatalog::new(ResourceCatalogData {
            ledger,
            loads: catalog.loads.clone(),
        })
        .map_err(ServiceError::Validation)?;
        self.append_resource_catalog(&mut transaction, revision, &next)
            .await?;
        if let Some(session) = session {
            self.require_resource_management(session).await?;
        }
        transaction
            .require_resource_capture(&enrollment.host_id, claim)
            .await
            .map_err(database)?;
        if let Some(owner) = claim {
            if self
                .resource_observer_binding(
                    &mut transaction,
                    devices,
                    &owner.binding.instance,
                    &next,
                )
                .await?
                != owner.binding
            {
                return Err(ServiceError::Conflict);
            }
            transaction
                .publish_resource_observer(
                    owner,
                    revision
                        .ok_or(ServiceError::Conflict)?
                        .checked_add(1)
                        .ok_or(ServiceError::Conflict)?,
                )
                .await
                .map_err(database)?;
        }
        if let Some(owner) = owner {
            owner.lease.require_active()?;
        }
        transaction.commit().await.map_err(database)
    }

    async fn refresh_transaction(
        &self,
        session: Option<&AuthenticatedSession>,
    ) -> Result<ResourceTransaction, ServiceError> {
        match session {
            Some(session) => self.resource_management(session).await,
            None => self.store.resource_observation().await.map_err(database),
        }
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscoverySnapshot {
    descriptor: ironloom_models::devices::native::NativeObserverDescriptor,
    views: Vec<DeviceView>,
    received_at_ms: Counter,
}
fn discovery_configuration(devices: &NativeDevices) -> Result<ActorId, ServiceError> {
    descriptor_configuration(devices.descriptor())
}
fn descriptor_configuration(
    descriptor: &ironloom_models::devices::native::NativeObserverDescriptor,
) -> Result<ActorId, ServiceError> {
    actor(&hex::encode(Sha256::digest(
        serde_json::to_vec(descriptor).map_err(|_| ServiceError::Unavailable)?,
    )))
}
fn validate_discovery(
    descriptor: &ironloom_models::devices::native::NativeObserverDescriptor,
    views: &[DeviceView],
) -> Result<(), ServiceError> {
    let mut ids = BTreeSet::new();
    for view in views {
        if view.identity.host_id != descriptor.host
            || view.identity.device_id != view.resources.device_id
            || !ids.insert(&view.identity.device_id)
            || !matches!(
                (descriptor.probe, &view.address),
                (
                    ironloom_models::devices::native::Probe::Nvidia,
                    NativeAddress::Cuda { .. }
                ) | (
                    ironloom_models::devices::native::Probe::Metal,
                    NativeAddress::Metal { .. } | NativeAddress::HostMemory
                )
            )
        {
            return Err(ServiceError::Conflict);
        }
    }
    let roots = views
        .iter()
        .filter(|view| matches!(view.address, NativeAddress::HostMemory))
        .collect::<Vec<_>>();
    if roots.len() > 1 {
        return Err(ServiceError::Conflict);
    }
    for view in views {
        if view.identity.hardware_key
            != view
                .address
                .hardware_key()
                .map_err(|_| ServiceError::Conflict)?
        {
            return Err(ServiceError::Conflict);
        }
        match &view.address {
            NativeAddress::HostMemory
                if view.identity.parent_id.is_some()
                    || view.identity.device_id
                        != ironloom_models::devices::native::host_memory_device_id(
                            &descriptor.host,
                        )
                        .map_err(|_| ServiceError::Conflict)? =>
            {
                return Err(ServiceError::Conflict);
            }
            NativeAddress::Metal { .. }
                if view.identity.parent_id.is_some()
                    && roots.first().is_none_or(|root| {
                        Some(&root.identity.device_id) != view.identity.parent_id.as_ref()
                    }) =>
            {
                return Err(ServiceError::Conflict);
            }
            _ => {}
        }
    }
    Ok(())
}
fn same_placement(view: &DeviceView, expected: &BoundDevice) -> bool {
    // Discovery IDs can be aliases. The configured physical host/hardware/parent and exact
    // backend address must match; this observation cannot select or create a different pool.
    view.identity.host_id == expected.placement.device.host_id
        && view.identity.hardware_key == expected.placement.device.hardware_key
        && view.identity.parent_id == expected.placement.device.parent_id
        && view.resources.device_id == view.identity.device_id
        && same_address(&view.address, &expected.placement.address)
}
fn same_address(left: &NativeAddress, right: &NativeAddress) -> bool {
    match (left, right) {
        (NativeAddress::HostMemory, NativeAddress::HostMemory) => true,
        (NativeAddress::Cuda { uuid: left }, NativeAddress::Cuda { uuid: right }) => left == right,
        (
            NativeAddress::Metal {
                registry_id: left,
                ordinal: left_ordinal,
                system_default: left_default,
            },
            NativeAddress::Metal {
                registry_id: right,
                ordinal: right_ordinal,
                system_default: right_default,
            },
        ) => left == right && left_ordinal == right_ordinal && left_default == right_default,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::HostId;
    use ironloom_models::factory::{DeviceIdentityData, DeviceResourceObservationData};

    fn view(id: &str) -> DeviceView {
        DeviceView {
            identity: ironloom_models::factory::DeviceIdentity::new(DeviceIdentityData {
                device_id: DeviceId::new(id).unwrap(),
                host_id: HostId::new("physical-host").unwrap(),
                parent_id: None,
                hardware_key: ActorId::new("nvidia:original").unwrap(),
                reconciled: false,
            })
            .unwrap(),
            address: NativeAddress::Cuda {
                uuid: "original".into(),
            },
            resources: DeviceResourceObservation::new(DeviceResourceObservationData {
                device_id: DeviceId::new(id).unwrap(),
                total_bytes: Some(Counter::new(100)),
                used_bytes: Some(Counter::new(20)),
                external_used_bytes: None,
                observed_at_ms: Counter::new(1),
            })
            .unwrap(),
        }
    }
    #[test]
    fn host_memory_root_is_same_host_observation_only_and_cannot_forge_leaf_parent() {
        use ironloom_models::devices::native::{
            NativeObserverDescriptor, Probe, host_memory_device_id,
        };
        let host = HostId::new("physical-host").unwrap();
        let descriptor = NativeObserverDescriptor {
            host: host.clone(),
            probe: Probe::Metal,
            runner_binding: ActorId::new("scripted").unwrap(),
        };
        let mut root = view("unused");
        let mut identity = (*root.identity).clone();
        identity.device_id = host_memory_device_id(&host).unwrap();
        identity.hardware_key = NativeAddress::HostMemory.hardware_key().unwrap();
        root.identity = DeviceIdentity::new(identity).unwrap();
        root.address = NativeAddress::HostMemory;
        let mut pressure = (*root.resources).clone();
        pressure.device_id = root.identity.device_id.clone();
        root.resources = DeviceResourceObservation::new(pressure).unwrap();
        let mut leaf = view("metal-leaf");
        leaf.address = NativeAddress::Metal {
            registry_id: Counter::new(17),
            ordinal: Counter::new(0),
            system_default: true,
        };
        let mut identity = (*leaf.identity).clone();
        identity.hardware_key = leaf.address.hardware_key().unwrap();
        identity.parent_id = Some(root.identity.device_id.clone());
        leaf.identity = DeviceIdentity::new(identity).unwrap();
        assert!(validate_discovery(&descriptor, &[root.clone(), leaf.clone()]).is_ok());
        assert!(validate_discovery(&descriptor, &[leaf.clone()]).is_err());
        let mut wrong = (*leaf.identity).clone();
        wrong.parent_id = Some(DeviceId::new("foreign-memory").unwrap());
        leaf.identity = DeviceIdentity::new(wrong).unwrap();
        assert!(validate_discovery(&descriptor, &[root.clone(), leaf]).is_err());
        let mut wrong = (*root.identity).clone();
        wrong.device_id = DeviceId::new("forged-root").unwrap();
        root.identity = DeviceIdentity::new(wrong).unwrap();
        assert!(validate_discovery(&descriptor, &[root]).is_err());
    }
    #[test]
    fn pressure_alias_must_match_the_configured_physical_device_and_native_address() {
        let original = view("configured-view");
        let expected = BoundDevice {
            placement: NativePlacement {
                device: original.identity,
                address: original.address,
            },
            observation: original.resources,
            scope: HardwareScope::Global,
        };
        assert!(same_placement(&view("native-alias"), &expected));
        for field in ["host", "hardware", "parent", "resource", "address"] {
            let mut foreign = view("native-alias");
            let mut identity = (*foreign.identity).clone();
            match field {
                "host" => identity.host_id = HostId::new("foreign-host").unwrap(),
                "hardware" => identity.hardware_key = ActorId::new("nvidia:foreign").unwrap(),
                "parent" => identity.parent_id = Some(DeviceId::new("parent").unwrap()),
                "resource" => {
                    let mut pressure = (*foreign.resources).clone();
                    pressure.device_id = DeviceId::new("foreign-view").unwrap();
                    foreign.resources = DeviceResourceObservation::new(pressure).unwrap();
                }
                _ => {
                    foreign.address = NativeAddress::Cuda {
                        uuid: "foreign".into(),
                    }
                }
            }
            foreign.identity = ironloom_models::factory::DeviceIdentity::new(identity).unwrap();
            assert!(!same_placement(&foreign, &expected), "{field}");
        }
    }
}
