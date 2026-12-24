//! Linux kernel process identity and exact owned-child termination, without PID-only signalling.
mod connection;
/// Consistent original Linux process observation domain, without absence or authority decisions.
pub mod domain;
pub use connection::verify_connection;
use ironloom_core::{ActorId, Counter};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::{Pid, getpgid},
};
use std::time::Duration;

const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Kernel identity captured from an original newly spawned child before releasing its command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Identity {
    /// Actual PID of the contained process leader.
    pub pid: u32,
    /// Current kernel boot identity.
    pub boot: ActorId,
    /// Process start ticks from the kernel, preventing PID reuse within one boot.
    pub start: Counter,
}
/// Reads only the current boot identity. This performs no device discovery or capability probe.
pub fn boot_identity() -> Result<ActorId, super::sandbox::SandboxError> {
    ActorId::new(
        std::fs::read_to_string(BOOT_ID)
            .map_err(|_| super::sandbox::SandboxError)?
            .trim(),
    )
    .map_err(|_| super::sandbox::SandboxError)
}
fn raw_start_ticks(stat: &str) -> Result<u64, super::sandbox::SandboxError> {
    // comm may contain spaces and ')'; only the final closing delimiter precedes fixed fields.
    let fields = stat
        .rsplit_once(')')
        .ok_or(super::sandbox::SandboxError)?
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    fields
        .get(19)
        .ok_or(super::sandbox::SandboxError)?
        .parse::<u64>()
        .map_err(|_| super::sandbox::SandboxError)
}
fn start_ticks(stat: &str) -> Result<Counter, super::sandbox::SandboxError> {
    let value = raw_start_ticks(stat)?;
    if value == 0 {
        return Err(super::sandbox::SandboxError);
    }
    Ok(Counter::new(value))
}
/// Captures boot/start identity for an original child. Missing or malformed facts fail closed.
pub fn identity(pid: u32) -> Result<Identity, super::sandbox::SandboxError> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(super::sandbox::SandboxError);
    }
    let boot = boot_identity()?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map_err(|_| super::sandbox::SandboxError)?;
    Ok(Identity {
        pid,
        boot,
        start: start_ticks(&stat)?,
    })
}
/// Captures a reported namespace-init identity only while it is an actual child of the owned helper.
/// The blocked payload cannot supply this metadata or replace the original kernel observation.
pub fn child_identity(
    pid: u32,
    parent: &Identity,
) -> Result<Identity, super::sandbox::SandboxError> {
    if pid == parent.pid || identity(parent.pid)? != *parent {
        return Err(super::sandbox::SandboxError);
    }
    let observed = identity(pid)?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map_err(|_| super::sandbox::SandboxError)?;
    let fields = stat
        .rsplit_once(')')
        .ok_or(super::sandbox::SandboxError)?
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    let actual_parent = fields
        .get(1)
        .ok_or(super::sandbox::SandboxError)?
        .parse::<u32>()
        .map_err(|_| super::sandbox::SandboxError)?;
    if actual_parent != parent.pid
        || start_ticks(&stat)? != observed.start
        || observed.boot != parent.boot
    {
        return Err(super::sandbox::SandboxError);
    }
    Ok(observed)
}
/// Retained original process handle, captured before releasing a blocked payload.
/// Its exit event is independent of owned reaping and never proves execution-scope closure.
pub struct ExitObservation {
    identity: Identity,
    fd: std::os::fd::OwnedFd,
}

/// Captures one original process handle between matching boot/start observations.
/// Missing, replaced or inaccessible identity fails closed; this never adopts a vanished process.
pub fn observe_exit(expected: &Identity) -> Result<ExitObservation, super::sandbox::SandboxError> {
    Ok(ExitObservation {
        identity: expected.clone(),
        fd: notification_handle(expected)?,
    })
}

impl ExitObservation {
    /// Original identity associated with this retained kernel handle.
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// Requests forced termination through the retained original process handle.
    /// Sending a signal is never itself a closure observation.
    pub fn force(&self) -> Result<(), super::sandbox::SandboxError> {
        match rustix::process::pidfd_send_signal(&self.fd, rustix::process::Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(_) => Err(super::sandbox::SandboxError),
        }
    }

