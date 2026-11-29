//! Original-owner lifecycle recording, independent from authorization to deliver or use a model.
use super::*;
use ironloom_models::factory::Residency;
use ironloom_policy::resources::ledger::{ResidentOwner, ResidentRecord, ResidentState};

impl FactoryBackend {
    /// Records confirmed completion of the original local kernel request before delivering output.
    /// This preserves physical facts after revocation; EOF or lost transport is not completion.
    pub async fn engine_inference_completed(
        &self,
        admission: &EngineLoadAdmission,
        inference: &InferenceId,
    ) -> Result<(), ServiceError> {
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (previous, catalog) = resource_state(&mut transaction).await?;
        original_resident(&catalog, admission, &self.infrastructure.node_id)?;
        let now = Counter::new(transaction.database_time_ms().await.map_err(database)?);
        let ledger = catalog
            .ledger
            .finish_inference(&admission.resident_id, &admission.owner, inference, now)
            .map_err(|_| ServiceError::Conflict)?;
        let catalog = ResourceCatalog::new(ResourceCatalogData {
            ledger,
            loads: catalog.loads.clone(),
        })
        .map_err(ServiceError::Validation)?;
        transaction
            .save(previous, &value(&catalog)?)
            .await
            .map_err(database)?;
        transaction.commit().await.map_err(database)
    }
    /// Records an actual owned engine load result before checking whether its caller may use it.
    /// Only the trusted load task may supply this result. Revocation does not erase loaded weights;
    /// expired ownership retains uncertain reservations instead of publishing reusable readiness.
    pub async fn engine_loaded(
        &self,
        admission: &EngineLoadAdmission,
        observed: &Residency,
    ) -> Result<(), ServiceError> {
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (previous, catalog) = resource_state(&mut transaction).await?;
        let mut catalog = (*catalog).clone();
        let resident = original_resident(&catalog, admission, &self.infrastructure.node_id)?;
        let load = catalog
            .loads
            .iter()
            .find(|load| load.resident_id == resident.resident_id)
            .ok_or(ServiceError::Unavailable)?;
        let reserved = catalog
            .ledger
            .reservations
            .iter()
            .filter(|claim| resident.reservations.contains(&claim.reservation_id))
            .try_fold(0_u64, |sum, claim| sum.checked_add(claim.bytes.get()))
            .ok_or(ServiceError::Unavailable)?;
        if observed.resident_id != resident.resident_id
            || observed.selection != load.load.selection
            || observed.draft != load.load.options.draft
            || observed.reserved_bytes.get() != reserved
            || observed.active_requests.get() != 0
            || !resident.active.is_empty()
            || !matches!(
                resident.state,
                ResidentState::Loading | ResidentState::Ready
            )
        {
            return Err(ServiceError::Conflict);
        }
        let now = Counter::new(transaction.database_time_ms().await.map_err(database)?);
        let expired = resident.owner.expires_at_ms <= now;
        catalog.ledger = if expired {
            catalog
                .ledger
                .uncertain(&admission.resident_id, &admission.owner)
        } else if resident.state == ResidentState::Ready {
            transaction.commit().await.map_err(database)?;
            return Ok(());
        } else {
            catalog
                .ledger
                .loaded(&admission.resident_id, &admission.owner, now)
        }
        .map_err(|_| ServiceError::Conflict)?;
        let catalog = ResourceCatalog::new(catalog).map_err(ServiceError::Validation)?;
        transaction
            .save(previous, &value(&catalog)?)
            .await
            .map_err(database)?;
        transaction.commit().await.map_err(database)?;
        if expired {
            Err(ServiceError::Conflict)
        } else {
            Ok(())
        }
    }

    /// Renews only the original live service-owned residency while its owned lifecycle task runs.
    /// This does not renew an assignment, grant model use, adopt an expired process, or free claims.
    /// Caller loss must not cancel the task responsible for this owner and its physical execution.
    pub async fn renew_engine_residency(
        &self,
        admission: &EngineLoadAdmission,
    ) -> Result<EngineLoadAdmission, ServiceError> {
        let local = self
            .local_resources
            .as_ref()
            .ok_or(ServiceError::Unavailable)?;
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (previous, catalog) = resource_state(&mut transaction).await?;
        let mut catalog = (*catalog).clone();
        original_resident(&catalog, admission, &self.infrastructure.node_id)?;
        let now = Counter::new(transaction.database_time_ms().await.map_err(database)?);
        let expires = Counter::new(
            now.get()
                .checked_add(local.owner_lease_ms.get())
                .ok_or(ServiceError::Unavailable)?,
        );
        catalog.ledger = catalog
            .ledger
            .renew(&admission.resident_id, &admission.owner, expires, now)
            .map_err(|_| ServiceError::Conflict)?;
        let catalog = ResourceCatalog::new(catalog).map_err(ServiceError::Validation)?;
        let resident = original_resident(&catalog, admission, &self.infrastructure.node_id)?;
        let result = super::authority::allocation(&catalog.ledger, resident)?;
        transaction
            .save(previous, &value(&catalog)?)
            .await
            .map_err(database)?;
        transaction.commit().await.map_err(database)?;
        Ok(result)
    }

    /// Retains original reservations after a load/helper result becomes uncertain.
    /// Failure, cancellation, transport loss and lease expiry never prove physical termination.
    pub async fn engine_uncertain(
        &self,
        admission: &EngineLoadAdmission,
    ) -> Result<(), ServiceError> {
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (previous, catalog) = resource_state(&mut transaction).await?;
        let mut catalog = (*catalog).clone();
        original_resident(&catalog, admission, &self.infrastructure.node_id)?;
        catalog.ledger = catalog
            .ledger
            .uncertain(&admission.resident_id, &admission.owner)
            .map_err(|_| ServiceError::Conflict)?;
        let catalog = ResourceCatalog::new(catalog).map_err(ServiceError::Validation)?;
        transaction
            .save(previous, &value(&catalog)?)
            .await
            .map_err(database)?;
        transaction.commit().await.map_err(database)
    }
}

/// Finds only the original service residency generation, ignoring untrusted caller deadlines.
pub(super) fn original_resident<'a>(
    catalog: &'a ResourceCatalogData,
    admission: &EngineLoadAdmission,
    node: &NodeId,
) -> Result<&'a ResidentRecord, ServiceError> {
    catalog
        .ledger
        .residents
        .iter()
        .find(|resident| {
            resident.resident_id == admission.resident_id
                && &resident.owner.node_id == node
                && same_owner(&resident.owner, &admission.owner)
        })
        .ok_or(ServiceError::Conflict)
}

fn same_owner(current: &ResidentOwner, original: &ResidentOwner) -> bool {
    current.node_id == original.node_id
        && current.instance == original.instance
        && current.fence == original.fence
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renewal_keeps_original_process_generation_without_trusting_caller_deadline() {
        let original = ResidentOwner {
            node_id: NodeId::new("node").unwrap(),
            instance: ActorId::new("instance").unwrap(),
            fence: Counter::new(3),
            expires_at_ms: Counter::new(100),
        };
        let mut current = original.clone();
        current.expires_at_ms = Counter::new(200);
        assert!(same_owner(&current, &original));
        for field in ["node", "instance", "fence"] {
            let mut changed = current.clone();
            match field {
                "node" => changed.node_id = NodeId::new("other").unwrap(),
                "instance" => changed.instance = ActorId::new("other").unwrap(),
                _ => changed.fence = Counter::new(4),
            }
            assert!(!same_owner(&changed, &original), "{field}");
        }
    }
}
