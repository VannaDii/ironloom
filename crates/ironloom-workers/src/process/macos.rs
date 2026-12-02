//! Original Mac process observations and finite best-effort reconciliation, never namespace proof.
use crate::sandbox::SandboxError;
use ironloom_core::{ActorId, Counter};
use libproc::{
    bsd_info::BSDInfo,
    pid_rusage::{RUsageInfoV0, pidrusage},
    proc_pid::{kproc_info_raw, pidinfo},
    processes::{ProcFilter, pids_by_type},
};
use nix::{
    fcntl::{FcntlArg, FdFlag, fcntl},
    sys::{
        event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue},
        signal::{Signal, killpg},
        time::TimeSpec,
    },
    unistd::{Pid, getpgid, getsid},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use sysctl::Sysctl;

const BOOT_SESSION: &str = "kern.bootsessionuuid";
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PROCESSES: usize = 1_000_000;
const MICROS_PER_SECOND: u64 = 1_000_000;
const VANISHED_PROCESS: &str = "No process found with pid ";
fn vanished_entry(pid: u32, error: &str, absence: Result<(), nix::errno::Errno>) -> bool {
    error == format!("{VANISHED_PROCESS}{pid}") && absence == Err(nix::errno::Errno::ESRCH)
}

/// Exact original child identity. `start` is Darwin absolute birth time, not Linux start ticks.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// Original positive PID, never sufficient alone to signal a process.
    pub pid: u32,
    /// Original kernel boot-session UUID.
    pub boot: ActorId,
    /// Original process birth in kernel absolute clock units.
    pub start: Counter,
}
/// Reads the current actual boot-session identity without process or device initialization.
pub fn boot_identity() -> Result<ActorId, SandboxError> {
    let sysctl::CtlValue::String(text) = sysctl::Ctl::new(BOOT_SESSION)
        .and_then(|value| value.value())
        .map_err(|_| SandboxError)?
    else {
        return Err(SandboxError);
    };
    let value = uuid::Uuid::parse_str(&text).map_err(|_| SandboxError)?;
    if value.is_nil() {
        return Err(SandboxError);
    }
    ActorId::new(value.to_string()).map_err(|_| SandboxError)
}
/// Captures the actual PID and birth between equal boot observations, without adoption.
pub fn identity(pid: u32) -> Result<Identity, SandboxError> {
    let native = i32::try_from(pid)
        .ok()
        .filter(|value| *value > 0)
        .ok_or(SandboxError)?;
    let boot = boot_identity()?;
    let birth = pidrusage::<RUsageInfoV0>(native)
        .map_err(|_| SandboxError)?
        .ri_proc_start_abstime;
    if birth == 0 || boot_identity()? != boot {
        return Err(SandboxError);
    }
    Ok(Identity {
        pid,
        boot,
        start: Counter::new(birth),
    })
}
/// Verifies one reported blocked payload is still the actual child of the original helper.
pub fn child_identity(pid: u32, parent: &Identity) -> Result<Identity, SandboxError> {
    if pid == parent.pid || identity(parent.pid)? != *parent {
        return Err(SandboxError);
    }
    let observed = identity(pid)?;
    let info = pidinfo::<BSDInfo>(i32::try_from(pid).map_err(|_| SandboxError)?, 0)
        .map_err(|_| SandboxError)?;
    if info.pbi_ppid != parent.pid || observed.boot != parent.boot || identity(pid)? != observed {
        return Err(SandboxError);
    }
    Ok(observed)
}