    /// Awaits the original process exit event without a PID-name lookup.
    /// This neither reaps a child nor proves that descendants or an execution scope closed.
    pub async fn wait_exited(&self) -> Result<(), super::sandbox::SandboxError> {
        let fd = self
            .fd
            .try_clone()
            .map_err(|_| super::sandbox::SandboxError)?;
        tokio::task::spawn_blocking(move || {
            let mut descriptors = [rustix::event::PollFd::new(
                &fd,
                rustix::event::PollFlags::IN,
            )];
            loop {
                match rustix::event::poll(&mut descriptors, None) {
                    Err(rustix::io::Errno::INTR) => continue,
                    Ok(1)
                        if descriptors[0]
                            .revents()
                            .contains(rustix::event::PollFlags::IN)
                            && !descriptors[0].revents().intersects(
                                rustix::event::PollFlags::ERR | rustix::event::PollFlags::NVAL,
                            ) =>
                    {
                        return Ok(());
                    }
                    _ => return Err(super::sandbox::SandboxError),
                }
            }
        })
        .await
        .map_err(|_| super::sandbox::SandboxError)?
    }
}

/// Performs one fail-closed absence observation in the original boot; this never waits or signals.
/// Reconciliation callers must additionally retain their original process-view and ownership checks.
pub fn verify_gone(expected: &Identity) -> Result<(), super::sandbox::SandboxError> {
    if expected.pid == 0
        || expected.pid > i32::MAX as u32
        || expected.start.get() == 0
        || boot_identity()? != expected.boot
    {
        return Err(super::sandbox::SandboxError);
    }
    match std::fs::read_to_string(format!("/proc/{}/stat", expected.pid)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(super::sandbox::SandboxError),
    }
}

fn notification_handle(
    expected: &Identity,
) -> Result<std::os::fd::OwnedFd, super::sandbox::SandboxError> {
    if identity(expected.pid)? != *expected {
        return Err(super::sandbox::SandboxError);
    }
    let pid =
        rustix::process::Pid::from_raw(expected.pid as i32).ok_or(super::sandbox::SandboxError)?;
    let fd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::NONBLOCK)
        .map_err(|_| super::sandbox::SandboxError)?;
    if identity(expected.pid)? != *expected {
        return Err(super::sandbox::SandboxError);
    }
    Ok(fd)
}

#[cfg(test)]
fn kernel_notification(
    fd: std::os::fd::OwnedFd,
    flags: rustix::event::PollFlags,
    deadline: Duration,
) -> Result<rustix::event::PollFlags, super::sandbox::SandboxError> {
    let timeout =
        rustix::event::Timespec::try_from(deadline).map_err(|_| super::sandbox::SandboxError)?;
    let mut fds = [rustix::event::PollFd::new(&fd, flags)];
    let count =
        rustix::event::poll(&mut fds, Some(&timeout)).map_err(|_| super::sandbox::SandboxError)?;
    let events = fds[0].revents();
    if count != 1
        || events.intersects(rustix::event::PollFlags::ERR | rustix::event::PollFlags::NVAL)
    {
        return Err(super::sandbox::SandboxError);
    }
    Ok(events)
}

/// Stops only the original child process group after matching boot, start and group identity.
/// A matching process exit is reaped; uncertainty is returned without signalling another PID.
pub async fn stop(
    child: &mut tokio::process::Child,
    expected: &Identity,
) -> Result<std::process::ExitStatus, super::sandbox::SandboxError> {
    if child.id() != Some(expected.pid) {
        return Err(super::sandbox::SandboxError);
    }
    if let Some(status) = child.try_wait().map_err(|_| super::sandbox::SandboxError)? {
        return Ok(status);
    }
    if identity(expected.pid)? != *expected
        || getpgid(Some(Pid::from_raw(expected.pid as i32)))
            .map_err(|_| super::sandbox::SandboxError)?
            .as_raw()
            != expected.pid as i32
    {
        return Err(super::sandbox::SandboxError);
    }
    killpg(Pid::from_raw(expected.pid as i32), Signal::SIGKILL)
        .map_err(|_| super::sandbox::SandboxError)?;
    tokio::time::timeout(STOP_TIMEOUT, child.wait())
        .await
        .map_err(|_| super::sandbox::SandboxError)?
        .map_err(|_| super::sandbox::SandboxError)
}
#[cfg(test)]
mod tests {
    use super::*;
    const EXIT_TEST_DEADLINE: Duration = Duration::from_secs(5);
    const UNREAPED_TEST_WINDOW: Duration = Duration::from_millis(30);

