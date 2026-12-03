//! Linux bubblewrap/seccomp execution adapter. Trusted runtime resolves authority before launch.
//! A single-threaded helper opens mount descriptors; unrelated concurrent workers never inherit
//! temporarily exposed host descriptors from the multithreaded service.
use nix::{
    fcntl::{FcntlArg, FdFlag, OFlag, fcntl, open, openat},
    sys::stat::{Mode, SFlag, fstat},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{BufRead, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) mod command;
mod scope;
pub use scope::{CommandScope, PartialAllocation, ScopeCreateFailure};

use crate::launch::MAX_REQUEST_BYTES;
use std::time::Duration;
const MAX_STATUS_BYTES: usize = 4096;
const WORKSPACE: &str = "/workspace";
const ARTIFACTS: &str = "/artifacts";
const TRUSTED_HELPER: &str = "/ironloom-release-helper";
const RELEASE_BYTE: u8 = b'r';
const NAMESPACE_INIT_PID: &str = "1";
const SYSTEM_ROOTS: [&str; 4] = ["/usr", "/bin", "/lib", "/lib64"];
pub use crate::launch::{Launch, SandboxError};
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    parent_pid: u32,
    bwrap: PathBuf,
    launch: Launch,
    stop_grace: Duration,
}
/// Infrastructure-selected helper and bubblewrap binaries; construction executes nothing.
pub struct Runner {
    helper: PathBuf,
    bwrap: PathBuf,
    delegated_root: PathBuf,
}
impl Runner {
    /// Uses only absolute trusted executable paths; no PATH search or unsandboxed fallback exists.
    pub fn new(
        helper: PathBuf,
        bwrap: PathBuf,
        delegated_root: PathBuf,
    ) -> Result<Self, SandboxError> {
        if !helper.is_absolute() || !bwrap.is_absolute() {
            return Err(SandboxError);
        }
        let delegated_root = scope::delegated_root(&delegated_root)?;
        Ok(Self {
            helper,
            bwrap,
            delegated_root,
        })
    }
    /// Returns the validated infrastructure root saved with the original launch intent.
    pub fn delegated_root(&self) -> &Path {
        &self.delegated_root
    }
    /// Allocates the original empty kernel scope before helper creation. Its full
    /// immutable identity must be committed before passing it back to prepare.
    pub fn create_scope(
        &self,
        operation: &ironloom_core::ActorId,
    ) -> Result<CommandScope, ScopeCreateFailure> {
        CommandScope::create(&self.delegated_root, operation)
    }
    /// Starts only a blocked containment helper. The owning runtime must persist its kernel
    /// identity and recheck its live dispatch fence before releasing the launch request.
    pub async fn prepare(
        &self,
        launch: Launch,
        stop_grace: Duration,
        scope: CommandScope,
    ) -> Result<PendingLaunch, PrepareFailure> {
        let inputs = (|| -> Result<_, SandboxError> {
            launch.validate()?;
            let mut bytes = serde_json::to_vec(&Request {
                parent_pid: std::process::id(),
                bwrap: self.bwrap.clone(),
                launch,
                stop_grace,
            })
            .map_err(|_| SandboxError)?;
            if bytes.len() > MAX_REQUEST_BYTES {
                return Err(SandboxError);
            }
            bytes.push(b'\n');
            u64::try_from(stop_grace.as_nanos()).map_err(|_| SandboxError)?;
            let (control, child_control) =
                std::os::unix::net::UnixStream::pair().map_err(|_| SandboxError)?;
            control.set_nonblocking(true).map_err(|_| SandboxError)?;
            let control = tokio::net::UnixStream::from_std(control).map_err(|_| SandboxError)?;
            let mut command = tokio::process::Command::new(&self.helper);
            command
                .arg("sandbox-child")
                .env_clear()
                .stdin(Stdio::from(OwnedFd::from(child_control)))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            command.process_group(0);
            Ok((command, bytes, control))
        })();
        let (mut command, bytes, control) = match inputs {
            Ok(value) => value,
            Err(_) => {
                return Err(PrepareFailure {
                    owner: FailedLaunch::Scope(scope),
                });
            }
        };
        let child = match command.spawn() {
            Ok(child) => child,
            Err(_) => {
                return Err(PrepareFailure {
                    owner: FailedLaunch::Scope(scope),
                });
            }
        };
        let original = child
            .id()
            .and_then(|pid| crate::process::identity(pid).ok());
        let mut pending = PendingLaunch {
            child,
            bytes,
            staged: false,
            namespace_exit: None,
            control: Some(control),
            stop_grace,
            request_started: false,
            request_offset: 0,
            stage_status: Vec::new(),
            original,
            scope: Some(scope),
        };
        if pending
            .scope
            .as_mut()
            .is_none_or(|scope| scope.enroll(&pending.child).is_err())
        {
            return Err(PrepareFailure {
                owner: FailedLaunch::Pending(Box::new(pending)),
            });
        }
        Ok(pending)
    }
}
/// Failed preparation retains its actual allocated scope, including a spawned
/// helper when present. The caller must hand this same owner to abort.
pub struct PrepareFailure {
    owner: FailedLaunch,
}
enum FailedLaunch {
    Scope(CommandScope),
    Pending(Box<PendingLaunch>),
}
impl PrepareFailure {
    /// Retains original physical cleanup after a preparation failure; never redispatches.
    pub fn abort(self, cause: ironloom_core::CommandStopCause) -> crate::output::Execution {
        match self.owner {
            FailedLaunch::Scope(scope) => scope.abort(cause),
            FailedLaunch::Pending(pending) => (*pending).abort(None, cause),
        }
    }
}
impl std::fmt::Debug for PrepareFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("command preparation failed; original scope retained")
    }
}
impl std::fmt::Display for PrepareFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}
impl std::error::Error for PrepareFailure {}
/// Newly created helper blocked on its bounded input, before any command can execute.
/// Dropping it retains Tokio's kill-on-drop protection for this exact child.
pub struct PendingLaunch {
    child: tokio::process::Child,
    bytes: Vec<u8>,
    staged: bool,
    namespace_exit: Option<crate::process::ExitObservation>,
    control: Option<tokio::net::UnixStream>,
    stop_grace: Duration,
    request_started: bool,
    request_offset: usize,
    stage_status: Vec<u8>,
    original: Option<crate::process::Identity>,
    scope: Option<CommandScope>,
}
impl PendingLaunch {
    /// Retains the original helper/setup after failure; it never substitutes a replacement.
    /// The same preallocated cgroup remains owned even when no namespace metadata was delivered.
    pub fn abort(
        self,
        original: Option<crate::process::Identity>,
        cause: ironloom_core::CommandStopCause,
    ) -> crate::output::Execution {
        crate::output::linux::abort(self, original, cause)
    }

