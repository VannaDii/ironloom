//! OS process observations and graceful shutdown for an exact owned, unreaped child.
use super::{DependencyError, START_TIMEOUT};
use tokio::process::Child;
/// Boot/start identity prevents PID reuse from becoming ownership proof.
pub(super) async fn identity(pid: u32) -> Result<Option<String>, DependencyError> {
    #[cfg(target_os = "linux")]
    {
        let stat = match tokio::fs::read_to_string(format!("/proc/{pid}/stat")).await {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(DependencyError),
        };
        if stat
            .rsplit_once(')')
            .and_then(|(_, fields)| fields.split_whitespace().next())
            == Some("Z")
        {
            return Ok(None);
        }
        let start = stat
            .rsplit_once(')')
            .and_then(|(_, fields)| fields.split_whitespace().nth(19))
            .ok_or(DependencyError)?;
        let boot = tokio::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .await
            .map_err(|_| DependencyError)?;
        Ok(Some(format!("{}:{}", boot.trim(), start)))
    }
    #[cfg(target_os = "macos")]
    {
        let output = tokio::process::Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "lstart="])
            .output()
            .await
            .map_err(|_| DependencyError)?;
        if !output.status.success() {
            return Ok(None);
        }
        let start = String::from_utf8(output.stdout).map_err(|_| DependencyError)?;
        if start.trim().is_empty() {
            return Err(DependencyError);
        }
        Ok(Some(start.trim().to_owned()))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        Err(DependencyError)
    }
}
/// Gracefully stops only this exact, unreaped child; never signals a persisted PID.
pub(super) async fn terminate(child: &mut Child) -> Result<(), DependencyError> {
    if child.try_wait().map_err(|_| DependencyError)?.is_some() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        let pid = nix::unistd::Pid::from_raw(
            i32::try_from(child.id().ok_or(DependencyError)?).map_err(|_| DependencyError)?,
        );
        // The child is still owned and unreaped, so its PID cannot have been reused.
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM)
            .map_err(|_| DependencyError)?;
        match tokio::time::timeout(START_TIMEOUT, child.wait()).await {
            Ok(result) => {
                result.map_err(|_| DependencyError)?;
            }
            Err(_) => {
                child.start_kill().map_err(|_| DependencyError)?;
                child.wait().await.map_err(|_| DependencyError)?;
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        Err(DependencyError)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn exact_owned_child_identity_and_graceful_exit_are_observed() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        assert!(identity(pid).await.unwrap().is_some());
        terminate(&mut child).await.unwrap();
        assert!(identity(pid).await.unwrap().is_none());
    }
}
