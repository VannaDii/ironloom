//! Original process ownership and same-view crash observations, without adoption or signalling.
use super::state::ProcessOwner;
#[cfg(target_os = "linux")]
use super::state::{HelperIdentity, ProcessDomain};
use super::*;

/// Captures the original service before reservation admission, never a caller-supplied PID.
pub(super) fn capture_owner() -> Result<ProcessOwner, ServiceError> {
    #[cfg(target_os = "linux")]
    {
        use ironloom_workers::process::{self, domain::Observation};
        let Observation::Known(domain) = process::domain::observe() else {
            return Err(ServiceError::Unavailable);
        };
        let identity =
            process::identity(std::process::id()).map_err(|_| ServiceError::Unavailable)?;
        if identity.boot != domain.boot
            || process::domain::observe() != Observation::Known(domain.clone())
        {
            return Err(ServiceError::Unavailable);
        }
        Ok(ProcessOwner {
            identity: HelperIdentity {
                boot: identity.boot,
                pid: Counter::new(u64::from(identity.pid)),
                start: identity.start,
            },
            domain: ProcessDomain {
                boot: domain.boot,
                pid_namespace_device: domain.pid_namespace_device,
                pid_namespace_inode: domain.pid_namespace_inode,
                init_start: domain.init_start,
            },
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(ServiceError::Unavailable)
    }
}

/// A recovered instance identifier never grants the previous OS process's live authority.
pub(super) fn require_current(original: &ProcessOwner) -> Result<(), ServiceError> {
    if &capture_owner()? != original {
        return Err(ServiceError::Conflict);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn same_domain(original: &ProcessDomain) -> bool {
    use ironloom_workers::process::domain::{Observation, observe};
    matches!(observe(), Observation::Known(current) if current.boot == original.boot
        && current.pid_namespace_device == original.pid_namespace_device
        && current.pid_namespace_inode == original.pid_namespace_inode
        && current.init_start == original.init_start)
}

/// Confirms disappearance only through the original proc view. A changed start/boot, live process,
/// failed observation or different namespace remains unknown, even if the numeric PID is absent.
#[cfg(target_os = "linux")]
async fn disappeared(original: &HelperIdentity, domain: &ProcessDomain) -> bool {
    use ironloom_workers::process::{self, Identity};
    const OBSERVATION_DEADLINE: std::time::Duration = std::time::Duration::from_millis(1);
    if original.boot != domain.boot || !same_domain(domain) {
        return false;
    }
    let Ok(pid) = u32::try_from(original.pid.get()) else {
        return false;
    };
    let identity = Identity {
        boot: original.boot.clone(),
        pid,
        start: original.start,
    };
    process::wait_gone(&identity, OBSERVATION_DEADLINE)
        .await
        .is_ok()
        && same_domain(domain)
}

impl FactoryBackend {
    /// Observes original local execution after service loss without signalling, adopting or
    /// relaunching it. Only exact same-domain disappearance releases claims. Unknown observations
    /// and unrecorded helper identities retain all capacity and original once-only dispatch facts.
    pub async fn reconcile_engine_residencies(&self) -> Result<(), ServiceError> {
        #[cfg(target_os = "linux")]
        {
            self.reconcile_local_engines().await
        }
        #[cfg(not(target_os = "linux"))]
        {
            // There is no supported original observation domain on this platform.
            Ok(())
        }
    }

    #[cfg(target_os = "linux")]
    async fn reconcile_local_engines(&self) -> Result<(), ServiceError> {
        use super::state::HelperPhase;
        use ironloom_policy::resources::ledger::ResidentState;
        // Drop the catalog lock before observing any process. The subsequent revision comparison
        // prevents observations from overwriting concurrent owner progress or renewal.
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (revision, snapshot) = resource_state(&mut transaction).await?;
        transaction.commit().await.map_err(database)?;
        let mut stopped = BTreeSet::new();
        for resident in &snapshot.ledger.residents {
            if resident.owner.node_id != self.infrastructure.node_id
                || resident.state == ResidentState::Stopped
            {
                continue;
            }
            let load = snapshot
                .loads
                .iter()
                .find(|load| load.resident_id == resident.resident_id)
                .ok_or(ServiceError::Unavailable)?;
            let original = &load.process_owner;
            let gone = match &load.helper {
                Some(helper) => match &helper.child {
                    Some(child) => disappeared(child, &original.domain).await,
                    // A launch intent does not prove no process escaped its last observation.
                    None => false,
                },
                None => disappeared(&original.identity, &original.domain).await,
            };
            if gone {
                stopped.insert(resident.resident_id.clone());
            }
        }
        if stopped.is_empty() {
            return Ok(());
        }
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (current_revision, current) = resource_state(&mut transaction).await?;
        if current_revision != revision || value(&current)? != value(&snapshot)? {
            return Err(ServiceError::Conflict);
        }
        let mut catalog = (*current).clone();
        for id in stopped {
            let load = catalog
                .loads
                .iter_mut()
                .find(|load| load.resident_id == id)
                .ok_or(ServiceError::Unavailable)?;
            // Recheck the original domain after the awaited transaction acquisition too.
            if !same_domain(&load.process_owner.domain) {
                return Err(ServiceError::Conflict);
            }
            let resident = catalog
                .ledger
                .residents
                .iter()
                .find(|resident| resident.resident_id == id)
                .ok_or(ServiceError::Unavailable)?;
            let owner = resident.owner.clone();
            let affected: BTreeSet<_> = catalog
                .ledger
                .reservations
                .iter()
                .filter(|claim| resident.reservations.contains(&claim.reservation_id))
                .map(|claim| claim.device_id.clone())
                .collect();
            if let Some(helper) = &mut load.helper {
                helper.phase = HelperPhase::Stopped;
            }
            catalog.ledger = catalog
                .ledger
                .uncertain(&id, &owner)
                .and_then(|ledger| ledger.stopped(&id, &owner))
                .map_err(|_| ServiceError::Conflict)?;
            // Kernel disappearance confirms the original execution stopped, not current free GPU
            // memory. Existing trusted pressure refresh must precede another pool admission.
            let mut ledger = (*catalog.ledger).clone();
            for pool in &mut ledger.pools {
                if affected.contains(&pool.device_id) {
                    pool.used_bytes = None;
                    pool.external_used_bytes = None;
                }
            }
            catalog.ledger = ResourceLedger::new(ledger).map_err(ServiceError::Validation)?;
        }
        let catalog = ResourceCatalog::new(catalog).map_err(ServiceError::Validation)?;
        transaction
            .save(current_revision, &value(&catalog)?)
            .await
            .map_err(database)?;
        transaction.commit().await.map_err(database)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn current_process_authority_cannot_be_borrowed_by_instance_or_pid_reuse() {
        let original = capture_owner().unwrap();
        require_current(&original).unwrap();
        for field in ["pid", "start", "namespace", "init", "boot"] {
            let mut forged = original.clone();
            match field {
                "pid" => forged.identity.pid = Counter::new(original.identity.pid.get() + 1),
                "start" => forged.identity.start = Counter::new(original.identity.start.get() + 1),
                "namespace" => forged.domain.pid_namespace_inode += 1,
                "init" => {
                    forged.domain.init_start = Counter::new(original.domain.init_start.get() + 1)
                }
                _ => {
                    forged.identity.boot = ActorId::new("foreign-boot").unwrap();
                    forged.domain.boot = forged.identity.boot.clone();
                }
            }
            assert!(require_current(&forged).is_err(), "{field}");
        }
    }

    #[tokio::test]
    async fn only_reaped_original_process_in_the_same_view_confirms_disappearance() {
        use ironloom_workers::process;
        let owner = capture_owner().unwrap();
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let observed = process::identity(child.id().unwrap()).unwrap();
        let identity = HelperIdentity {
            boot: observed.boot,
            pid: Counter::new(u64::from(observed.pid)),
            start: observed.start,
        };
        assert!(!disappeared(&identity, &owner.domain).await);
        let mut replaced = identity.clone();
        replaced.start = Counter::new(identity.start.get() + 1);
        assert!(!disappeared(&replaced, &owner.domain).await);
        assert!(child.try_wait().unwrap().is_none());
        child.start_kill().unwrap();
        child.wait().await.unwrap();
        assert!(disappeared(&identity, &owner.domain).await);
        for field in ["namespace", "init", "boot"] {
            let mut other = owner.domain.clone();
            match field {
                "namespace" => other.pid_namespace_inode += 1,
                "init" => other.init_start = Counter::new(other.init_start.get() + 1),
                _ => other.boot = ActorId::new("other-boot").unwrap(),
            }
            assert!(!disappeared(&identity, &other).await, "{field}");
        }
    }
}
