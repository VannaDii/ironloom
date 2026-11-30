//! Scoped durable notifications for actual canonical resource catalog transitions.
use super::*;
use ironloom_policy::{factory::ResourceReservation, resources::identity::DeviceMapping};
use ironloom_storage::postgres::changes::{Change, ChangeInput, ChangeScope};

impl FactoryBackend {
    /// Saves the real resource transition with its complete scoped changes before original final guards.
    pub(super) async fn commit_resource_catalog(
        &self,
        mut transaction: ResourceTransaction,
        previous: Option<u64>,
        next: &ResourceCatalog,
    ) -> Result<(), ServiceError> {
        self.append_resource_catalog(&mut transaction, previous, next)
            .await?;
        transaction.commit().await.map_err(database)
    }

    /// Saves/appends before the caller rechecks fresh consuming or management authority.
    pub(super) async fn append_resource_catalog(
        &self,
        transaction: &mut ResourceTransaction,
        previous: Option<u64>,
        next: &ResourceCatalog,
    ) -> Result<(), ServiceError> {
        // The existing catalog lock is retained; rereading also covers callers that mutate their
        // captured value in place. Derive scopes from the real old row, never a fabricated hint.
        let (actual, before) = resource_state(transaction).await?;
        if actual != previous {
            return Err(ServiceError::Conflict);
        }
        let mut scopes = catalog_scopes(&before, next);
        if !scopes.is_empty() {
            scopes.insert(ChangeScope::Node(self.infrastructure.node_id.clone()));
            if let Some(claim) = transaction.claim() {
                scopes.insert(ChangeScope::Assignment(claim.assignment_id.clone()));
            }
        }
        transaction
            .save(previous, &value(next)?)
            .await
            .map_err(database)?;
        let changes = scopes
            .into_iter()
            .map(|scope| ChangeInput {
                scope,
                change: Change::StateChanged {},
            })
            .collect::<Vec<_>>();
        transaction.append_changes(&changes).await.map_err(database)
    }
}

fn catalog_scopes(
    before: &state::ResourceCatalogData,
    next: &state::ResourceCatalogData,
) -> BTreeSet<ChangeScope> {
    let mut scopes = BTreeSet::new();
    let pools = before
        .ledger
        .pools
        .iter()
        .chain(&next.ledger.pools)
        .map(|pool| &pool.device_id)
        .chain(
            before
                .ledger
                .devices
                .iter()
                .chain(&next.ledger.devices)
                .map(|view| &view.pool_id),
        )
        .collect::<BTreeSet<_>>();
    for pool in pools {
        if pool_state(before, pool) != pool_state(next, pool) {
            scopes.insert(ChangeScope::ResourcePool(pool.clone()));
            for reservation in before
                .ledger
                .reservations
                .iter()
                .chain(&next.ledger.reservations)
                .filter(|reservation| &reservation.device_id == pool)
            {
                scopes.insert(ChangeScope::Node(reservation.node_id.clone()));
            }
        }
    }
    let residents = before
        .ledger
        .residents
        .iter()
        .chain(&next.ledger.residents)
        .map(|resident| &resident.resident_id)
        .collect::<BTreeSet<_>>();
    for id in residents {
        let original = before
            .ledger
            .residents
            .iter()
            .find(|resident| &resident.resident_id == id);
        let current = next
            .ledger
            .residents
            .iter()
            .find(|resident| &resident.resident_id == id);
        let old_load = before.loads.iter().find(|load| &load.resident_id == id);
        let new_load = next.loads.iter().find(|load| &load.resident_id == id);
        if original == current && old_load == new_load {
            continue;
        }
        for (catalog, resident, load) in [(before, original, old_load), (next, current, new_load)] {
            if let Some(resident) = resident {
                scopes.insert(ChangeScope::Node(resident.owner.node_id.clone()));
                for reservation in catalog.ledger.reservations.iter().filter(|reservation| {
                    resident.reservations.contains(&reservation.reservation_id)
                }) {
                    scopes.insert(ChangeScope::ResourcePool(reservation.device_id.clone()));
                }
            }
            if let Some(load) = load {
                scopes.insert(ChangeScope::Assignment(load.assignment_id.clone()));
                // Stopped tombstones no longer have reservations, but their immutable selected
                // views still resolve to the same canonical pools for a later helper observation.
                for selected in &load.load.selection.devices {
                    for mapping in catalog.ledger.devices.iter().filter(|mapping| {
                        mapping.evidence.view_id == selected.device_id
                            && mapping.evidence.host_id == selected.host_id
                    }) {
                        scopes.insert(ChangeScope::ResourcePool(mapping.pool_id.clone()));
                    }
                }
            }
        }
    }
    scopes
}