    pub(crate) fn abort_control(&mut self) -> Option<&mut tokio::net::UnixStream> {
        self.control.as_mut()
    }
    pub(crate) fn close_abort_control(&mut self) {
        self.control.take();
    }
    pub(crate) fn take_scope(&mut self) -> Option<CommandScope> {
        self.scope.take()
    }
    /// Original identity captured from this same owned helper before any setup request.
    /// Missing metadata remains absent; callers must not invent or adopt an identity.
    pub fn original_identity(&self) -> Option<&crate::process::Identity> {
        self.original.as_ref()
    }
    pub(crate) fn request_complete(&self) -> bool {
        self.request_offset == self.bytes.len()
    }

    pub(crate) fn stop_grace(&self) -> Duration {
        self.stop_grace
    }

    /// Original newly spawned child handle, used for PID identity and confirmed-stop monitoring.
    pub fn child(&mut self) -> &mut tokio::process::Child {
        &mut self.child
    }
    /// Starts only namespace setup, retaining the payload block until its exact identity is durable.
    /// The trusted helper reports bounded metadata before the blocked payload can write stdout.
    pub async fn stage(
        &mut self,
        original: &crate::process::Identity,
    ) -> Result<crate::process::Identity, SandboxError> {
        if let Some(saved) = &self.original {
            if saved != original {
                return Err(SandboxError);
            }
        } else {
            if self.child.id() != Some(original.pid)
                || crate::process::identity(original.pid)? != *original
            {
                return Err(SandboxError);
            }
            self.original = Some(original.clone());
        }
        if self.staged {
            return self
                .namespace_exit
                .as_ref()
                .map(|scope| scope.identity().clone())
                .ok_or(SandboxError);
        }
        let input = self.control.as_mut().ok_or(SandboxError)?;
        // Irreversible BEFORE the first write poll: loss of its response is never "unsent".
        self.request_started = true;
        while self.request_offset < self.bytes.len() {
            let count = input
                .write(&self.bytes[self.request_offset..])
                .await
                .map_err(|_| SandboxError)?;
            if count == 0 {
                return Err(SandboxError);
            }
            self.request_offset += count;
        }
        let output = self.child.stdout.as_mut().ok_or(SandboxError)?;
        while self.stage_status.len() < MAX_STATUS_BYTES {
            let byte = output.read_u8().await.map_err(|_| SandboxError)?;
            self.stage_status.push(byte);
            if byte == b'\n'
                && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&self.stage_status)
            {
                let pid = value
                    .get("child-pid")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|pid| u32::try_from(pid).ok())
                    .ok_or(SandboxError)?;
                let namespace = crate::process::child_identity(pid, original)?;
                let observation = crate::process::observe_exit(&namespace)?;
                if crate::process::child_identity(pid, original)? != namespace {
                    return Err(SandboxError);
                }
                self.namespace_exit = Some(observation);
                self.staged = true;
                return Ok(namespace);
            }
        }
        Err(SandboxError)
    }
    /// Transfers the exact namespace handle captured while its payload was blocked.
    /// Missing or different identity leaves stop/monitor completion uncertain.
    pub fn take_namespace_exit(
        &mut self,
        namespace: &crate::process::Identity,
    ) -> Result<CommandObservation, SandboxError> {
        if self
            .namespace_exit
            .as_ref()
            .map(crate::process::ExitObservation::identity)
            != Some(namespace)
            || self.scope.is_none()
            || self.control.is_none()
        {
            return Err(SandboxError);
        }
        Ok(CommandObservation {
            namespace: self.namespace_exit.take().ok_or(SandboxError)?,
            scope: self.scope.take().ok_or(SandboxError)?,
            control: self.control.take().ok_or(SandboxError)?,
            stop_grace: self.stop_grace,
            completion: Vec::new(),
        })
    }
    /// Transfers the original handle to its owned continuous output/cancellation monitor.
    pub fn into_child(self) -> tokio::process::Child {
        self.child
    }
}
/// Private original control and exact namespace handle, transferred together to its retained owner.
pub struct CommandObservation {
    pub(crate) namespace: crate::process::ExitObservation,
    pub(crate) scope: CommandScope,
    pub(crate) control: tokio::net::UnixStream,
    pub(crate) stop_grace: Duration,
    pub(crate) completion: Vec<u8>,
}
impl CommandObservation {
    /// Identity of the actual namespace init captured before payload release.
    pub fn identity(&self) -> &crate::process::Identity {
        self.namespace.identity()
    }
    pub(crate) async fn frame(
        control: &mut tokio::net::UnixStream,
        completion: &mut Vec<u8>,
    ) -> Result<Option<command::Frame>, SandboxError> {
        loop {
            if completion.len() >= command::MAX_COMPLETION_BYTES {
                return Err(SandboxError);
            }
            let byte = match control.read_u8().await {
                Ok(byte) => byte,
                Err(error)
                    if error.kind() == std::io::ErrorKind::UnexpectedEof
                        && completion.is_empty() =>
                {
                    return Ok(None);
                }
                Err(_) => return Err(SandboxError),
            };
            completion.push(byte);
            if byte == b'\n' {
                let frame: command::Frame =
                    serde_json::from_slice(completion).map_err(|_| SandboxError)?;
                completion.clear();
                return match &frame {
                    command::Frame::Payload { status } if !status.is_valid() => Err(SandboxError),
                    _ => Ok(Some(frame)),
                };
            }
        }
    }
}

