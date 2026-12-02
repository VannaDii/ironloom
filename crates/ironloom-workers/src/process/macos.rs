//! Exact original Mac process identities and exit observations, never scope-closure proof.
use crate::sandbox::SandboxError;
use ironloom_core::{ActorId, Counter};
use libproc::{
    bsd_info::BSDInfo,
    pid_rusage::{RUsageInfoV0, pidrusage},
    proc_pid::pidinfo,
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
use std::time::Duration;
use sysctl::Sysctl;

const BOOT_SESSION: &str = "kern.bootsessionuuid";
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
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
        assert_eq!(
            tokio::task::spawn_blocking(move || exit.wait_blocking(Some(TEST_DEADLINE)))
                .await
                .unwrap()
                .unwrap(),
            status.into_raw()
        );
    }
}
