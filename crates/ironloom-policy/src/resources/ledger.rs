//! Current resource ownership. Lease expiry fences execution but never frees reservations.
use super::{
    AdmissionFailure, PoolCapacity, PoolDemand, admit,
    identity::{DeviceMapping, validate_registry},
};
use crate::factory::{ResourceReservation, ResourceReservationData};
use ironloom_core::validation::{Validate, Validated, ValidationErrors};
use ironloom_core::{
    ActorId, Counter, DeviceId, InferenceId, NodeId, ReservationId, ResidentModelId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Validated complete current resource authority; all decoding uses the same invariants as construction.
pub type ResourceLedger = Validated<ResourceLedgerData>;
/// Current authority payload. Construct or decode through ResourceLedger, never use unchecked data.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResourceLedgerData {
    /// Installation authority shared by every node/container in this database.
    pub installation_id: ActorId,
    /// Last issued residency generation, never reset by owner expiry.
    pub fence: Counter,
    /// Reconciled aliases and partitions; none supplies independent capacity.
    pub devices: Vec<DeviceMapping>,
    /// Explicit pool policy and latest trusted observation.
    pub pools: Vec<PoolRecord>,
    /// Retained claims, including lost owners until actual execution reconciliation.
    pub reservations: Vec<ResourceReservation>,
    /// Original residency identities, including stopped tombstones preventing identity reuse.
    pub residents: Vec<ResidentRecord>,
}
/// Explicit infrastructure policy plus one actual pressure observation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PoolRecord {
    /// Canonical physical pool, never a partition or ordinal.
    pub device_id: DeviceId,
    /// Physical capacity; unknown remains unknown.
    pub total_bytes: Option<Counter>,
    /// Total allocation, including unrelated processes.
    pub used_bytes: Option<Counter>,
    /// Unrelated allocation only when separately measured.
    pub external_used_bytes: Option<Counter>,
    /// Actual observation timestamp, not a reservation renewal.
    pub observed_at_ms: Counter,
    /// Explicit freshness policy for admission to this pool.
    pub max_age_ms: Counter,
    /// Explicit reserved margin, not an estimated default.
    pub headroom_bytes: Counter,
    /// Shared configured concurrency across all enabled engines.
    pub concurrency: Counter,
}
/// Residency execution phase; uncertainty is not idle or freed capacity.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResidentState {
    /// Reservation is durable before any load side effect.
    Loading,
    /// Exact loaded execution has been confirmed by its original owner.
    Ready,
    /// Idle eviction is admitted; capacity is retained until confirmed unload.
    Unloading,
    /// Owner or execution state is lost; neither reuse nor reclamation is allowed.
    Uncertain,
    /// Original execution is confirmed stopped and reservations have been released.
    Stopped,
}
/// Original service process and generation owning one reusable resident.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResidentOwner {
    /// Enrolled service node; not the physical host identity.
    pub node_id: NodeId,
    /// Exact original process instance, not another process on the same node.
    pub instance: ActorId,
    /// Centrally issued monotonic residency generation.
    pub fence: Counter,
    /// Current execution-owner deadline; expiry requires reconciliation.
    pub expires_at_ms: Counter,
}
/// Stable loaded-instance identity and active inference protection, independent of worker lifetime.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResidentRecord {
    /// Reusable resident, distinct from an inference/request/session.
    pub resident_id: ResidentModelId,
    /// Exact checkpoint, engine, configuration, load options and canonical placement digest.
    pub key: ActorId,
    /// Original execution owner; replacement instances cannot adopt it implicitly.
    pub owner: ResidentOwner,
    /// Actual phase; only confirmed Ready permits inference admission.
    pub state: ResidentState,
    /// Exact centrally issued pool reservations.
    pub reservations: Vec<ReservationId>,
    /// Admitted requests remain present until confirmed completion/termination.
    pub active: Vec<InferenceId>,
    /// Last actual request use; status polling and worker tool waits never renew LRU use.
    pub last_used_at_ms: Counter,
    /// Original helper identity, when the selected engine uses a managed process.
    pub helper_id: Option<ActorId>,
}
/// Exact service-authorized load demand; this is input to central allocation, not an adapter grant.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadIntent {
    /// Fresh service-owned resident identity; existing/tombstoned IDs cannot be reused.
    pub resident_id: ResidentModelId,
    /// Exact checkpoint/engine/options/canonical-placement identity.
    pub key: ActorId,
    /// Enrolled execution node.
    pub node_id: NodeId,
    /// Actual original service process instance.
    pub instance: ActorId,
    /// Explicit owner deadline checked against the database time.
    pub expires_at_ms: Counter,
    /// Fresh claim identities and complete per-pool demand; no memory summation assumption.
    pub requested: Vec<PoolAllocation>,
}
/// One exact canonical-pool allocation, retaining the selected partition binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PoolAllocation {
    /// Fresh centrally persisted claim identity.
    pub reservation_id: ReservationId,
    /// Complete memory and concurrent demand against the physical parent.
    pub demand: PoolDemand,
    /// Selected child/partition, if any; it never creates another capacity pool.
    pub partition_id: Option<DeviceId>,
}
fn invalid() -> ValidationErrors {
    ValidationErrors::field("resources", "invalid_resource_state")
}
impl Validate for ResourceLedgerData {
    fn validate(&self) -> Result<(), ValidationErrors> {
        validate_registry(&self.devices).map_err(|_| invalid())?;
        let mut pools = BTreeSet::new();
        for pool in &self.pools {
            if !pools.insert(&pool.device_id)
                || pool.max_age_ms.get() == 0
                || pool.concurrency.get() == 0
                || !self.devices.iter().any(|item| {
                    item.pool_id == pool.device_id
                        && item.evidence.view_id == pool.device_id
                        && item.evidence.parent_id.is_none()
                })
            {
                return Err(invalid());
            }
        }
        let mut ids = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let mut active = BTreeSet::new();
        let mut claimed = BTreeSet::new();
        let mut generations = BTreeSet::new();
        let mut helpers = BTreeSet::new();
        for resident in &self.residents {
            if !ids.insert(&resident.resident_id)
                || !generations.insert(resident.owner.fence)
                || resident
                    .helper_id
                    .as_ref()
                    .is_some_and(|helper| !helpers.insert(helper))
                || resident.owner.fence.get() == 0
                || resident.owner.fence > self.fence
                || resident.owner.expires_at_ms.get() == 0
                || (resident.state != ResidentState::Stopped && !keys.insert(&resident.key))
            {
                return Err(invalid());
            }
            if resident.state == ResidentState::Stopped {
                if !resident.reservations.is_empty() || !resident.active.is_empty() {
                    return Err(invalid());
                }
                continue;
            }
            if resident.reservations.is_empty()
                || (matches!(
                    resident.state,
                    ResidentState::Loading | ResidentState::Unloading
                ) && !resident.active.is_empty())
            {
                return Err(invalid());
            }
            let mut resident_pools = BTreeSet::new();
            for id in &resident.reservations {
                let reservation = self
                    .reservations
                    .iter()
                    .find(|item| &item.reservation_id == id)
                    .ok_or_else(invalid)?;
                if !claimed.insert(id)
                    || !resident_pools.insert(&reservation.device_id)
                    || reservation.authority_id != self.installation_id
                    || reservation.node_id != resident.owner.node_id
                    || reservation.fence != resident.owner.fence
                    || reservation.expires_at_ms != resident.owner.expires_at_ms
                    || !pools.contains(&reservation.device_id)
                    || resident.active.len() as u64 > reservation.concurrency.get()
                    || reservation.partition_id.as_ref().is_some_and(|partition| {
                        !self.devices.iter().any(|item| {
                            item.evidence.view_id == *partition
                                && item.evidence.parent_id.is_some()
                                && item.pool_id == reservation.device_id
                        })
                    })
                {
                    return Err(invalid());
                }
            }
            if resident
                .active
                .iter()
                .any(|inference| !active.insert(inference))
            {
                return Err(invalid());
            }
        }
        let reservations: BTreeSet<_> = self
            .reservations
            .iter()
            .map(|item| &item.reservation_id)
            .collect();
        if reservations.len() != self.reservations.len() || reservations != claimed {
            return Err(invalid());
        }
        Ok(())
    }
}
impl ResourceLedgerData {
    /// Explicit fresh resource catalog; does not enroll a node or initialize a database schema.
    pub fn empty(installation_id: ActorId) -> Result<ResourceLedger, ValidationErrors> {
        // Empty collections satisfy every cross-record invariant by construction.
        ResourceLedger::new(Self {
            installation_id,
            fence: Counter::new(0),
            devices: vec![],
            pools: vec![],
            reservations: vec![],
            residents: vec![],
        })
    }
    /// Reports the exact pure capacity refusal without allocating or changing ownership.
    /// Expired observations remain unknown; every retained reservation still counts. Callers must
    /// reserve in the same owning transaction, since this check alone grants no allocation.
    pub fn check_capacity(
        &self,
        demand: &[PoolDemand],
        now_ms: Counter,
    ) -> Result<(), AdmissionFailure> {
        self.validate().map_err(|_| AdmissionFailure::Invalid)?;
        let pools: Vec<_> = self
            .pools
            .iter()
            .map(|pool| {
                let fresh = now_ms
                    .get()
                    .checked_sub(pool.observed_at_ms.get())
                    .is_some_and(|age| age <= pool.max_age_ms.get());
                PoolCapacity {
                    device_id: pool.device_id.clone(),
                    total_bytes: fresh
                        .then_some(pool.total_bytes)
                        .flatten()
                        .map(Counter::get),
                    used_bytes: fresh.then_some(pool.used_bytes).flatten().map(Counter::get),
                    external_used_bytes: pool.external_used_bytes.map(Counter::get),
                    headroom_bytes: pool.headroom_bytes.get(),
                    concurrency: pool.concurrency.get(),
                }
            })
            .collect();
        admit(&pools, &self.reservations, demand)
    }
    /// Atomically adds one new exact load after current authority and metadata were checked.
    /// Existing keys/identities conflict rather than causing another load or claiming reuse.
    pub fn reserve(
        &self,
        intent: &LoadIntent,
        now_ms: Counter,
    ) -> Result<ResourceLedger, ValidationErrors> {
        let LoadIntent {
            resident_id,
            key,
            node_id,
            instance,
            expires_at_ms,
            requested,
        } = intent;
        let expires_at_ms = *expires_at_ms;
        self.validate()?;
        if expires_at_ms <= now_ms
            || self.residents.iter().any(|item| {
                &item.resident_id == resident_id
                    || (&item.key == key && item.state != ResidentState::Stopped)
            })
        {
            return Err(invalid());
        }
        let demand: Vec<_> = requested.iter().map(|item| item.demand.clone()).collect();
        self.check_capacity(&demand, now_ms)
            .map_err(|_| ValidationErrors::field("resources", "capacity_unavailable"))?;
        let mut next = self.clone();
        next.fence = Counter::new(self.fence.get().checked_add(1).ok_or_else(invalid)?);
        let owner = ResidentOwner {
            node_id: node_id.clone(),
            instance: instance.clone(),
            fence: next.fence,
            expires_at_ms,
        };
        let mut reservations = Vec::new();
        for allocation in requested {
            let id = &allocation.reservation_id;
            let demand = &allocation.demand;
            reservations.push(id.clone());
            next.reservations.push(
                ResourceReservation::new(ResourceReservationData {
                    reservation_id: id.clone(),
                    authority_id: self.installation_id.clone(),
                    node_id: owner.node_id.clone(),
                    device_id: demand.device_id.clone(),
                    partition_id: allocation.partition_id.clone(),
                    fence: owner.fence,
                    bytes: Counter::new(demand.bytes),
                    concurrency: Counter::new(demand.concurrency),
                    expires_at_ms,
                })
                .map_err(|_| invalid())?,
            );
        }
        next.residents.push(ResidentRecord {
            resident_id: resident_id.clone(),
            key: key.clone(),
            owner,
            state: ResidentState::Loading,
            reservations,
            active: vec![],
            last_used_at_ms: now_ms,
            helper_id: None,
        });
        ResourceLedger::new(next)
    }
    /// Renews only the original still-live resource owner; expiry cannot revive itself.
    pub fn renew(
        &self,
        resident: &ResidentModelId,
        owner: &ResidentOwner,
        expires: Counter,
        now: Counter,
    ) -> Result<ResourceLedger, ValidationErrors> {
        self.validate()?;
        let mut next = self.clone();
        let record = next.owned(resident, owner)?;
        if matches!(
            record.state,
            ResidentState::Stopped | ResidentState::Uncertain
        ) || record.owner.expires_at_ms <= now
            || expires <= record.owner.expires_at_ms
        {
            return Err(invalid());
        }
        record.owner.expires_at_ms = expires;
        let reservations = record.reservations.clone();
        for claim in next
            .reservations
            .iter_mut()
            .filter(|claim| reservations.contains(&claim.reservation_id))
        {
            let mut data = (**claim).clone();
            data.expires_at_ms = expires;
            *claim = ResourceReservation::new(data)?;
        }
        ResourceLedger::new(next)
    }
    /// Retains one immutable helper identity before any process launch, under the original load.
    pub fn bind_helper(
        &self,
        resident: &ResidentModelId,
        owner: &ResidentOwner,
        helper: ActorId,
        now: Counter,
    ) -> Result<ResourceLedger, ValidationErrors> {
        self.validate()?;
        let mut next = self.clone();
        let record = next.owned(resident, owner)?;
        if record.state != ResidentState::Loading
            || record.owner.expires_at_ms <= now
            || record
                .helper_id
                .as_ref()
                .is_some_and(|original| original != &helper)
        {
            return Err(invalid());
        }
        record.helper_id = Some(helper);
        ResourceLedger::new(next)
    }
    /// Records actual loaded readiness only for the original live loading owner.
    pub fn loaded(
        &self,
        resident: &ResidentModelId,
        owner: &ResidentOwner,
        now: Counter,
    ) -> Result<ResourceLedger, ValidationErrors> {
        self.validate()?;
        let mut next = self.clone();
        let record = next.owned(resident, owner)?;
        if record.state != ResidentState::Loading || record.owner.expires_at_ms <= now {
            return Err(invalid());
        }
        record.state = ResidentState::Ready;
        ResourceLedger::new(next)
    }
    /// Protects a resident for one exact admitted request, not for the lifetime of a worker.
    pub fn begin_inference(
        &self,
        resident: &ResidentModelId,
        owner: &ResidentOwner,
        inference: InferenceId,
        now: Counter,
    ) -> Result<ResourceLedger, ValidationErrors> {
        self.validate()?;
        if self
            .residents
            .iter()
            .any(|item| item.active.contains(&inference))
        {
            return Err(invalid());
        }
        self.validate()?;
        let mut next = self.clone();
        let record = next.owned(resident, owner)?;
        if record.state != ResidentState::Ready || record.owner.expires_at_ms <= now {
            return Err(invalid());
        }
        record.active.push(inference);
        record.last_used_at_ms = record.last_used_at_ms.max(now);
        ResourceLedger::new(next)
    }
    /// Records confirmed request completion. EOF/transport loss must call uncertain instead.
    pub fn finish_inference(
        &self,
        resident: &ResidentModelId,
        owner: &ResidentOwner,
        inference: &InferenceId,
        now: Counter,
    ) -> Result<ResourceLedger, ValidationErrors> {
        self.validate()?;
        let mut next = self.clone();
        let record = next.owned(resident, owner)?;
        let position = record
            .active
            .iter()
            .position(|item| item == inference)
            .ok_or_else(invalid)?;
        record.active.remove(position);
        record.last_used_at_ms = record.last_used_at_ms.max(now);
        ResourceLedger::new(next)
    }
    /// Starts idle eviction without releasing memory claims before actual unload confirmation.
    pub fn unloading(
        &self,
        resident: &ResidentModelId,
        owner: &ResidentOwner,
        now: Counter,
    ) -> Result<ResourceLedger, ValidationErrors> {
        self.validate()?;
        let mut next = self.clone();
        let record = next.owned(resident, owner)?;
        if record.state != ResidentState::Ready
            || !record.active.is_empty()
            || record.owner.expires_at_ms <= now
        {
            return Err(invalid());
        }
        record.state = ResidentState::Unloading;
        ResourceLedger::new(next)
    }
    /// Retains all reservations and active-use facts after ownership or execution becomes uncertain.
    pub fn uncertain(
        &self,
        resident: &ResidentModelId,
        owner: &ResidentOwner,
    ) -> Result<ResourceLedger, ValidationErrors> {
        self.validate()?;
        let mut next = self.clone();
        let record = next.owned(resident, owner)?;
        if record.state == ResidentState::Stopped {
            return Err(invalid());
        }
        record.state = ResidentState::Uncertain;
        ResourceLedger::new(next)
    }
    /// Confirms the exact original execution is stopped; caller must supply actual owned-runner or
    /// helper termination facts. Expiry, service loss, EOF and a replacement PID are never proof.
    pub fn stopped(
        &self,
        resident: &ResidentModelId,
        owner: &ResidentOwner,
    ) -> Result<ResourceLedger, ValidationErrors> {
        self.validate()?;
        let mut next = self.clone();
        let record = next.owned(resident, owner)?;
        if record.state == ResidentState::Ready {
            return Err(invalid());
        }
        let released = std::mem::take(&mut record.reservations);
        record.active.clear();
        record.state = ResidentState::Stopped;
        next.reservations
            .retain(|item| !released.contains(&item.reservation_id));
        ResourceLedger::new(next)
    }
    fn owned(
        &mut self,
        resident: &ResidentModelId,
        owner: &ResidentOwner,
    ) -> Result<&mut ResidentRecord, ValidationErrors> {
        self.residents
            .iter_mut()
            .find(|item| {
                &item.resident_id == resident
                    && item.owner.node_id == owner.node_id
                    && item.owner.instance == owner.instance
                    && item.owner.fence == owner.fence
            })
            .ok_or_else(invalid)
    }
}

#[cfg(test)]
mod tests;
