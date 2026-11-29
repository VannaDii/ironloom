//! Central idle-eviction selection and original-owner fencing; this never frees capacity by itself.
use super::*;
use ironloom_models::factory::Residency;
use ironloom_policy::{
    resources::ledger::ResidentState,
    resources::{EvictionCandidate, eviction_order},
};

impl FactoryBackend {
    /// Orders same-process, currently owned idle residencies affecting the constrained pools.
    /// Worker/session lifetime is not a pin; active, unknown, foreign and expired owners are.
    /// These are candidates only: each actual unload must atomically recheck the current ledger.
    pub async fn engine_eviction_order(
        &self,
        constrained: &[DeviceId],
    ) -> Result<Vec<EngineLoadAdmission>, ServiceError> {
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (_, catalog) = resource_state(&mut transaction).await?;
        let now = Counter::new(transaction.database_time_ms().await.map_err(database)?);
        let candidates = catalog
            .ledger
            .residents
            .iter()
            .filter_map(|resident| {
                let load = catalog
                    .loads
                    .iter()
                    .find(|load| load.resident_id == resident.resident_id)?;
                let current = resident.owner.node_id == self.infrastructure.node_id
                    && resident.state == ResidentState::Ready
                    && resident.owner.expires_at_ms > now
                    && super::ownership::require_current(&load.process_owner).is_ok();
                Some(EvictionCandidate {
                    resident_id: resident.resident_id.clone(),
                    device_ids: catalog
                        .ledger
                        .reservations
                        .iter()
                        .filter(|claim| resident.reservations.contains(&claim.reservation_id))
                        .map(|claim| claim.device_id.clone())
                        .collect(),
                    active_requests: Some(resident.active.len() as u64),
                    last_used_at_ms: resident.last_used_at_ms.get(),
                    ownership_current: current,
                })
            })
            .collect::<Vec<_>>();
        let order = eviction_order(&candidates, constrained)
            .into_iter()
            .map(|candidate| {
                let resident = catalog
                    .ledger
                    .residents
                    .iter()
                    .find(|resident| resident.resident_id == candidate.resident_id)
                    .ok_or(ServiceError::Unavailable)?;
                super::authority::allocation(&catalog.ledger, resident)
            })
            .collect::<Result<Vec<_>, _>>()?;
        transaction.commit().await.map_err(database)?;
        Ok(order)
    }

    /// Admits only relinquishing original idle weights, with no model-use or request authority.
    /// The DB transition fences concurrent request admission before the caller stops its kernel.
    pub(crate) async fn engine_evict(
        &self,
        admission: &EngineLoadAdmission,
        observed: &Residency,
    ) -> Result<(), ServiceError> {
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (revision, catalog) = resource_state(&mut transaction).await?;
        let resident =
            super::lifecycle::original_resident(&catalog, admission, &self.infrastructure.node_id)?;
        let load = catalog
            .loads
            .iter()
            .find(|load| load.resident_id == resident.resident_id)
            .ok_or(ServiceError::Conflict)?;
        let current = super::authority::allocation(&catalog.ledger, resident)?;
        if !super::authority::original_reservations(admission, &current)
            || observed.resident_id != resident.resident_id
            || observed.selection != load.load.selection
            || observed.draft != load.load.options.draft
        {
            return Err(ServiceError::Conflict);
        }
        let now = Counter::new(transaction.database_time_ms().await.map_err(database)?);
        let ledger = catalog
            .ledger
            .unloading(&admission.resident_id, &admission.owner, now)
            .map_err(|_| ServiceError::Conflict)?;
        let catalog = ResourceCatalog::new(ResourceCatalogData {
            ledger,
            loads: catalog.loads.clone(),
        })
        .map_err(ServiceError::Validation)?;
        transaction
            .save(revision, &value(&catalog)?)
            .await
            .map_err(database)?;
        transaction.commit().await.map_err(database)
    }
}
