//! One-shot validation of the supported private-container owner, never a process manager.
use ironloom_core::{ActorId, Counter};
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::{collections::BTreeMap, path::PathBuf};
#[cfg(target_os = "linux")]
use {
    nix::{
        fcntl::{OFlag, open, openat},
        sys::{
            stat::{Mode, fstat, mkdirat},
            statfs::{CGROUP2_SUPER_MAGIC, fstatfs},
        },
        unistd::{getppid, getuid},
    },
    std::{fs::File, os::unix::fs::MetadataExt, path::Path},
};

#[cfg(target_os = "linux")]
const TINI: &str = "/sbin/tini";
#[cfg(target_os = "linux")]
const INIT_EXECUTABLE: &str = "/proc/1/exe";
#[cfg(target_os = "linux")]
const CGROUP_MOUNT: &str = "/sys/fs/cgroup";
#[cfg(target_os = "linux")]
const COMMANDS: &str = "commands";
#[cfg(target_os = "linux")]
const COMMAND_ROOT: &str = "/sys/fs/cgroup/commands";
#[cfg(target_os = "linux")]
const SELF_CGROUP: &str = "/proc/self/cgroup";
#[cfg(target_os = "linux")]
const INIT_CGROUP: &str = "/proc/1/cgroup";
#[cfg(any(target_os = "linux", test))]
const PRIVATE_CGROUP: &str = "0::/";
#[cfg(any(target_os = "linux", test))]
const INIT_PID: u32 = 1;
#[cfg(any(target_os = "linux", test))]
const WRITABLE_BY_OTHERS: u32 = 0o022;

/// Original local container view retained in the existing immutable launch intent.
/// This identifies a view, not historical runtime termination or replacement authority.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContainerOwner {
    boot: ActorId,
    pid_namespace_device: u64,
    pid_namespace_inode: u64,
    init_start: Counter,
}

/// Captures the existing workers observer's consistent local PID namespace and init identity.
/// A replacement namespace cannot use these facts to infer that its predecessor has stopped.
#[cfg(target_os = "linux")]
pub(crate) fn original_owner() -> Option<ContainerOwner> {
    match ironloom_workers::process::domain::observe() {
        ironloom_workers::process::domain::Observation::Known(domain) => Some(ContainerOwner {
            boot: domain.boot,
            pid_namespace_device: domain.pid_namespace_device,
            pid_namespace_inode: domain.pid_namespace_inode,
            init_start: domain.init_start,
        }),
        ironloom_workers::process::domain::Observation::Unknown => None,
    }
}

/// Checks the locally observable part of the qualified private-container deployment contract.
/// The deployment must supply a private PID/cgroup view and stock runtime cleanup; this check
/// does not establish a host's namespace topology or turn a writable path into qualification.
#[cfg(target_os = "linux")]
pub(crate) async fn delegated_root(values: &BTreeMap<String, String>) -> Option<PathBuf> {
    let root = ironloom_config::infrastructure::command_cgroup_root(values).ok()??;
    if root != Path::new(COMMAND_ROOT) {
        return None;
    }
    let owner = original_owner()?;
    let installed = std::fs::metadata(TINI).ok()?;
    let running = std::fs::metadata(INIT_EXECUTABLE).ok()?;
    let current = std::fs::read_to_string(SELF_CGROUP).ok()?;
    let init = std::fs::read_to_string(INIT_CGROUP).ok()?;
    if !owner_matches(OwnerFacts {
        parent: getppid().as_raw() as u32,
        current: &current,
        init: &init,
        installed: [installed.dev(), installed.ino()],
        running: [running.dev(), running.ino()],
        uid: installed.uid(),
        mode: installed.mode(),
        regular: installed.is_file(),
    }) || original_owner()? != owner
    {
        return None;
    }
    create_base(getuid().as_raw())?;
    Some(root)
}

#[cfg(any(target_os = "linux", test))]
struct OwnerFacts<'a> {
    parent: u32,
    current: &'a str,
    init: &'a str,
    installed: [u64; 2],
    running: [u64; 2],
    uid: u32,
    mode: u32,
    regular: bool,
}
#[cfg(any(target_os = "linux", test))]
fn owner_matches(facts: OwnerFacts<'_>) -> bool {
    facts.parent == INIT_PID
        && facts.current.trim() == PRIVATE_CGROUP
        && facts.init.trim() == PRIVATE_CGROUP
        && facts.installed == facts.running
        && facts.installed[1] != 0
        && facts.uid == 0
        && facts.mode & WRITABLE_BY_OTHERS == 0
        && facts.regular
}

#[cfg(target_os = "linux")]
fn create_base(uid: u32) -> Option<()> {
    if uid == 0 {
        return None;
    }
    let parent = open(
        CGROUP_MOUNT,
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    if fstatfs(&parent).ok()?.filesystem_type() != CGROUP2_SUPER_MAGIC
        || fstat(&parent).ok()?.st_uid != uid
    {
        return None;
    }
    match mkdirat(&parent, COMMANDS, Mode::from_bits_truncate(0o755)) {
        Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
        Err(_) => return None,
    }
    let child = File::from(
        openat(
            &parent,
            COMMANDS,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .ok()?,
    );
    let metadata = fstat(&child).ok()?;
    (metadata.st_uid == uid && fstatfs(&child).ok()?.filesystem_type() == CGROUP2_SUPER_MAGIC)
        .then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn owner_requires_direct_stock_init_and_private_cgroup_view() {
        let valid = |parent, current, init, installed, running, uid, mode, regular| {
            owner_matches(OwnerFacts {
                parent,
                current,
                init,
                installed,
                running,
                uid,
                mode,
                regular,
            })
        };
        assert!(valid(1, "0::/\n", "0::/\n", [7, 8], [7, 8], 0, 0o755, true));
        assert!(!valid(
            2,
            PRIVATE_CGROUP,
            PRIVATE_CGROUP,
            [7, 8],
            [7, 8],
            0,
            0o755,
            true
        ));
        assert!(!valid(
            1,
            "0::/other",
            PRIVATE_CGROUP,
            [7, 8],
            [7, 8],
            0,
            0o755,
            true
        ));
        assert!(!valid(
            1,
            PRIVATE_CGROUP,
            "0::/other",
            [7, 8],
            [7, 8],
            0,
            0o755,
            true
        ));
        assert!(!valid(
            1,
            PRIVATE_CGROUP,
            PRIVATE_CGROUP,
            [7, 8],
            [7, 9],
            0,
            0o755,
            true
        ));
        assert!(!valid(
            1,
            PRIVATE_CGROUP,
            PRIVATE_CGROUP,
            [7, 8],
            [7, 8],
            1000,
            0o755,
            true
        ));
        assert!(!valid(
            1,
            PRIVATE_CGROUP,
            PRIVATE_CGROUP,
            [7, 8],
            [7, 8],
            0,
            0o775,
            true
        ));
        assert!(!valid(
            1,
            PRIVATE_CGROUP,
            PRIVATE_CGROUP,
            [7, 8],
            [7, 8],
            0,
            0o755,
            false
        ));
    }
}
