//! Fresh observations ordered by the existing catalog revision, never by two machines' clocks.
use super::*;
use ironloom_models::devices::native::{DeviceView, NativeDevices};

impl FactoryBackend {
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
        let local = self
            .local_resources
            .as_ref()
            .ok_or(ServiceError::Unavailable)?;
        let mut transaction = self.resource_management(session).await?;
        let (captured, _) = resource_state(&mut transaction).await?;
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
        let mut transaction = self.resource_management(session).await?;
        let (revision, catalog) = resource_state(&mut transaction).await?;
        if revision != captured {
            return Err(ServiceError::Conflict);
        }
        let enrollment = self
            .store
            .node_enrollment(&self.infrastructure.node_id)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if enrollment.installation_id.as_str() != self.installation.as_str()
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
        transaction
            .save(revision, &value(&next)?)
            .await
            .map_err(database)?;
        transaction.commit().await.map_err(database)
    }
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