    struct OwnedTestChild(std::process::Child);

    impl Drop for OwnedTestChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn blocked_child() -> OwnedTestChild {
        use std::process::{Command, Stdio};
        OwnedTestChild(
            Command::new("/bin/sh")
                .args(["-c", "read release; exit 7"])
                .env_clear()
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    async fn qualify_exit_notification(reap_before_wait: bool) {
        use rustix::event::PollFlags;
        let mut child = blocked_child();
        let original = identity(child.0.id()).unwrap();
        let observation = observe_exit(&original).unwrap();
        let exit_fd = observation.fd.try_clone().unwrap();
        drop(child.0.stdin.take());
        let exit = tokio::task::spawn_blocking(move || {
            kernel_notification(exit_fd, PollFlags::IN, EXIT_TEST_DEADLINE)
        })
        .await
        .unwrap()
        .unwrap();
        assert!(exit.contains(PollFlags::IN));
        if reap_before_wait {
            assert_eq!(child.0.wait().unwrap().code(), Some(7));
        }
        tokio::time::timeout(EXIT_TEST_DEADLINE, observation.wait_exited())
            .await
            .unwrap()
            .unwrap();
        if !reap_before_wait {
            // An exit notification never consumes the original Child's actual wait status.
            assert_eq!(child.0.wait().unwrap().code(), Some(7));
        }
    }

    #[tokio::test]
    async fn pidfd_exit_notification_preserves_the_original_owned_reap() {
        qualify_exit_notification(false).await;
    }

    #[tokio::test]
    async fn pidfd_exit_notification_retains_identity_after_owned_reap() {
        qualify_exit_notification(true).await;
    }

    #[tokio::test]
    async fn pidfd_exit_notification_rejects_wrong_identity_and_remains_pending_while_alive() {
        let mut child = blocked_child();
        let original = identity(child.0.id()).unwrap();
        let mut wrong = original.clone();
        wrong.start = Counter::new(original.start.get() + 1);
        assert!(observe_exit(&wrong).is_err());
        let observation = observe_exit(&original).unwrap();
        let live = observation.fd.try_clone().unwrap();
        assert!(
            tokio::task::spawn_blocking(move || {
                kernel_notification(live, rustix::event::PollFlags::IN, UNREAPED_TEST_WINDOW)
            })
            .await
            .unwrap()
            .is_err()
        );
        assert_eq!(identity(original.pid).unwrap(), original);
        assert!(child.0.try_wait().unwrap().is_none());
        drop(child.0.stdin.take());
        tokio::time::timeout(EXIT_TEST_DEADLINE, observation.wait_exited())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(child.0.wait().unwrap().code(), Some(7));
    }

    #[test]
    fn kernel_start_field_preserves_spaces_and_parentheses_in_command_names() {
        let tail = (3..=22)
            .map(|field| {
                if field == 22 {
                    "9876".into()
                } else {
                    field.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            start_ticks(&format!("123 (name with ) delimiters) {tail}"))
                .unwrap()
                .get(),
            9876
        );
        for invalid in ["", "123 (unterminated", "123 (name) S 1", "123 (name) "] {
            assert!(start_ticks(invalid).is_err());
        }
        assert!(start_ticks(&format!("123 (name) {}", tail.replace("9876", "0"))).is_err());
        assert!(start_ticks(&format!("123 (name) {}", tail.replace("9876", "overflow"))).is_err());
    }
    #[tokio::test]
    async fn changed_start_identity_cannot_signal_original_or_unrelated_process() {
        let mut command = tokio::process::Command::new("/bin/sleep");
        command.arg("30").process_group(0).kill_on_drop(true);
        let mut child = command.spawn().unwrap();
        let original = identity(child.id().unwrap()).unwrap();
        let mut wrong = original.clone();
        wrong.start = Counter::new(original.start.get() + 1);
        assert!(stop(&mut child, &wrong).await.is_err());
        assert!(child.try_wait().unwrap().is_none());
        let status = stop(&mut child, &original).await.unwrap();
        assert!(!status.success());
    }
}
