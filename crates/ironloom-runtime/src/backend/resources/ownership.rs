//! Original process ownership and same-view crash observations, without adoption or signalling.
use super::state::ProcessOwner;
#[cfg(target_os = "linux")]
use super::state::{HelperIdentity, ProcessDomain};
use super::*;
#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
mod macos;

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
        Ok(ProcessOwner::Linux {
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
    #[cfg(target_os = "macos")]
    {
        macos::capture()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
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
    process::verify_gone(&identity).is_ok() && same_domain(domain)
}

/// Retains unsupported platforms and foreign observation domains as unknown.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn same_view(owner: &ProcessOwner) -> bool {
    match owner {
        #[cfg(target_os = "linux")]
        ProcessOwner::Linux { domain, .. } => same_domain(domain),
        #[cfg(target_os = "macos")]
        ProcessOwner::MacSdk { boot_session, .. } => macos::same_boot(boot_session),
        _ => false,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn original_disappeared(load: &super::state::LoadRecord) -> bool {
    match &load.process_owner {
        #[cfg(target_os = "linux")]
        ProcessOwner::Linux { identity, domain } => match &load.helper {
            Some(helper) => match &helper.child {
                Some(child) => disappeared(child, domain).await,
                None => false,
            },
            None => disappeared(identity, domain).await,
        },
        #[cfg(target_os = "macos")]
        ProcessOwner::MacSdk {
            boot_session,
            pid,
            birth_absolute,
        } if load.helper.is_none() => macos::disappeared(boot_session, *pid, *birth_absolute),
        _ => false,
    }
}

impl FactoryBackend {
    /// Observes original local execution after service loss without signalling, adopting or
    /// relaunching it. Only exact same-domain disappearance releases claims. Unknown observations
    /// and unrecorded helper identities retain all capacity and original once-only dispatch facts.
    pub async fn reconcile_engine_residencies(&self) -> Result<(), ServiceError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.reconcile_local_engines().await
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            // There is no supported original observation domain on this platform.
            Ok(())
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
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
            let gone = original_disappeared(load).await;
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
            if !same_view(&load.process_owner) {
                return Err(ServiceError::Conflict);
            }
            let resident = catalog
                .ledger
                .residents
                .iter()
                .find(|resident| resident.resident_id == id)
                .ok_or(ServiceError::Unavailable)?;
            let owner = resident.owner.clone();
            if let Some(helper) = &mut load.helper {
                helper.phase = HelperPhase::Stopped;
            }
            catalog.ledger = super::lifecycle::confirmed_stop(&catalog.ledger, &id, &owner)?;
        }
        let catalog = ResourceCatalog::new(catalog).map_err(ServiceError::Validation)?;
        self.commit_resource_catalog(transaction, current_revision, &catalog)
            .await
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
            let ProcessOwner::Linux { identity, domain } = &mut forged else {
                unreachable!()
            };
            let ProcessOwner::Linux {
                identity: original_identity,
                domain: original_domain,
            } = &original
            else {
                unreachable!()
            };
            match field {
                "pid" => identity.pid = Counter::new(original_identity.pid.get() + 1),
                "start" => identity.start = Counter::new(original_identity.start.get() + 1),
                "namespace" => domain.pid_namespace_inode += 1,
                "init" => domain.init_start = Counter::new(original_domain.init_start.get() + 1),
                _ => {
                    identity.boot = ActorId::new("foreign-boot").unwrap();
                    domain.boot = identity.boot.clone();
                }
            }
            assert!(require_current(&forged).is_err(), "{field}");
        }
    }

    #[tokio::test]
    async fn only_reaped_original_process_in_the_same_view_confirms_disappearance() {
        use ironloom_workers::process;
        let owner = capture_owner().unwrap();
        let ProcessOwner::Linux { domain, .. } = &owner else {
            unreachable!()
        };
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
        assert!(!disappeared(&identity, domain).await);
        let mut replaced = identity.clone();
        replaced.start = Counter::new(identity.start.get() + 1);
        assert!(!disappeared(&replaced, domain).await);
        assert!(child.try_wait().unwrap().is_none());
        child.start_kill().unwrap();
        child.wait().await.unwrap();
        assert!(disappeared(&identity, domain).await);
        for field in ["namespace", "init", "boot"] {
            let mut other = domain.clone();
            match field {
                "namespace" => other.pid_namespace_inode += 1,
                "init" => other.init_start = Counter::new(other.init_start.get() + 1),
                _ => other.boot = ActorId::new("other-boot").unwrap(),
            }
            assert!(!disappeared(&identity, &other).await, "{field}");
        }
    }
}