pub(crate) struct ExitObservation {
    queue: Kqueue,
}
impl ExitObservation {
    pub(crate) fn new(original: &Identity) -> Result<Self, SandboxError> {
        if identity(original.pid)? != *original {
            return Err(SandboxError);
        }
        let queue = Kqueue::new().map_err(|_| SandboxError)?;
        fcntl(&queue, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(|_| SandboxError)?;
        let event = KEvent::new(
            original.pid as _,
            EventFilter::EVFILT_PROC,
            EvFlags::EV_ADD | EvFlags::EV_RECEIPT,
            FilterFlag::NOTE_EXIT | FilterFlag::NOTE_EXITSTATUS | FilterFlag::NOTE_FORK,
            0,
            0,
        );
        let mut receipt = [event];
        let count = queue
            .kevent(
                &[event],
                &mut receipt,
                Some(*TimeSpec::from_duration(Duration::ZERO).as_ref()),
            )
            .map_err(|_| SandboxError)?;
        if count != 1
            || !receipt[0].flags().contains(EvFlags::EV_ERROR)
            || receipt[0].data() != 0
            || identity(original.pid)? != *original
        {
            return Err(SandboxError);
        }
        Ok(Self { queue })
    }
    pub(crate) async fn wait(self, deadline: Duration) -> Result<i32, SandboxError> {
        tokio::task::spawn_blocking(move || self.wait_blocking(Some(deadline)))
            .await
            .map_err(|_| SandboxError)?
    }
    pub(crate) fn wait_blocking(self, deadline: Option<Duration>) -> Result<i32, SandboxError> {
        let expires = deadline
            .map(|value| {
                std::time::Instant::now()
                    .checked_add(value)
                    .ok_or(SandboxError)
            })
            .transpose()?;
        loop {
            let remaining = expires
                .map(|value| {
                    value
                        .checked_duration_since(std::time::Instant::now())
                        .ok_or(SandboxError)
                })
                .transpose()?;
            let mut events = [KEvent::new(
                0,
                EventFilter::EVFILT_PROC,
                EvFlags::empty(),
                FilterFlag::empty(),
                0,
                0,
            )];
            let count = self
                .queue
                .kevent(
                    &[],
                    &mut events,
                    remaining.map(|value| *TimeSpec::from_duration(value).as_ref()),
                )
                .map_err(|_| SandboxError)?;
            if count != 1 || events[0].flags().contains(EvFlags::EV_ERROR) {
                return Err(SandboxError);
            }
            if events[0].fflags().contains(FilterFlag::NOTE_EXIT) {
                return i32::try_from(events[0].data()).map_err(|_| SandboxError);
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ProcessFact {
    parent: u32,
    seconds: u64,
    micros: u64,
}
/// One finite system view, with explicit observational limitations rather than an atomic census.
pub(crate) struct Snapshot {
    boot: ActorId,
    processes: BTreeMap<u32, ProcessFact>,
}
impl Snapshot {
    pub(crate) fn capture() -> Result<Self, SandboxError> {
        let boot = boot_identity()?;
        let pids = pids_by_type(ProcFilter::All).map_err(|_| SandboxError)?;
        if pids.is_empty() || pids.len() >= MAX_PROCESSES {
            return Err(SandboxError);
        }
        let mut processes = BTreeMap::new();
        for pid in pids.into_iter().filter(|pid| *pid != 0) {
            // The public safe KERN_PROC_PID wrapper supplies the same system-view
            // birth/parent facts for protected system processes that deny BSDInfo.
            // p_un is the SDK's p_starttime timeval, not the absolute-clock identity.
            let native = i32::try_from(pid).map_err(|_| SandboxError)?;
            let info = match kproc_info_raw(native) {
                Ok(info) => info,
                // A finite inventory can include a process reaped before this lookup.
                // Skip only the library's explicit no-entry result AND current ESRCH;
                // permission, malformed metadata and all other errors remain uncertainty.
                Err(error)
                    if vanished_entry(
                        pid,
                        &error,
                        nix::sys::signal::kill(Pid::from_raw(native), None),
                    ) =>
                {
                    continue;
                }
                Err(_) => return Err(SandboxError),
            };
            let seconds = u64::try_from(info.kp_proc.p_un.tv_sec).map_err(|_| SandboxError)?;
            let micros = u64::try_from(info.kp_proc.p_un.tv_usec).map_err(|_| SandboxError)?;
            let parent = u32::try_from(info.kp_eproc.e_ppid).map_err(|_| SandboxError)?;
            if u32::try_from(info.kp_proc.p_pid).map_err(|_| SandboxError)? != pid
                || seconds == 0
                || micros >= MICROS_PER_SECOND
                || processes
                    .insert(
                        pid,
                        ProcessFact {
                            parent,
                            seconds,
                            micros,
                        },
                    )
                    .is_some()
            {
                return Err(SandboxError);
            }
        }
        if processes.is_empty() || boot_identity()? != boot {
            return Err(SandboxError);
        }
        Ok(Self { boot, processes })
    }
    /// This is the approved finite observational receipt, not proof that a non-atomic
    /// OS inventory contains every process. New unaccounted/orphaned work stays uncertain.
    pub(crate) fn reconcile(
        &self,
        current: &Self,
        original: &Identity,
        payload: &Identity,
    ) -> Result<(), SandboxError> {
        if self.boot != current.boot
            || original.boot != current.boot
            || payload.boot != current.boot
            || current.processes.contains_key(&original.pid)
            || current.processes.contains_key(&payload.pid)
        {
            return Err(SandboxError);
        }
        for (pid, fact) in &current.processes {
            if self.unchanged(*pid, fact) {
                continue;
            }
            let mut visited = BTreeSet::new();
            let mut cursor = *pid;
            loop {
                if cursor == original.pid || cursor == payload.pid || !visited.insert(cursor) {
                    return Err(SandboxError);
                }
                let fact = current.processes.get(&cursor).ok_or(SandboxError)?;
                if self.unchanged(cursor, fact) {
                    break;
                }
                if fact.parent <= 1 {
                    return Err(SandboxError);
                }
                cursor = fact.parent;
            }
        }
        Ok(())
    }
    fn unchanged(&self, pid: u32, fact: &ProcessFact) -> bool {
        self.processes
            .get(&pid)
            .is_some_and(|before| before.seconds == fact.seconds && before.micros == fact.micros)
    }
}

/// Stops the original anchored session/group only while its exact helper identity is live.
/// Unattributed host PIDs are never signalled; failure leaves cleanup uncertain.
pub async fn stop(
    child: &mut tokio::process::Child,
    original: &Identity,
) -> Result<std::process::ExitStatus, SandboxError> {
    if child.id() != Some(original.pid) || identity(original.pid)? != *original {
        return Err(SandboxError);
    }
    let pid = Pid::from_raw(i32::try_from(original.pid).map_err(|_| SandboxError)?);
    if getpgid(Some(pid)).map_err(|_| SandboxError)? != pid
        || getsid(Some(pid)).map_err(|_| SandboxError)? != pid
    {
        return Err(SandboxError);
    }
    killpg(pid, Signal::SIGKILL).map_err(|_| SandboxError)?;
    tokio::time::timeout(STOP_TIMEOUT, child.wait())
        .await
        .map_err(|_| SandboxError)?
        .map_err(|_| SandboxError)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    const TEST_DEADLINE: Duration = Duration::from_secs(5);
    struct OwnedChild(std::process::Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    #[tokio::test]
    async fn actual_original_exit_observation_retains_status_after_reaping_and_denies_reuse() {
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "read release; exit 7"])
            .stdin(std::process::Stdio::piped());
        let mut child = OwnedChild(command.spawn().unwrap());
        let original = identity(child.0.id()).unwrap();
        let mut wrong = original.clone();
        wrong.start = Counter::new(original.start.get() + 1);
        assert!(ExitObservation::new(&wrong).is_err());
        let exit = ExitObservation::new(&original).unwrap();
        use std::io::Write;
        child
            .0
            .stdin
            .take()
            .unwrap()
            .write_all(b"release\n")
            .unwrap();
        let status = child.0.wait().unwrap();
        assert_eq!(status.code(), Some(7));
        assert_eq!(exit.wait(TEST_DEADLINE).await.unwrap(), status.into_raw());
    }
    #[test]
    fn vanished_entry_requires_exact_requested_pid_and_current_typed_absence() {
        use nix::errno::Errno;
        let message = format!("{VANISHED_PROCESS}42");
        assert!(vanished_entry(42, &message, Err(Errno::ESRCH)));
        assert!(!vanished_entry(43, &message, Err(Errno::ESRCH)));
        assert!(!vanished_entry(42, "permission denied", Err(Errno::ESRCH)));
        assert!(!vanished_entry(
            42,
            "other metadata error",
            Err(Errno::ESRCH)
        ));
        assert!(!vanished_entry(42, &message, Err(Errno::EPERM)));
        assert!(!vanished_entry(42, &message, Ok(())));
    }

    #[test]
    fn actual_system_snapshot_uses_real_birth_and_parent_facts() {
        let observed = Snapshot::capture().expect("actual finite system observation unavailable");
        assert_eq!(observed.boot, boot_identity().unwrap());
        let current = observed.processes.get(&std::process::id()).unwrap();
        assert_eq!(current.parent, nix::unistd::getppid().as_raw() as u32);
        assert!(current.seconds > 0);
    }
    fn fact(parent: u32, birth: u64) -> ProcessFact {
        ProcessFact {
            parent,
            seconds: birth,
            micros: 0,
        }
    }
    #[test]
    fn reconciliation_accepts_finished_forks_but_not_observed_orphans_reuse_or_missing_ancestry() {
        let boot = ActorId::new("boot").unwrap();
        let root = Identity {
            pid: 20,
            boot: boot.clone(),
            start: Counter::new(5),
        };
        let payload = Identity {
            pid: 21,
            boot: boot.clone(),
            start: Counter::new(6),
        };
        let baseline = Snapshot {
            boot: boot.clone(),
            processes: BTreeMap::from([(1, fact(0, 1)), (10, fact(1, 2)), (20, fact(10, 5))]),
        };
        let mut current = Snapshot {
            boot,
            processes: BTreeMap::from([(1, fact(0, 1)), (10, fact(1, 2)), (30, fact(10, 8))]),
        };
        assert!(baseline.reconcile(&current, &root, &payload).is_ok());
        for (pid, observed) in [
            (31, fact(1, 8)),
            (31, fact(20, 8)),
            (31, fact(32, 8)),
            (20, fact(10, 9)),
            (21, fact(10, 10)),
        ] {
            current.processes.insert(pid, observed);
            assert!(baseline.reconcile(&current, &root, &payload).is_err());
            current.processes.remove(&pid);
        }
        current.processes.insert(10, fact(1, 9));
        assert!(baseline.reconcile(&current, &root, &payload).is_err());
        current.processes.insert(10, fact(1, 2));
        current.boot = ActorId::new("different-boot").unwrap();
        assert!(baseline.reconcile(&current, &root, &payload).is_err());
    }
}