type PoolState<'a> = (
    Option<&'a PoolRecord>,
    Vec<&'a DeviceMapping>,
    Vec<&'a ResourceReservation>,
);
fn pool_state<'a>(catalog: &'a state::ResourceCatalogData, pool: &DeviceId) -> PoolState<'a> {
    (
        catalog
            .ledger
            .pools
            .iter()
            .find(|item| &item.device_id == pool),
        catalog
            .ledger
            .devices
            .iter()
            .filter(|item| &item.pool_id == pool)
            .collect(),
        catalog
            .ledger
            .reservations
            .iter()
            .filter(|item| &item.device_id == pool)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_policy::resources::identity::{DeviceEvidence, HardwareScope, reconcile};

    fn catalog() -> ResourceCatalog {
        let host = HostId::new("host").unwrap();
        let mut ledger = (*ironloom_policy::resources::ledger::ResourceLedgerData::empty(
            ActorId::new("installation").unwrap(),
        )
        .unwrap())
        .clone();
        ledger.devices = reconcile(
            &[],
            &host,
            &["first", "second"].map(|name| DeviceEvidence {
                view_id: DeviceId::new(name).unwrap(),
                host_id: host.clone(),
                hardware_key: ActorId::new(format!("nvidia:{name}")).unwrap(),
                scope: HardwareScope::Global,
                parent_id: None,
            }),
        )
        .unwrap();
        ledger.pools = ledger
            .devices
            .iter()
            .map(|mapping| PoolRecord {
                device_id: mapping.pool_id.clone(),
                total_bytes: Some(Counter::new(100)),
                used_bytes: Some(Counter::new(0)),
                external_used_bytes: Some(Counter::new(0)),
                observed_at_ms: Counter::new(1),
                max_age_ms: Counter::new(1000),
                headroom_bytes: Counter::new(0),
                concurrency: Counter::new(1),
            })
            .collect();
        ResourceCatalog::new(state::ResourceCatalogData {
            ledger: ResourceLedger::new(ledger).unwrap(),
            loads: vec![],
        })
        .unwrap()
    }
    #[test]
    fn replay_has_no_scopes_and_a_pool_change_does_not_broadcast_to_other_pools() {
        let original = catalog();
        assert!(catalog_scopes(&original, &original).is_empty());
        let mut changed = (*original).clone();
        let mut ledger = (*changed.ledger).clone();
        ledger.pools[0].used_bytes = Some(Counter::new(10));
        let affected = ledger.pools[0].device_id.clone();
        changed.ledger = ResourceLedger::new(ledger).unwrap();
        assert_eq!(
            catalog_scopes(&original, &changed),
            BTreeSet::from([ChangeScope::ResourcePool(affected)])
        );
    }
    #[test]
    fn removed_pool_and_mapping_still_notify_the_original_canonical_scope() {
        let original = catalog();
        let mut changed = (*original).clone();
        let mut ledger = (*changed.ledger).clone();
        let removed = ledger.pools.remove(0).device_id;
        ledger.devices.retain(|mapping| mapping.pool_id != removed);
        changed.ledger = ResourceLedger::new(ledger).unwrap();
        assert_eq!(
            catalog_scopes(&original, &changed),
            BTreeSet::from([ChangeScope::ResourcePool(removed)])
        );
    }
}