fn root(path: &Path) -> Result<OwnedFd, SandboxError> {
    open(
        path,
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| SandboxError)
}
fn beneath(base: &OwnedFd, path: &str) -> Result<OwnedFd, SandboxError> {
    let mut current = nix::unistd::dup(base).map_err(|_| SandboxError)?;
    let parts = Path::new(path).components().collect::<Vec<_>>();
    if parts.is_empty() {
        return Err(SandboxError);
    }
    for (index, part) in parts.iter().enumerate() {
        let Component::Normal(name) = part else {
            return Err(SandboxError);
        };
        let flags = OFlag::O_PATH
            | OFlag::O_NOFOLLOW
            | OFlag::O_CLOEXEC
            | if index + 1 < parts.len() {
                OFlag::O_DIRECTORY
            } else {
                OFlag::empty()
            };
        current =
            openat(&current, Path::new(name), flags, Mode::empty()).map_err(|_| SandboxError)?;
        let kind = SFlag::from_bits_truncate(fstat(&current).map_err(|_| SandboxError)?.st_mode);
        if !matches!(kind, SFlag::S_IFREG | SFlag::S_IFDIR) {
            return Err(SandboxError);
        }
    }
    Ok(current)
}
// Scan through pinned directory descriptors without following names to another directory.
// Every writable inode must be private: a read-only mount elsewhere does not revoke writes
// through another hard link. The gateway must hold its path ownership through process stop.
fn private_inodes(fd: &OwnedFd) -> Result<(), SandboxError> {
    const MAX_ENTRIES: usize = 1_000_000;
    const MAX_DEPTH: usize = 256;
    fn visit(fd: &OwnedFd, depth: usize, remaining: &mut usize) -> Result<(), SandboxError> {
        let stat = fstat(fd).map_err(|_| SandboxError)?;
        let kind = SFlag::from_bits_truncate(stat.st_mode);
        if kind != SFlag::S_IFDIR {
            return if matches!(kind, SFlag::S_IFREG | SFlag::S_IFLNK) && stat.st_nlink == 1 {
                Ok(())
            } else {
                Err(SandboxError)
            };
        }
        if depth >= MAX_DEPTH {
            return Err(SandboxError);
        }
        for entry in std::fs::read_dir(format!("/proc/self/fd/{}", fd.as_raw_fd()))
            .map_err(|_| SandboxError)?
        {
            *remaining = remaining.checked_sub(1).ok_or(SandboxError)?;
            let name = entry.map_err(|_| SandboxError)?.file_name();
            let child = openat(
                fd,
                Path::new(&name),
                OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| SandboxError)?;
            visit(&child, depth + 1, remaining)?;
        }
        Ok(())
    }
    let mut remaining = MAX_ENTRIES;
    visit(fd, 0, &mut remaining)
}
/// Runs only in the dedicated single-threaded child before any Tokio runtime starts.
/// Mounts immutable descriptor targets, installs seccomp and replaces itself with bubblewrap.
pub fn child_main() -> Result<(), SandboxError> {
    // Install containment before reading a possibly slow parent pipe. The expected-parent check
    // rejects orphan helpers if the service died before this handler could install PDEATHSIG.
    nix::sys::prctl::set_pdeathsig(nix::sys::signal::Signal::SIGKILL).map_err(|_| SandboxError)?;
    nix::sys::prctl::set_no_new_privs().map_err(|_| SandboxError)?;
    let mut bytes = Vec::new();
    std::io::stdin()
        .lock()
        .take((MAX_REQUEST_BYTES + 1) as u64)
        .read_until(b'\n', &mut bytes)
        .map_err(|_| SandboxError)?;
    if bytes.pop() != Some(b'\n') || bytes.len() > MAX_REQUEST_BYTES {
        return Err(SandboxError);
    }
    let request: Request = serde_json::from_slice(&bytes).map_err(|_| SandboxError)?;
    if nix::unistd::getppid().as_raw() as u32 != request.parent_pid {
        return Err(SandboxError);
    }
    request.launch.validate()?;
    if !request.bwrap.is_absolute() {
        return Err(SandboxError);
    }
    let workspace = root(&request.launch.worktree)?;
    let artifact_root = root(&request.launch.artifact_root)?;
    let artifact = beneath(&artifact_root, &request.launch.paths.artifact_area)?;
    if SFlag::from_bits_truncate(fstat(&artifact).map_err(|_| SandboxError)?.st_mode)
        != SFlag::S_IFDIR
    {
        return Err(SandboxError);
    }
    private_inodes(&artifact)?;
    // Created only in this dedicated single-threaded helper: no unrelated service
    // spawn can inherit this descriptor. Bwrap reports before its payload block opens.
    let status = nix::unistd::dup(std::io::stdout()).map_err(|_| SandboxError)?;
    fcntl(&status, FcntlArg::F_SETFD(FdFlag::empty())).map_err(|_| SandboxError)?;
    let mut command = Command::new(request.bwrap);
    command.args(["--info-fd", &status.as_raw_fd().to_string()]);
    command.env_clear().args([
        "--unshare-user",
        "--unshare-pid",
        "--unshare-net",
        "--unshare-ipc",
        "--unshare-uts",
        "--new-session",
        "--die-with-parent",
        "--cap-drop",
        "ALL",
        "--clearenv",
    ]);
    for path in SYSTEM_ROOTS {
        if Path::new(path).exists() {
            command.args(["--ro-bind", path, path]);
        }
    }
    command.args([
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--setenv",
        "PATH",
        "/usr/bin:/bin",
        "--setenv",
        "HOME",
        "/tmp",
        "--setenv",
        "LANG",
        "C.UTF-8",
        "--chdir",
        WORKSPACE,
    ]);
    let executable = File::open("/proc/self/exe").map_err(|_| SandboxError)?;
    command.args([
        "--ro-bind-fd",
        &executable.as_raw_fd().to_string(),
        TRUSTED_HELPER,
    ]);
    let mut mounts = vec![workspace, artifact, executable.into()];
    command.args([
        "--ro-bind-fd",
        &mounts[0].as_raw_fd().to_string(),
        WORKSPACE,
    ]);
    command.args(["--bind-fd", &mounts[1].as_raw_fd().to_string(), ARTIFACTS]);
    for path in &request.launch.paths.write_directories {
        let fd = beneath(&mounts[0], path)?;
        if SFlag::from_bits_truncate(fstat(&fd).map_err(|_| SandboxError)?.st_mode)
            != SFlag::S_IFDIR
        {
            return Err(SandboxError);
        }
        private_inodes(&fd)?;
        command
            .arg("--bind-fd")
            .arg(fd.as_raw_fd().to_string())
            .arg(Path::new(WORKSPACE).join(path));
        mounts.push(fd);
    }
    // Descriptors become inheritable only in this single-threaded child, then bubblewrap closes
    // its setup descriptors before command execution. The service never clears CLOEXEC globally.
    for fd in &mounts {
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::empty())).map_err(|_| SandboxError)?;
    }
    let (read, write) = nix::unistd::pipe2(OFlag::O_CLOEXEC).map_err(|_| SandboxError)?;
    File::from(write)
        .write_all(&filter()?)
        .map_err(|_| SandboxError)?;
    fcntl(&read, FcntlArg::F_SETFD(FdFlag::empty())).map_err(|_| SandboxError)?;
    command
        .args([
            "--seccomp",
            &read.as_raw_fd().to_string(),
            "--",
            TRUSTED_HELPER,
            ironloom_core::SANDBOX_RELEASE_EXEC,
            command::SUPERVISOR_MODE,
            NAMESPACE_INIT_PID,
            &u64::try_from(request.stop_grace.as_nanos())
                .map_err(|_| SandboxError)?
                .to_string(),
        ])
        .args(&request.launch.command);
    let _error = command.exec();
    Err(SandboxError)
}
/// Executes original argv after its explicit expected-parent PID and one-byte release envelope.
/// This private entrypoint runs before the service runtime. Contained commands expect namespace
/// init; owned engine helpers expect their original service process. Parent loss, EOF or invalid
/// input never admits a payload. The actual executable remains bound by the owning launcher.
pub fn release_main(argv: Vec<String>) -> Result<(), SandboxError> {
    if argv
        .first()
        .is_some_and(|mode| mode == command::SUPERVISOR_MODE)
    {
        return command::run(&argv[1..]);
    }
    let argv = if argv
        .first()
        .is_some_and(|mode| mode == command::PAYLOAD_MODE)
    {
        command::unblock_payload_signals()?;
        &argv[1..]
    } else {
        &argv[..]
    };
    let (parent, argv) = argv.split_first().ok_or(SandboxError)?;
    let parent: i32 = parent.parse().map_err(|_| SandboxError)?;
    if parent <= 0 || argv.is_empty() || argv.iter().any(|arg| arg.contains('\0')) {
        return Err(SandboxError);
    }
    nix::sys::prctl::set_pdeathsig(nix::sys::signal::Signal::SIGKILL).map_err(|_| SandboxError)?;
    // Closing the setup race matters if the original parent died before prctl was installed.
    if nix::unistd::getppid().as_raw() != parent {
        return Err(SandboxError);
    }
    let mut release = [0_u8; 1];
    let mut input = std::io::stdin().lock();
    input.read_exact(&mut release).map_err(|_| SandboxError)?;
    if release[0] != RELEASE_BYTE || input.read(&mut release).map_err(|_| SandboxError)? != 0 {
        return Err(SandboxError);
    }
    if nix::unistd::getppid().as_raw() != parent {
        return Err(SandboxError);
    }
    let _error = Command::new(&argv[0]).args(&argv[1..]).exec();
    Err(SandboxError)
}
fn filter() -> Result<Vec<u8>, SandboxError> {
    use nix::libc;
    const LD_ABS: u16 = 0x20;
    const JEQ: u16 = 0x15;
    const JSET: u16 = 0x45;
    const RET: u16 = 0x06;
    const KILL: u32 = 0x80000000;
    const ALLOW: u32 = 0x7fff0000;
    const ERROR: u32 = 0x00050000;
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000003e;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc00000b7;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    return Err(SandboxError);
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let mut instructions = vec![
            (LD_ABS, 0, 0, 4),
            (JEQ, 1, 0, ARCH),
            (RET, 0, 0, KILL),
            (LD_ABS, 0, 0, 0),
            (JSET, 0, 1, 0x40000000),
            (RET, 0, 0, KILL),
        ];
        for call in [
            libc::SYS_linkat,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_link,
            libc::SYS_ptrace,
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_setns,
            libc::SYS_unshare,
            libc::SYS_bpf,
            libc::SYS_perf_event_open,
            libc::SYS_keyctl,
            libc::SYS_add_key,
            libc::SYS_request_key,
            libc::SYS_kexec_load,
            libc::SYS_reboot,
            libc::SYS_init_module,
            libc::SYS_finit_module,
            libc::SYS_delete_module,
            libc::SYS_userfaultfd,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_pidfd_getfd,
            libc::SYS_open_by_handle_at,
            libc::SYS_name_to_handle_at,
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_register,
            libc::SYS_io_uring_enter,
        ] {
            instructions.push((JEQ, 0, 1, call as u32));
            instructions.push((RET, 0, 0, ERROR | libc::EPERM as u32));
        }
        instructions.push((JEQ, 0, 1, libc::SYS_clone3 as u32));
        instructions.push((RET, 0, 0, ERROR | libc::ENOSYS as u32));
        let namespaces = (libc::CLONE_NEWNS
            | libc::CLONE_NEWCGROUP
            | libc::CLONE_NEWUTS
            | libc::CLONE_NEWIPC
            | libc::CLONE_NEWUSER
            | libc::CLONE_NEWPID
            | libc::CLONE_NEWNET) as u32;
        instructions.extend([
            (JEQ, 0, 4, libc::SYS_clone as u32),
            (LD_ABS, 0, 0, 16),
            (JSET, 0, 1, namespaces),
            (RET, 0, 0, ERROR | libc::EPERM as u32),
            (RET, 0, 0, ALLOW),
            (RET, 0, 0, ALLOW),
        ]);
        Ok(instructions
            .into_iter()
            .flat_map(|(code, jt, jf, k)| {
                let mut bytes = Vec::with_capacity(8);
                bytes.extend(code.to_ne_bytes());
                bytes.extend([jt, jf]);
                bytes.extend(k.to_ne_bytes());
                bytes
            })
            .collect())
    }
}

