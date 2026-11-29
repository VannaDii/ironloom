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
const OBSERVATION_INTERVAL: Duration = Duration::from_millis(20);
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
fn start_ticks(stat: &str) -> Result<Counter, super::sandbox::SandboxError> {
    // comm may contain spaces and ')'; only the final closing delimiter precedes fixed fields.
    let fields = stat
        .rsplit_once(')')
        .ok_or(super::sandbox::SandboxError)?
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    let value = fields
        .get(19)
        .ok_or(super::sandbox::SandboxError)?
        .parse::<u64>()
        .map_err(|_| super::sandbox::SandboxError)?;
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
/// Waits for disappearance of one previously captured original kernel process.
/// A live, malformed, inaccessible or replaced PID remains uncertain; this never signals it.
pub async fn wait_gone(
    expected: &Identity,
    deadline: Duration,
) -> Result<(), super::sandbox::SandboxError> {
    if expected.pid == 0 || expected.pid > i32::MAX as u32 || expected.start.get() == 0 {
        return Err(super::sandbox::SandboxError);
    }
    tokio::time::timeout(deadline, async {
        loop {
            match std::fs::read_to_string(format!("/proc/{}/stat", expected.pid)) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Ok(stat) => {
                    if boot_identity()? != expected.boot || start_ticks(&stat)? != expected.start {
                        return Err(super::sandbox::SandboxError);
                    }
                }
                Err(_) => return Err(super::sandbox::SandboxError),
            }
            tokio::time::sleep(OBSERVATION_INTERVAL).await;
        }
    })
    .await
    .map_err(|_| super::sandbox::SandboxError)?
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
