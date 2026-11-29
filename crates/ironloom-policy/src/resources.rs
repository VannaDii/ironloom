//! Pure admission against canonical physical pools; expiry is never reclaimed capacity.
/// Stable physical-host and partition evidence reconciliation.
pub mod identity;
/// Validated current ownership, admission and reconciliation state.
pub mod ledger;

use crate::factory::ResourceReservation;
use ironloom_core::{DeviceId, ResidentModelId};
use std::collections::BTreeSet;

/// Current observation and explicit infrastructure policy for one physical capacity pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PoolCapacity {
    /// Reconciled parent pool, shared by aliases and overlapping partitions.
    pub device_id: DeviceId,
    /// Observed physical memory; absence blocks only admission to this pool.
    pub total_bytes: Option<u64>,
    /// Observed total allocation, including Ironloom and unrelated processes.
    pub used_bytes: Option<u64>,
    /// Separately measured unrelated allocation, when the adapter can attribute it.
    pub external_used_bytes: Option<u64>,
    /// Explicit memory margin; never inferred from model or device defaults.
    pub headroom_bytes: u64,
    /// Explicit shared concurrent-request capacity across engines.
    pub concurrency: u64,
}

/// Additional allocation for one canonical pool in an atomic admission decision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PoolDemand {
    /// Reconciled physical parent, rather than an independently counted partition.
    pub device_id: DeviceId,
    /// Complete additional weights, cache, draft and runtime memory demand.
    pub bytes: u64,
    /// Additional configured concurrent-request slots.
    pub concurrency: u64,
}

/// A refusal never authorizes allocation or eviction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdmissionFailure {
    /// Missing, duplicated or malformed canonical selection or explicit policy.
    Invalid,
    /// Capacity or current pressure cannot be established safely.
    Unknown,
    /// Current memory pressure and retained reservations leave insufficient room.
    Memory,
    /// Other retained reservations consume the configured concurrency limit.
    Concurrency,
}

/// Checks the entire placement without mutating any pool. Callers persist all reservations
/// in one owning transaction only after this succeeds. Every retained reservation counts,
/// including expired owners and uncertain executions; only reconciled release removes it.
pub fn admit(
    pools: &[PoolCapacity],
    retained: &[ResourceReservation],
    demand: &[PoolDemand],
) -> Result<(), AdmissionFailure> {
    let mut seen = BTreeSet::new();
    if demand.is_empty()
        || demand
            .iter()
            .any(|item| item.bytes == 0 || item.concurrency == 0 || !seen.insert(&item.device_id))
    {
        return Err(AdmissionFailure::Invalid);
    }
    for requested in demand {
        let mut matching = pools
            .iter()
            .filter(|pool| pool.device_id == requested.device_id);
        let pool = matching.next().ok_or(AdmissionFailure::Unknown)?;
        if matching.next().is_some() || pool.concurrency == 0 {
            return Err(AdmissionFailure::Invalid);
        }
        let total = pool.total_bytes.ok_or(AdmissionFailure::Unknown)?;
        let observed = pool.used_bytes.ok_or(AdmissionFailure::Unknown)?;
        if observed > total
            || pool
                .external_used_bytes
                .is_some_and(|value| value > observed)
        {
            return Err(AdmissionFailure::Unknown);
        }
        let mut bytes = 0_u64;
        let mut slots = 0_u64;
        let mut identities = BTreeSet::new();
        for reservation in retained
            .iter()
            .filter(|item| item.device_id == requested.device_id)
        {
            if !identities.insert(&reservation.reservation_id) {
                return Err(AdmissionFailure::Invalid);
            }
            bytes = bytes
                .checked_add(reservation.bytes.get())
                .ok_or(AdmissionFailure::Memory)?;
            slots = slots
                .checked_add(reservation.concurrency.get())
                .ok_or(AdmissionFailure::Concurrency)?;
        }
        // Retained claims may still be entirely unallocated. Neither total observed use nor
        // external attribution establishes which original claims cover an existing allocation.
        // Count both until exact coverage is established; a maximum can overcommit pending loads.
        let pressure = bytes
            .checked_add(observed)
            .ok_or(AdmissionFailure::Memory)?;
        if pressure
            .checked_add(pool.headroom_bytes)
            .and_then(|value| value.checked_add(requested.bytes))
            .is_none_or(|value| value > total)
        {
            return Err(AdmissionFailure::Memory);
        }
        if slots
            .checked_add(requested.concurrency)
            .is_none_or(|value| value > pool.concurrency)
        {
            return Err(AdmissionFailure::Concurrency);
        }
    }
    Ok(())
}

