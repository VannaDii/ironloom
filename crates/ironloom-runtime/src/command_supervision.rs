//! One-shot validation of the supported native systemd owner; never an execution supervisor.
use std::{
    collections::BTreeMap,
    path::{Component, Path},
};
#[cfg(target_os = "linux")]
use std::{path::PathBuf, process::Stdio, time::Duration};
#[cfg(target_os = "linux")]
use tokio::{io::AsyncReadExt, process::Command};

#[cfg(target_os = "linux")]
const SYSTEMCTL: &str = "/usr/bin/systemctl";
const CGROUP_MOUNT: &str = "/sys/fs/cgroup";
#[cfg(target_os = "linux")]
const OWN_CGROUP: &str = "/proc/self/cgroup";
#[cfg(target_os = "linux")]
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(target_os = "linux")]
const MAX_QUERY_BYTES: u64 = 16 * 1024;
#[cfg(target_os = "linux")]
const PROPERTIES: &str = "MainPID,ControlGroup,Delegate,KillMode,SendSIGKILL,FinalKillSignal,TimeoutStopUSec,ExitType,RemainAfterExit";
const TIME_UNITS: &[&str] = &["us", "ms", "s", "min", "h", "d", "w", "month", "y"];

/// Returns only a configured root whose actual current system unit enforces owner-death cleanup.
/// Query failure leaves command admission unavailable; it does not stop configuration/admin work.
/// A matching policy is a deployment prerequisite, not a substitute for physical qualification.
#[cfg(target_os = "linux")]
pub(crate) async fn delegated_root(values: &BTreeMap<String, String>) -> Option<PathBuf> {
    let root = ironloom_config::infrastructure::command_cgroup_root(values).ok()??;
    let unit = ironloom_config::infrastructure::command_systemd_unit(values).ok()??;
    let membership = tokio::fs::read_to_string(OWN_CGROUP).await.ok()?;
    let mut child = Command::new(SYSTEMCTL)
        .args([
            "--system",
            "show",
            "--no-pager",
            "--property",
            PROPERTIES,
            "--",
            &unit,
        ])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return None;
    };
    let mut output = Vec::new();
    let observed = tokio::time::timeout(QUERY_TIMEOUT, async {
        stdout
            .take(MAX_QUERY_BYTES)
            .read_to_end(&mut output)
            .await
            .ok()?;
        if output.len() as u64 == MAX_QUERY_BYTES {
            return None;
        }
        child.wait().await.ok().filter(|status| status.success())?;
        Some(())
    })
    .await;
    if !matches!(observed, Ok(Some(()))) {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return None;
    }
    let properties = std::str::from_utf8(&output).ok()?;
    policy_matches(properties, std::process::id(), &membership, &root).then_some(root)
}

fn normalized_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}
fn finite_timeout(value: &str) -> bool {
    !value.trim().is_empty()
        && value.split_whitespace().all(|part| {
            let end = part
                .find(|character: char| !character.is_ascii_digit() && character != '.')
                .unwrap_or(part.len());
            let (number, unit) = part.split_at(end);
            number
                .parse::<f64>()
                .is_ok_and(|number| number.is_finite() && number >= 0.0)
                && (TIME_UNITS.contains(&unit) || unit.is_empty() && number == "0")
        })
}
fn policy_matches(output: &str, pid: u32, membership: &str, root: &Path) -> bool {
    let mut properties = BTreeMap::new();
    for line in output.lines() {
        let Some((key, value)) = line.split_once('=') else {
            return false;
        };
        if properties.insert(key, value).is_some() {
            return false;
        }
    }
    if properties
        .get("MainPID")
        .and_then(|value| value.parse::<u32>().ok())
        != Some(pid)
        || properties.get("Delegate") != Some(&"yes")
        || properties.get("KillMode") != Some(&"control-group")
        || properties.get("SendSIGKILL") != Some(&"yes")
        || !matches!(properties.get("FinalKillSignal"), Some(&"9" | &"SIGKILL"))
        || properties.get("ExitType") != Some(&"main")
        || properties.get("RemainAfterExit") != Some(&"no")
        || !properties
            .get("TimeoutStopUSec")
            .is_some_and(|value| finite_timeout(value))
    {
        return false;
    }
    let Some(unit) = properties.get("ControlGroup").map(Path::new) else {
        return false;
    };
    let mut unified = membership
        .lines()
        .filter_map(|line| line.strip_prefix("0::"));
    let Some(current) = unified.next().map(Path::new) else {
        return false;
    };
    if unified.next().is_some()
        || !normalized_absolute(unit)
        || !normalized_absolute(current)
        || !normalized_absolute(root)
        || unit == Path::new("/")
        || !current.starts_with(unit)
    {
        return false;
    }
    let Ok(current_relative) = current.strip_prefix("/") else {
        return false;
    };
    let own_root = Path::new(CGROUP_MOUNT).join(current_relative);
    root.starts_with(&own_root) && root != Path::new(CGROUP_MOUNT)
}

#[cfg(test)]
mod tests {
    use super::*;
    const POLICY: &str = "MainPID=42\nControlGroup=/system.slice/ironloom.service\nDelegate=yes\nKillMode=control-group\nSendSIGKILL=yes\nFinalKillSignal=9\nTimeoutStopUSec=1min 30s\nExitType=main\nRemainAfterExit=no\n";
    const MEMBER: &str = "0::/system.slice/ironloom.service\n";
    const ROOT: &str = "/sys/fs/cgroup/system.slice/ironloom.service/commands";
    #[test]
    fn policy_requires_actual_service_death_cleanup_and_component_containment() {
        assert!(policy_matches(POLICY, 42, MEMBER, Path::new(ROOT)));
        for (before, after) in [
            ("MainPID=42", "MainPID=43"),
            ("Delegate=yes", "Delegate=no"),
            ("KillMode=control-group", "KillMode=process"),
            ("SendSIGKILL=yes", "SendSIGKILL=no"),
            ("FinalKillSignal=9", "FinalKillSignal=15"),
            ("TimeoutStopUSec=1min 30s", "TimeoutStopUSec=infinity"),
            ("ExitType=main", "ExitType=cgroup"),
            ("RemainAfterExit=no", "RemainAfterExit=yes"),
        ] {
            assert!(
                !policy_matches(&POLICY.replace(before, after), 42, MEMBER, Path::new(ROOT)),
                "{before}"
            );
        }
        for root in [
            "/sys/fs/cgroup",
            "/sys/fs/cgroup/system.slice/ironloom.service-other/commands",
            "/sys/fs/cgroup/system.slice/ironloom.service/../other",
        ] {
            assert!(!policy_matches(POLICY, 42, MEMBER, Path::new(root)));
        }
        assert!(!policy_matches(
            POLICY,
            42,
            "0::/other.service\n",
            Path::new(ROOT)
        ));
        assert!(!policy_matches(POLICY, 42, "0::/\n", Path::new(ROOT)));
        assert!(!policy_matches(
            &format!("{POLICY}MainPID=42\n"),
            42,
            MEMBER,
            Path::new(ROOT)
        ));
    }
    #[test]
    fn stop_deadline_must_be_a_finite_systemd_timespan() {
        for value in ["0", "5s", "1min 30s", "500ms"] {
            assert!(finite_timeout(value));
        }
        for value in ["", "infinity", "NaNs", "-1s", "5unknown"] {
            assert!(!finite_timeout(value));
        }
    }
}
