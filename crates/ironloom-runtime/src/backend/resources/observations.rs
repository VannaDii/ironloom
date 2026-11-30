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
        self.refresh_resource_capture(Some(session), devices).await
    }

    /// Uses only the service-installed metadata observer; no worker receives configuration Manage.
    /// The immutable local view binding and exact catalog revision fence publication independently
    /// of the role's current use authority, which reservation and inference recheck separately.
    pub(crate) async fn refresh_service_resource_catalog(
        &self,
        devices: &NativeDevices,
    ) -> Result<(), ServiceError> {
        self.refresh_resource_capture(None, devices).await
    }

    async fn refresh_resource_capture(
        &self,
        session: Option<&AuthenticatedSession>,
        devices: &NativeDevices,
    ) -> Result<(), ServiceError> {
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
