//! Reconcile trusted hardware evidence without treating nodes, ordinals or partitions as pools.
use ironloom_core::{ActorId, DeviceId, HostId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Scope supplied by the selected trusted discovery mechanism, never inferred from a node ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HardwareScope {
    /// A vendor hardware UUID; observation on another host requires explicit reconciliation.
    Global,
    /// A hardware identity meaningful only within the enrolled physical host.
    Host,
}
/// Current hardware facts from a selected discovery mechanism on an enrolled physical host.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeviceEvidence {
    /// View identity; different containers may expose aliases of the same physical device.
    pub view_id: DeviceId,
    /// Physical host, distinct from every service/container node identifier.
    pub host_id: HostId,
    /// Vendor UUID or hardware key whose scope is explicitly known by the mechanism.
    pub hardware_key: ActorId,
    /// Whether the key is global or host-local.
    pub scope: HardwareScope,
    /// Physical parent view for a partition; absence denotes a full physical device.
    pub parent_id: Option<DeviceId>,
}
/// Durable relation from one observed alias or partition to one canonical physical pool.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeviceMapping {
    /// Exact evidence accepted when this mapping was reconciled.
    pub evidence: DeviceEvidence,
    /// Shared capacity identity, including for overlapping partitions.
    pub pool_id: DeviceId,
}
/// Conflicting or incomplete evidence blocks admission; it never creates another capacity pool.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdentityFailure {
    /// Discovery does not belong to the enrolled physical host.
    ForeignHost,
    /// A parent has not been reconciled as a physical device on this host.
    MissingParent,
    /// A view, hardware key or physical host conflicts with existing evidence.
    Ambiguous,
}

