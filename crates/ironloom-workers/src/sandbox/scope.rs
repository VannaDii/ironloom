//! Owned Linux cgroup-v2 command scope, created before any helper can be spawned.
use super::SandboxError;
use crate::{output, process};
use ironloom_core::{ActorId, CommandStopCause, Counter, LinuxCommandScope};
use nix::{
    fcntl::{OFlag, open, openat},
    sys::{
        stat::{Mode, fstat, mkdirat},
        statfs::{CGROUP2_SUPER_MAGIC, fstatfs},
    },
    unistd::{UnlinkatFlags, unlinkat},
};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    os::fd::AsFd,
    path::{Component, Path, PathBuf},
};

const CGROUP_MOUNT: &str = "/sys/fs/cgroup";
const SELF_CGROUP: &str = "/proc/self/cgroup";
const PROCS: &str = "cgroup.procs";
const EVENTS: &str = "cgroup.events";
const KILL: &str = "cgroup.kill";
const MAX_COMPONENT_BYTES: usize = 255;
const PREFIX: &str = "command-";
const HEX: &[u8; 16] = b"0123456789abcdef";

pub(crate) fn delegated_root(path: &Path) -> Result<PathBuf, SandboxError> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
    {
        return Err(SandboxError);
    }
    let canonical = path.canonicalize().map_err(|_| SandboxError)?;
    if canonical != path || canonical == Path::new(CGROUP_MOUNT) {
        return Err(SandboxError);
    }
    let own = unified_path(&std::fs::read_to_string(SELF_CGROUP).map_err(|_| SandboxError)?)?;
    let service = Path::new(CGROUP_MOUNT).join(own.strip_prefix("/").map_err(|_| SandboxError)?);
    if !canonical.starts_with(&service) {
        return Err(SandboxError);
    }
    let root = directory(&canonical)?;
    if fstatfs(&root).map_err(|_| SandboxError)?.filesystem_type() != CGROUP2_SUPER_MAGIC {
        return Err(SandboxError);
    }
    Ok(canonical)
}
fn unified_path(text: &str) -> Result<PathBuf, SandboxError> {
    let mut selected = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("0::") {
            let path = PathBuf::from(path);
            if selected.is_some()
                || !path.is_absolute()
                || path
                    .components()
                    .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
            {
                return Err(SandboxError);
            }
            selected = Some(path);
        }
    }
    selected.ok_or(SandboxError)
}
fn component(operation: &ActorId) -> Result<String, SandboxError> {
    let mut name = String::from(PREFIX);
    for byte in operation.as_str().bytes() {
        name.push(HEX[(byte >> 4) as usize] as char);
        name.push(HEX[(byte & 15) as usize] as char);
    }
    if name.len() > MAX_COMPONENT_BYTES {
        return Err(SandboxError);
    }
    Ok(name)
}
fn directory(path: &Path) -> Result<File, SandboxError> {
    open(
        path,
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|_| SandboxError)
}
fn control(dir: &File, name: &str, flags: OFlag) -> Result<File, SandboxError> {
    openat(
        dir,
        name,
        flags | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|_| SandboxError)
}
/// Original per-operation kernel scope. Its complete identity exists before helper creation.
/// Losing this owner never authorizes resource release; the original lifecycle must observe empty.
pub struct CommandScope {
    identity: LinuxCommandScope,
    parent: File,
    name: String,
    dir: File,
    procs: File,
    events: File,
    kill: File,
    enrollment_open: bool,
}
impl CommandScope {
    pub(crate) fn create(root: &Path, operation: &ActorId) -> Result<Self, SandboxError> {
        let boot = process::boot_identity()?;
        let parent = directory(root)?;
        if fstatfs(&parent)
            .map_err(|_| SandboxError)?
            .filesystem_type()
            != CGROUP2_SUPER_MAGIC
        {
            return Err(SandboxError);
        }
        let name = component(operation)?;
        mkdirat(&parent, name.as_str(), Mode::S_IRWXU).map_err(|_| SandboxError)?;
        // Nothing can enroll until the complete owned handle is returned. A setup
        // failure therefore removes only this newly created, still-empty directory.
        let opened = (|| {
            let dir = openat(
                &parent,
                name.as_str(),
                OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map(File::from)
            .map_err(|_| SandboxError)?;
            let id = fstat(&dir).map_err(|_| SandboxError)?.st_ino;
            let procs = control(&dir, PROCS, OFlag::O_RDWR)?;
            let events = control(&dir, EVENTS, OFlag::O_RDONLY)?;
            let kill = control(&dir, KILL, OFlag::O_WRONLY)?;
            if populated(&read(&events)?)? || !pids(&read(&procs)?)?.is_empty() || id == 0 {
                return Err(SandboxError);
            }
            Ok((dir, procs, events, kill, id))
        })();
        let (dir, procs, events, kill, id) = match opened {
            Ok(value) => value,
            Err(error) => {
                unlinkat(&parent, name.as_str(), UnlinkatFlags::RemoveDir)
                    .map_err(|_| SandboxError)?;
                return Err(error);
            }
        };
        Ok(Self {
            identity: LinuxCommandScope {
                boot,
                operation: operation.clone(),
                kernel_id: Counter::new(id),
            },
            parent,
            name,
            dir,
            procs,
            events,
            kill,
            enrollment_open: true,
        })
    }
    /// Returns the immutable original boot, operation and kernel object identity.
    pub fn identity(&self) -> &LinuxCommandScope {
        &self.identity
    }
    /// Retains and cleans the original scope after pre-helper failure; no namespace is invented.
    pub fn abort(self, cause: CommandStopCause) -> output::Execution {
        output::linux::abort_scope(self, cause)
    }
    pub(crate) fn enroll(&mut self, child: &tokio::process::Child) -> Result<(), SandboxError> {
        if fstat(&self.dir).map_err(|_| SandboxError)?.st_ino != self.identity.kernel_id.get() {
            return Err(SandboxError);
        }
        if !self.enrollment_open {
            return Err(SandboxError);
        }
        let pid = child.id().ok_or(SandboxError)?;
        // The original unreaped Child reserves this PID until enrollment finishes.
        write(&self.procs, format!("{pid}\n").as_bytes())
    }
    pub(crate) fn close_enrollment(&mut self) {
        self.enrollment_open = false;
    }
    pub(crate) fn force(&self) -> Result<(), SandboxError> {
        if self.enrollment_open {
            return Err(SandboxError);
        }
        write(&self.kill, b"1\n")
    }
    pub(crate) fn observation(&self) -> Result<EmptyObservation, SandboxError> {
        if self.enrollment_open {
            return Err(SandboxError);
        }
        Ok(EmptyObservation {
            events: self.events.try_clone().map_err(|_| SandboxError)?,
            wait: None,
        })
    }
    pub(crate) fn remove(&self) -> Result<(), SandboxError> {
        if self.enrollment_open || populated(&read(&self.events)?)? {
            return Err(SandboxError);
        }
        let current = openat(
            &self.parent,
            self.name.as_str(),
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| SandboxError)?;
        if fstat(current).map_err(|_| SandboxError)?.st_ino != self.identity.kernel_id.get() {
            return Err(SandboxError);
        }
        unlinkat(&self.parent, self.name.as_str(), UnlinkatFlags::RemoveDir)
            .map_err(|_| SandboxError)
    }
}
pub(crate) struct EmptyObservation {
    events: File,
    wait: Option<tokio::task::JoinHandle<Result<(), SandboxError>>>,
}
impl EmptyObservation {
    pub(crate) async fn wait_empty(&mut self) -> Result<(), SandboxError> {
        if self.wait.is_none() {
            let events = self.events.try_clone().map_err(|_| SandboxError)?;
            self.wait = Some(tokio::task::spawn_blocking(move || {
                use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
                loop {
                    if !populated(&read(&events)?)? {
                        return Ok(());
                    }
                    let mut descriptors = [PollFd::new(
                        events.as_fd(),
                        PollFlags::POLLPRI | PollFlags::POLLERR,
                    )];
                    match poll(&mut descriptors, PollTimeout::NONE) {
                        Ok(_) => {}
                        Err(nix::errno::Errno::EINTR) => continue,
                        Err(_) => return Err(SandboxError),
                    }
                }
            }));
        }
        let result = self.wait.as_mut().ok_or(SandboxError)?.await;
        self.wait.take();
        result.map_err(|_| SandboxError)?
    }
}
impl Drop for CommandScope {
    fn drop(&mut self) {
        // Last-resort containment on owner failure is not a cleanup receipt.
        // Normal retained owners await populated=0 and join the original helper.
        let _ = write(&self.kill, b"1\n");
    }
}

fn read(file: &File) -> Result<String, SandboxError> {
    let mut file = file;
    file.seek(SeekFrom::Start(0)).map_err(|_| SandboxError)?;
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|_| SandboxError)?;
    Ok(text)
}
fn write(file: &File, value: &[u8]) -> Result<(), SandboxError> {
    let mut file = file;
    file.seek(SeekFrom::Start(0)).map_err(|_| SandboxError)?;
    file.write_all(value).map_err(|_| SandboxError)
}
fn populated(text: &str) -> Result<bool, SandboxError> {
    let mut value = None;
    for line in text.lines() {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        if fields.len() != 2 {
            return Err(SandboxError);
        }
        if fields[0] == "populated" {
            if value.is_some() {
                return Err(SandboxError);
            }
            value = Some(match fields[1] {
                "0" => false,
                "1" => true,
                _ => return Err(SandboxError),
            });
        }
    }
    value.ok_or(SandboxError)
}
fn pids(text: &str) -> Result<Vec<u32>, SandboxError> {
    let mut pids = Vec::new();
    for line in text.lines() {
        let pid = line.parse::<u32>().map_err(|_| SandboxError)?;
        if pid == 0 || i32::try_from(pid).is_err() || pids.contains(&pid) {
            return Err(SandboxError);
        }
        pids.push(pid);
    }
    Ok(pids)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scope_identity_components_cannot_traverse_or_alias_operation_names() {
        let slash = component(&ActorId::new("a/b").unwrap()).unwrap();
        let literal = component(&ActorId::new("a%2fb").unwrap()).unwrap();
        assert_ne!(slash, literal);
        assert!(!slash.contains('/'));
        assert!(!slash.contains(".."));
    }
    #[test]
    fn kernel_events_require_an_exact_populated_observation() {
        assert!(!populated("populated 0\nfrozen 0\n").unwrap());
        assert!(populated("populated 1\nfrozen 0\n").unwrap());
        for bad in ["", "populated 2", "populated 0\npopulated 1", "frozen 0"] {
            assert!(populated(bad).is_err());
        }
    }
    #[test]
    fn process_membership_rejects_malformed_or_duplicate_ids() {
        assert_eq!(pids("2\n7\n").unwrap(), vec![2, 7]);
        for bad in ["0\n", "-1\n", "2\n2\n", "2147483648\n", "bad"] {
            assert!(pids(bad).is_err());
        }
    }
    #[test]
    fn unified_service_membership_rejects_ambiguity_and_traversal() {
        assert_eq!(
            unified_path("0::/user.slice/service\n").unwrap(),
            PathBuf::from("/user.slice/service")
        );
        for bad in ["", "0::relative", "0::/../other", "0::/one\n0::/two"] {
            assert!(unified_path(bad).is_err());
        }
    }
    #[test]
    fn ordinary_directories_cannot_impersonate_delegated_kernel_scopes() {
        let root = tempfile::tempdir().unwrap();
        assert!(delegated_root(root.path()).is_err());
    }
}