/// Current service-owned residency observation; worker lifetime is deliberately absent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EvictionCandidate {
    /// Loaded instance, distinct from request or session identity.
    pub resident_id: ResidentModelId,
    /// All canonical pools occupied by this exact placement.
    pub device_ids: Vec<DeviceId>,
    /// Unknown activity protects the resident just like an active request.
    pub active_requests: Option<u64>,
    /// Last confirmed inference use, used only for idle LRU ordering.
    pub last_used_at_ms: u64,
    /// False protects loading, unloading, lost or otherwise uncertain ownership.
    pub ownership_current: bool,
}

/// Orders only confirmed idle residents intersecting the constrained placement.
/// This is a plan, never reclaimed capacity: unload must be confirmed and pressure
/// reobserved before a subsequent admission transaction can use the released space.
pub fn eviction_order<'a>(
    candidates: &'a [EvictionCandidate],
    constrained: &[DeviceId],
) -> Vec<&'a EvictionCandidate> {
    let mut eligible: Vec<_> = candidates
        .iter()
        .filter(|candidate| {
            candidate.ownership_current
                && candidate.active_requests == Some(0)
                && candidate
                    .device_ids
                    .iter()
                    .any(|pool| constrained.contains(pool))
        })
        .collect();
    eligible.sort_by(|left, right| {
        left.last_used_at_ms
            .cmp(&right.last_used_at_ms)
            .then_with(|| left.resident_id.cmp(&right.resident_id))
    });
    eligible
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::ResourceReservationData;
    use ironloom_core::{ActorId, Counter, NodeId, ReservationId};

    fn pool() -> PoolCapacity {
        PoolCapacity {
            device_id: DeviceId::new("physical").unwrap(),
            total_bytes: Some(100),
            used_bytes: Some(20),
            external_used_bytes: None,
            headroom_bytes: 10,
            concurrency: 4,
        }
    }
    fn demand(bytes: u64) -> Vec<PoolDemand> {
        vec![PoolDemand {
            device_id: DeviceId::new("physical").unwrap(),
            bytes,
            concurrency: 1,
        }]
    }
    fn reservation(id: &str, bytes: u64) -> ResourceReservation {
        ResourceReservation::new(ResourceReservationData {
            reservation_id: ReservationId::new(id).unwrap(),
            authority_id: ActorId::new("installation").unwrap(),
            node_id: NodeId::new("other-node").unwrap(),
            device_id: DeviceId::new("physical").unwrap(),
            partition_id: Some(DeviceId::new("partition").unwrap()),
            fence: Counter::new(1),
            bytes: Counter::new(bytes),
            concurrency: Counter::new(2),
            expires_at_ms: Counter::new(1),
        })
        .unwrap()
    }
    #[test]
    fn expired_partition_reservations_still_consume_the_parent_pool() {
        let claims = vec![reservation("first", 50), reservation("second", 20)];
        assert_eq!(
            admit(&[pool()], &claims, &demand(21)),
            Err(AdmissionFailure::Memory)
        );
        let mut no_observed_use = pool();
        no_observed_use.used_bytes = Some(0);
        assert_eq!(
            admit(&[no_observed_use], &claims, &demand(20)),
            Err(AdmissionFailure::Concurrency)
        );
        assert_eq!(admit(&[pool()], &claims[..1], &demand(20)), Ok(()));
    }
    #[test]
    fn pending_load_and_unattributed_pressure_are_both_retained() {
        // The first claim has not allocated any memory yet; all observed use can be unrelated.
        // max(60,20)+10+30 would incorrectly admit a combined 120-byte commitment into 100.
        let pending = reservation("pending-load", 60);
        assert_eq!(
            admit(&[pool()], std::slice::from_ref(&pending), &demand(30)),
            Err(AdmissionFailure::Memory)
        );
        assert_eq!(
            admit(&[pool()], std::slice::from_ref(&pending), &demand(10)),
            Ok(())
        );
        let mut attributed = pool();
        attributed.external_used_bytes = Some(20);
        assert_eq!(
            admit(&[attributed], &[pending], &demand(30)),
            Err(AdmissionFailure::Memory)
        );
    }
    #[test]
    fn observations_and_external_pressure_never_turn_unknown_into_zero() {
        let mut value = pool();
        value.used_bytes = None;
        assert_eq!(
            admit(&[value.clone()], &[], &demand(1)),
            Err(AdmissionFailure::Unknown)
        );
        value.used_bytes = Some(80);
        assert_eq!(
            admit(&[value.clone()], &[], &demand(11)),
            Err(AdmissionFailure::Memory)
        );
        value.used_bytes = Some(60);
        value.external_used_bytes = Some(30);
        assert_eq!(
            admit(&[value.clone()], &[reservation("first", 50)], &demand(11)),
            Err(AdmissionFailure::Memory)
        );
        value.external_used_bytes = Some(61);
        assert_eq!(
            admit(&[value], &[], &demand(1)),
            Err(AdmissionFailure::Unknown)
        );
    }
    #[test]
    fn overlapping_views_and_duplicate_claims_cannot_be_counted_as_distinct_capacity() {
        let requested = demand(1);
        assert_eq!(
            admit(&[pool(), pool()], &[], &requested),
            Err(AdmissionFailure::Invalid)
        );
        assert_eq!(
            admit(
                &[pool()],
                &[],
                &[requested[0].clone(), requested[0].clone()]
            ),
            Err(AdmissionFailure::Invalid)
        );
        let claim = reservation("same", 10);
        assert_eq!(
            admit(&[pool()], &[claim.clone(), claim], &requested),
            Err(AdmissionFailure::Invalid)
        );
    }
    #[test]
    fn arithmetic_overflow_is_a_refusal() {
        let mut value = pool();
        value.total_bytes = Some(u64::MAX);
        value.headroom_bytes = u64::MAX;
        assert_eq!(
            admit(&[value], &[], &demand(1)),
            Err(AdmissionFailure::Memory)
        );
    }
    #[test]
    fn lru_protects_active_unknown_and_lost_owners_but_not_idle_workers() {
        let candidate = |id: &str, active, current, used| EvictionCandidate {
            resident_id: ResidentModelId::new(id).unwrap(),
            device_ids: vec![DeviceId::new("physical").unwrap()],
            active_requests: active,
            last_used_at_ms: used,
            ownership_current: current,
        };
        let residents = vec![
            candidate("active", Some(1), true, 1),
            candidate("unknown", None, true, 2),
            candidate("lost", Some(0), false, 3),
            candidate("idle-new", Some(0), true, 20),
            candidate("idle-old", Some(0), true, 10),
        ];
        let order = eviction_order(&residents, &[DeviceId::new("physical").unwrap()]);
        assert_eq!(
            order
                .iter()
                .map(|item| item.resident_id.as_str())
                .collect::<Vec<_>>(),
            vec!["idle-old", "idle-new"]
        );
        assert!(eviction_order(&residents, &[DeviceId::new("unrelated").unwrap()]).is_empty());
    }
}