/// Returns the full updated registry only when every observed view reconciles unambiguously.
/// Callers must use current evidence for admission: a retained registry entry alone does not
/// establish that a device remains present after restart, driver change or repartitioning.
pub fn reconcile(
    known: &[DeviceMapping],
    host: &HostId,
    observed: &[DeviceEvidence],
) -> Result<Vec<DeviceMapping>, IdentityFailure> {
    validate_registry(known)?;
    let mut views = BTreeSet::new();
    for evidence in observed {
        if &evidence.host_id != host {
            return Err(IdentityFailure::ForeignHost);
        }
        if !views.insert(&evidence.view_id)
            || evidence.parent_id.as_ref() == Some(&evidence.view_id)
        {
            return Err(IdentityFailure::Ambiguous);
        }
        if known
            .iter()
            .any(|item| item.evidence.view_id == evidence.view_id && item.evidence != *evidence)
        {
            return Err(IdentityFailure::Ambiguous);
        }
        // A global UUID moving hosts cannot silently fork a second capacity pool while the
        // original owner may still hold allocations. Host-local keys may legitimately repeat.
        if known.iter().any(|item| {
            item.evidence.host_id == *host
                && item.evidence.hardware_key == evidence.hardware_key
                && item.evidence.scope != evidence.scope
        }) {
            return Err(IdentityFailure::Ambiguous);
        }
        if known.iter().any(|item| {
            evidence.scope == HardwareScope::Global
                && item.evidence.scope == HardwareScope::Global
                && item.evidence.hardware_key == evidence.hardware_key
                && item.evidence.host_id != *host
        }) {
            return Err(IdentityFailure::Ambiguous);
        }
    }
    let mut next = known.to_vec();
    // Parent devices are processed first, independent of discovery order.
    for evidence in observed.iter().filter(|item| item.parent_id.is_none()) {
        if next
            .iter()
            .any(|item| item.evidence.view_id == evidence.view_id)
        {
            continue;
        }
        let matching: Vec<_> = next
            .iter()
            .filter(|item| same_hardware(&item.evidence, evidence))
            .collect();
        if matching
            .iter()
            .any(|item| item.evidence.parent_id.is_some())
        {
            return Err(IdentityFailure::Ambiguous);
        }
        let pool = matching
            .first()
            .map_or_else(|| evidence.view_id.clone(), |item| item.pool_id.clone());
        next.push(DeviceMapping {
            evidence: evidence.clone(),
            pool_id: pool,
        });
    }
    for evidence in observed.iter().filter(|item| item.parent_id.is_some()) {
        if next
            .iter()
            .any(|item| item.evidence.view_id == evidence.view_id)
        {
            continue;
        }
        let parent = next
            .iter()
            .find(|item| {
                Some(&item.evidence.view_id) == evidence.parent_id.as_ref()
                    && item.evidence.host_id == *host
                    && item.evidence.parent_id.is_none()
            })
            .ok_or(IdentityFailure::MissingParent)?;
        let pool = parent.pool_id.clone();
        if next.iter().any(|item| {
            same_hardware(&item.evidence, evidence)
                && (item.pool_id != pool || item.evidence.parent_id.is_none())
        }) {
            return Err(IdentityFailure::Ambiguous);
        }
        next.push(DeviceMapping {
            evidence: evidence.clone(),
            pool_id: pool,
        });
    }
    validate_registry(&next)?;
    Ok(next)
}
fn same_hardware(left: &DeviceEvidence, right: &DeviceEvidence) -> bool {
    left.host_id == right.host_id
        && left.hardware_key == right.hardware_key
        && left.scope == right.scope
}
pub(super) fn validate_registry(known: &[DeviceMapping]) -> Result<(), IdentityFailure> {
    let mut views = BTreeSet::new();
    for item in known {
        if !views.insert(&item.evidence.view_id)
            || item.evidence.parent_id.as_ref() == Some(&item.evidence.view_id)
            || !known.iter().any(|root| {
                root.evidence.view_id == item.pool_id
                    && root.evidence.parent_id.is_none()
                    && root.pool_id == root.evidence.view_id
                    && root.evidence.host_id == item.evidence.host_id
            })
        {
            return Err(IdentityFailure::Ambiguous);
        }
        if known.iter().any(|other| {
            (same_hardware(&item.evidence, &other.evidence) && item.pool_id != other.pool_id)
                || (item.evidence.hardware_key == other.evidence.hardware_key
                    && ((item.evidence.scope == HardwareScope::Global
                        && other.evidence.scope == HardwareScope::Global
                        && item.evidence.host_id != other.evidence.host_id)
                        || (item.evidence.host_id == other.evidence.host_id
                            && item.evidence.scope != other.evidence.scope)))
        }) {
            return Err(IdentityFailure::Ambiguous);
        }
        if let Some(parent) = &item.evidence.parent_id
            && !known.iter().any(|root| {
                root.evidence.view_id == *parent
                    && root.evidence.parent_id.is_none()
                    && root.evidence.host_id == item.evidence.host_id
                    && root.pool_id == item.pool_id
            })
        {
            return Err(IdentityFailure::MissingParent);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn evidence(view: &str, key: &str, parent: Option<&str>) -> DeviceEvidence {
        DeviceEvidence {
            view_id: DeviceId::new(view).unwrap(),
            host_id: HostId::new("physical-host").unwrap(),
            hardware_key: ActorId::new(key).unwrap(),
            scope: HardwareScope::Global,
            parent_id: parent.map(|value| DeviceId::new(value).unwrap()),
        }
    }
    #[test]
    fn aliases_and_overlapping_partitions_keep_one_pool_across_restart() {
        let host = HostId::new("physical-host").unwrap();
        let initial = reconcile(&[], &host, &[evidence("gpu", "uuid", None)]).unwrap();
        let current = vec![
            evidence("partition-a", "slice-a", Some("container-view")),
            evidence("container-view", "uuid", None),
            evidence("partition-b", "slice-b", Some("gpu")),
        ];
        let next = reconcile(&initial, &host, &current).unwrap();
        assert_eq!(next.len(), 4);
        assert!(next.iter().all(|item| item.pool_id.as_str() == "gpu"));
        assert_eq!(reconcile(&next, &host, &current).unwrap(), next);
    }
    #[test]
    fn changed_hardware_unknown_parent_and_foreign_host_never_create_capacity() {
        let host = HostId::new("physical-host").unwrap();
        let initial = reconcile(&[], &host, &[evidence("gpu", "uuid", None)]).unwrap();
        assert_eq!(
            reconcile(&initial, &host, &[evidence("gpu", "replacement", None)]),
            Err(IdentityFailure::Ambiguous)
        );
        assert_eq!(
            reconcile(
                &initial,
                &host,
                &[evidence("slice", "slice", Some("missing"))]
            ),
            Err(IdentityFailure::MissingParent)
        );
        assert_eq!(
            reconcile(
                &initial,
                &HostId::new("service-node").unwrap(),
                &[evidence("gpu", "uuid", None)]
            ),
            Err(IdentityFailure::ForeignHost)
        );
    }
    #[test]
    fn global_identity_host_changes_block_but_host_local_keys_can_repeat() {
        let host = HostId::new("physical-host").unwrap();
        let initial = reconcile(&[], &host, &[evidence("gpu", "uuid", None)]).unwrap();
        let other = HostId::new("other-host").unwrap();
        let mut current = evidence("other-view", "uuid", None);
        current.host_id = other.clone();
        assert_eq!(
            reconcile(&initial, &other, &[current.clone()]),
            Err(IdentityFailure::Ambiguous)
        );
        current.scope = HardwareScope::Host;
        assert_eq!(reconcile(&initial, &other, &[current]).unwrap().len(), 2);
    }
    #[test]
    fn corrupt_duplicate_pools_are_not_accepted_as_prior_truth() {
        let host = HostId::new("physical-host").unwrap();
        let first = DeviceMapping {
            evidence: evidence("gpu-a", "uuid", None),
            pool_id: DeviceId::new("gpu-a").unwrap(),
        };
        let second = DeviceMapping {
            evidence: evidence("gpu-b", "uuid", None),
            pool_id: DeviceId::new("gpu-b").unwrap(),
        };
        assert_eq!(
            reconcile(&[first, second], &host, &[]),
            Err(IdentityFailure::Ambiguous)
        );
    }
}
