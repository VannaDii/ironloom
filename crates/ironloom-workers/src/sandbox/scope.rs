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
/// Scope allocation failed before any helper or enrollment could exist.
/// A retained allocation must remain owned until its exact empty object is removed.
pub enum ScopeCreateFailure {
    /// This call created no cgroup; it does not authorize adoption of an existing name.
    NoAllocation,
    /// The newly-created empty object was synchronously and exactly removed.
    Removed,
    /// Removal failed; the original allocation and available handles remain owned.
    Retained(PartialAllocation),
}
impl ScopeCreateFailure {
    fn after_creation_failure(mut allocation: PartialAllocation) -> Self {
        if allocation.remove_initial().is_ok() {
            Self::Removed
        } else {
            Self::Retained(allocation)
        }
    }
    /// Transfers this call's surviving allocation. None means this call owns no surviving
    /// newly allocated object; it does not establish absence of a pre-existing name.
    pub fn into_allocation(self) -> Option<PartialAllocation> {
        match self {
            Self::Retained(owner) => Some(owner),
            Self::NoAllocation | Self::Removed => None,
        }
    }
}
impl std::fmt::Debug for ScopeCreateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoAllocation => "command scope was not allocated",
            Self::Removed => "failed command scope allocation was removed",
            Self::Retained(_) => "command scope allocation failed; original cleanup owner retained",
        })
    }
}
impl std::fmt::Display for ScopeCreateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}
impl std::error::Error for ScopeCreateFailure {}

/// Original pre-helper allocation retained after setup and removal failed.
/// This is not a complete scope identity or a cleanup receipt. No process was created.
pub struct PartialAllocation {
    parent: File,
    name: String,
    dir: Option<File>,
    kernel_id: Option<u64>,
    procs: Option<File>,
    events: Option<File>,
    kill: Option<File>,
    removed: bool,
}
impl PartialAllocation {
    fn new(parent: File, name: String) -> Self {
        Self {
            parent,
            name,
            dir: None,
            kernel_id: None,
            procs: None,
            events: None,
            kill: None,
            removed: false,
        }
    }
    /// Removes only the original empty allocation, preserving ownership on failure.
    /// A missing original directory handle cannot authorize adoption of a later name lookup.
    pub fn try_remove(&mut self) -> Result<(), SandboxError> {
        if self.removed {
            return Ok(());
        }
        let original = self.dir.as_ref().ok_or(SandboxError)?;
        let inode = fstat(original).map_err(|_| SandboxError)?.st_ino;
        if inode == 0 || self.kernel_id.is_some_and(|saved| saved != inode) {
            return Err(SandboxError);
        }
        self.kernel_id = Some(inode);
        let current = openat(
            &self.parent,
            self.name.as_str(),
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| SandboxError)?;
        if fstat(current).map_err(|_| SandboxError)?.st_ino != inode {
            return Err(SandboxError);
        }
        unlinkat(&self.parent, self.name.as_str(), UnlinkatFlags::RemoveDir)
            .map_err(|_| SandboxError)?;
        self.removed = true;
        Ok(())
    }
    fn remove_initial(&mut self) -> Result<(), SandboxError> {
        // This immediate cleanup runs synchronously in the same original mkdir call,
        // before the allocation can be returned, used, or enrolled. rmdir itself
        // rejects a populated cgroup. Later retries require the pinned original dir.
        if self.dir.is_some() {
            return self.try_remove();
        }
        unlinkat(&self.parent, self.name.as_str(), UnlinkatFlags::RemoveDir)
            .map_err(|_| SandboxError)?;
        self.removed = true;
        Ok(())
    }
}
impl std::fmt::Debug for PartialAllocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("original pre-helper scope allocation")
    }
}