#[cfg(test)]
mod control_tests {
    use super::*;
    const PARTIAL_FRAME_WINDOW: Duration = Duration::from_millis(10);

    fn pair() -> (tokio::net::UnixStream, tokio::net::UnixStream) {
        let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        writer.set_nonblocking(true).unwrap();
        (
            tokio::net::UnixStream::from_std(reader).unwrap(),
            tokio::net::UnixStream::from_std(writer).unwrap(),
        )
    }

    #[tokio::test]
    async fn private_frames_distinguish_release_exit_code_and_signal() {
        let (mut reader, mut writer) = pair();
        let mut bytes = Vec::new();
        for frame in [
            command::Frame::Released {},
            command::Frame::Payload {
                status: ironloom_core::CommandPayloadExit::Code { code: 143 },
            },
            command::Frame::Payload {
                status: ironloom_core::CommandPayloadExit::Signal { signal: 15 },
            },
        ] {
            bytes.extend(serde_json::to_vec(&frame).unwrap());
            bytes.push(b'\n');
        }
        writer.write_all(&bytes).await.unwrap();
        writer.shutdown().await.unwrap();
        let mut buffered = Vec::new();
        assert!(matches!(
            CommandObservation::frame(&mut reader, &mut buffered)
                .await
                .unwrap(),
            Some(command::Frame::Released {})
        ));
        assert!(matches!(
            CommandObservation::frame(&mut reader, &mut buffered)
                .await
                .unwrap(),
            Some(command::Frame::Payload {
                status: ironloom_core::CommandPayloadExit::Code { code: 143 }
            })
        ));
        assert!(matches!(
            CommandObservation::frame(&mut reader, &mut buffered)
                .await
                .unwrap(),
            Some(command::Frame::Payload {
                status: ironloom_core::CommandPayloadExit::Signal { signal: 15 }
            })
        ));
        assert!(
            CommandObservation::frame(&mut reader, &mut buffered)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn canceled_private_read_retains_partial_original_frame() {
        let (mut reader, mut writer) = pair();
        let prefix = b"{\"type\":\"pay";
        writer.write_all(prefix).await.unwrap();
        let mut buffered = Vec::new();
        assert!(
            tokio::time::timeout(
                PARTIAL_FRAME_WINDOW,
                CommandObservation::frame(&mut reader, &mut buffered)
            )
            .await
            .is_err()
        );
        assert_eq!(buffered, prefix);
        writer
            .write_all(b"load\",\"status\":{\"type\":\"signal\",\"signal\":15}}\n")
            .await
            .unwrap();
        assert!(matches!(
            CommandObservation::frame(&mut reader, &mut buffered)
                .await
                .unwrap(),
            Some(command::Frame::Payload {
                status: ironloom_core::CommandPayloadExit::Signal { signal: 15 }
            })
        ));
        assert!(buffered.is_empty());
    }

    #[tokio::test]
    async fn malformed_truncated_and_unbounded_private_frames_are_not_results() {
        for bytes in [
            b"{\"type\":\"released\",\"unexpected\":1}\n".to_vec(),
            b"{\"type\":\"payload\",\"status\":{\"type\":\"signal\",\"signal\":0}}\n".to_vec(),
            b"{\"type\":".to_vec(),
            vec![b'x'; command::MAX_COMPLETION_BYTES + 1],
        ] {
            let (mut reader, mut writer) = pair();
            writer.write_all(&bytes).await.unwrap();
            writer.shutdown().await.unwrap();
            assert!(
                CommandObservation::frame(&mut reader, &mut Vec::new())
                    .await
                    .is_err()
            );
        }
    }
    const OWNED_ABORT_DEADLINE: Duration = Duration::from_secs(2);
    const SETUP_GRACE: Duration = Duration::from_millis(20);

    fn blocked_fixture(root: &Path) -> Launch {
        let worktree = root.join("workspace");
        let artifacts = root.join("artifacts");
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        std::fs::create_dir_all(artifacts.join("role")).unwrap();
        let paths = ironloom_worktrees::factory::WorkerPaths::new(
            ironloom_worktrees::factory::WorkerPathsData {
                assignment_id: ironloom_core::AssignmentId::new("abort-assignment").unwrap(),
                worker_id: ironloom_core::WorkerId::new("abort-worker").unwrap(),
                write_files: vec![],
                write_directories: vec!["src".into()],
                artifact_area: "role".into(),
            },
        )
        .unwrap();
        Launch::new(worktree, artifacts, paths, vec!["/bin/true".into()]).unwrap()
    }

    fn scope_runner(root: &Path) -> Runner {
        use std::os::unix::fs::PermissionsExt;
        // An ordinary echo utility deliberately cannot acknowledge the trusted protocol.
        // It stays blocked before input, avoiding an executable-exit/enrollment race.
        let helper = root.join("echo-helper");
        std::fs::write(&helper, "#!/bin/sh\nexec /bin/cat\n").unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let delegated = std::env::var_os("IRONLOOM_COMMAND_CGROUP_ROOT")
            .expect("physical scope controls require a delegated cgroup-v2 root");
        Runner::new(helper, "/usr/bin/bwrap".into(), delegated.into()).unwrap()
    }

    #[tokio::test]
    async fn never_requested_setup_reaps_helper_and_observes_original_cgroup_empty() {
        let root = tempfile::tempdir().unwrap();
        let runner = scope_runner(root.path());
        let operation = ironloom_core::ActorId::new(uuid::Uuid::new_v4().to_string()).unwrap();
        let scope = runner.create_scope(&operation).unwrap();
        let expected = scope.identity().clone();
        let pending = runner
            .prepare(blocked_fixture(root.path()), SETUP_GRACE, scope)
            .await
            .unwrap();
        let original = pending.original_identity().unwrap().clone();
        let pinned = crate::process::observe_exit(&original).unwrap();
        assert!(!pending.request_started);
        let execution = pending.abort(
            Some(original),
            ironloom_core::CommandStopCause::Cancellation,
        );
        let facts = tokio::time::timeout(OWNED_ABORT_DEADLINE, execution.finished)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(OWNED_ABORT_DEADLINE, pinned.wait_closed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            facts.closure,
            Some(ironloom_core::CommandCleanupReceipt::LinuxCgroupEmpty { scope: expected })
        );
        assert!(
            facts.payload.is_none(),
            "helper status is not a payload exit"
        );
        assert_eq!(
            facts.stdout.state,
            ironloom_core::CommandStreamState::Complete
        );
        assert_eq!(
            facts.stderr.state,
            ironloom_core::CommandStreamState::Complete
        );
    }

    #[tokio::test]
    async fn missing_helper_capture_does_not_lose_the_original_cgroup_owner() {
        let root = tempfile::tempdir().unwrap();
        let runner = scope_runner(root.path());
        let operation = ironloom_core::ActorId::new(uuid::Uuid::new_v4().to_string()).unwrap();
        let scope = runner.create_scope(&operation).unwrap();
        let expected = scope.identity().clone();
        let mut pending = runner
            .prepare(blocked_fixture(root.path()), SETUP_GRACE, scope)
            .await
            .unwrap();
        let actual = pending.original_identity().unwrap().clone();
        let pinned = crate::process::observe_exit(&actual).unwrap();
        pending.original = None;
        assert!(!pending.request_started);
        let execution = pending.abort(None, ironloom_core::CommandStopCause::Cancellation);
        let facts = tokio::time::timeout(OWNED_ABORT_DEADLINE, execution.finished)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(OWNED_ABORT_DEADLINE, pinned.wait_closed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            facts.closure,
            Some(ironloom_core::CommandCleanupReceipt::LinuxCgroupEmpty { scope: expected })
        );
        assert!(facts.payload.is_none());
        assert_eq!(
            facts.stdout.state,
            ironloom_core::CommandStreamState::Complete
        );
        assert_eq!(
            facts.stderr.state,
            ironloom_core::CommandStreamState::Complete
        );
    }

    #[tokio::test]
    async fn begun_request_without_namespace_ack_still_closes_original_cgroup() {
        let root = tempfile::tempdir().unwrap();
        let runner = scope_runner(root.path());
        let operation = ironloom_core::ActorId::new(uuid::Uuid::new_v4().to_string()).unwrap();
        let scope = runner.create_scope(&operation).unwrap();
        let expected = scope.identity().clone();
        let mut pending = runner
            .prepare(blocked_fixture(root.path()), SETUP_GRACE, scope)
            .await
            .unwrap();
        let original = pending.original_identity().unwrap().clone();
        let pinned = crate::process::observe_exit(&original).unwrap();
        assert!(pending.stage(&original).await.is_err());
        assert!(pending.request_started);
        let execution = pending.abort(
            Some(original),
            ironloom_core::CommandStopCause::Cancellation,
        );
        let facts = tokio::time::timeout(OWNED_ABORT_DEADLINE, execution.finished)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(OWNED_ABORT_DEADLINE, pinned.wait_closed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            facts.closure,
            Some(ironloom_core::CommandCleanupReceipt::LinuxCgroupEmpty { scope: expected })
        );
        assert!(facts.payload.is_none());
        assert_eq!(
            facts.stdout.state,
            ironloom_core::CommandStreamState::Complete
        );
        assert_eq!(
            facts.stderr.state,
            ironloom_core::CommandStreamState::Complete
        );
    }
}