impl CommandScope {
    pub(crate) fn create(root: &Path, operation: &ActorId) -> Result<Self, ScopeCreateFailure> {
        let (boot, parent, name) = (|| {
            let boot = process::boot_identity()?;
            let parent = directory(root)?;
            if fstatfs(&parent)
                .map_err(|_| SandboxError)?
                .filesystem_type()
                != CGROUP2_SUPER_MAGIC
            {
                return Err(SandboxError);
            }
            Ok((boot, parent, component(operation)?))
        })()
        .map_err(|_| ScopeCreateFailure::NoAllocation)?;
        mkdirat(&parent, name.as_str(), Mode::S_IRWXU)
            .map_err(|_| ScopeCreateFailure::NoAllocation)?;
        let mut allocation = PartialAllocation::new(parent, name);
        // Preserve every successfully acquired handle if a later setup step fails.
        let opened = (|| {
            allocation.dir = Some(
                openat(
                    &allocation.parent,
                    allocation.name.as_str(),
                    OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )
                .map(File::from)
                .map_err(|_| SandboxError)?,
            );
            let dir = allocation.dir.as_ref().ok_or(SandboxError)?;
            let inode = fstat(dir).map_err(|_| SandboxError)?.st_ino;
            if inode == 0 {
                return Err(SandboxError);
            }
            allocation.kernel_id = Some(inode);
            allocation.procs = Some(control(dir, PROCS, OFlag::O_RDWR)?);
            allocation.events = Some(control(dir, EVENTS, OFlag::O_RDONLY)?);
            allocation.kill = Some(control(dir, KILL, OFlag::O_WRONLY)?);
            if populated(&read(allocation.events.as_ref().ok_or(SandboxError)?)?)?
                || !pids(&read(allocation.procs.as_ref().ok_or(SandboxError)?)?)?.is_empty()
            {
                return Err(SandboxError);
            }
            Ok(())
        })();
        if opened.is_err() {
            return Err(ScopeCreateFailure::after_creation_failure(allocation));
        }
        // All fields are acquired above without an await or intervening owner transfer.
        let PartialAllocation {
            parent,
            name,
            dir: Some(dir),
            kernel_id: Some(id),
            procs: Some(procs),
            events: Some(events),
            kill: Some(kill),
            ..
        } = allocation
        else {
            unreachable!("successful scope setup retains every original handle")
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
    fn allocation(root: &Path) -> PartialAllocation {
        let parent = directory(root).unwrap();
        let name = "original".to_string();
        std::fs::create_dir(root.join(&name)).unwrap();
        let mut allocation = PartialAllocation::new(parent, name);
        allocation.dir = Some(directory(&root.join("original")).unwrap());
        allocation.kernel_id = Some(fstat(allocation.dir.as_ref().unwrap()).unwrap().st_ino);
        allocation
    }
    #[test]
    fn failed_empty_removal_retains_original_handle_until_exact_removal() {
        // Ordinary filesystem handles qualify ownership/error routing, not cgroup closure.
        let root = tempfile::tempdir().unwrap();
        let original = allocation(root.path());
        let blocker = root.path().join("original/blocker");
        std::fs::write(&blocker, b"retained").unwrap();
        let failure = ScopeCreateFailure::after_creation_failure(original);
        let mut original = failure.into_allocation().unwrap();
        assert_eq!(std::fs::read(&blocker).unwrap(), b"retained");
        std::fs::remove_file(blocker).unwrap();
        original.try_remove().unwrap();
        assert!(!root.path().join("original").exists());
        original.try_remove().unwrap();
    }
    #[test]
    fn immediate_empty_removal_leaves_no_retained_allocation() {
        let root = tempfile::tempdir().unwrap();
        let original = allocation(root.path());
        let failure = ScopeCreateFailure::after_creation_failure(original);
        assert!(matches!(failure, ScopeCreateFailure::Removed));
        assert!(failure.into_allocation().is_none());
        assert!(!root.path().join("original").exists());
    }
    #[test]
    fn later_cleanup_never_adopts_a_replacement_directory() {
        let root = tempfile::tempdir().unwrap();
        let mut original = allocation(root.path());
        std::fs::rename(
            root.path().join("original"),
            root.path().join("held-original"),
        )
        .unwrap();
        std::fs::create_dir(root.path().join("original")).unwrap();
        assert!(original.try_remove().is_err());
        assert!(root.path().join("held-original").is_dir());
        assert!(root.path().join("original").is_dir());
    }
    #[test]
    fn failed_initial_open_cannot_adopt_a_later_name_for_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let mut original = allocation(root.path());
        original.dir = None;
        original.kernel_id = None;
        std::fs::write(root.path().join("original/blocker"), b"retained").unwrap();
        assert!(original.remove_initial().is_err());
        std::fs::remove_file(root.path().join("original/blocker")).unwrap();
        assert!(original.try_remove().is_err());
        assert!(root.path().join("original").exists());
    }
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
