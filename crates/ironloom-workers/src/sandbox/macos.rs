//! macOS custom-Seatbelt command containment.
//! Root exit and process-group cleanup never establish detached descendant absence.
pub use crate::launch::{Launch, SandboxError};
mod profile;
pub use profile::Profile;

use crate::process::{self, ExitObservation, Identity, Snapshot};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{Read, Write},
    os::{
        fd::OwnedFd,
        unix::{
            net::UnixStream as ControlStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::PathBuf,
    process::{Command, Stdio},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAX_STATUS_BYTES: usize = 4096;
const RELEASE: u8 = b'r';
const STOP: u8 = b's';
const READY: &str = "ready";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    parent_pid: u32,
    sandbox_exec: PathBuf,
    launch: Launch,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stage {
    payload: Identity,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Completion {
    pub(crate) status: i32,
}

fn receive<T: DeserializeOwned>(input: &mut impl Read, limit: usize) -> Result<T, SandboxError> {
    let mut bytes = Vec::new();
    for _ in 0..limit {
        let mut byte = [0];
        input.read_exact(&mut byte).map_err(|_| SandboxError)?;
        if byte[0] == b'\n' {
            return serde_json::from_slice(&bytes).map_err(|_| SandboxError);
        }
        bytes.push(byte[0]);
    }
    Err(SandboxError)
}
fn send(output: &mut impl Write, value: &impl Serialize) -> Result<(), SandboxError> {
    let bytes = serde_json::to_vec(value).map_err(|_| SandboxError)?;
    if bytes.len() >= MAX_STATUS_BYTES {
        return Err(SandboxError);
    }
    output
        .write_all(&bytes)
        .and_then(|()| output.write_all(b"\n"))
        .and_then(|()| output.flush())
        .map_err(|_| SandboxError)
}
async fn message<T: DeserializeOwned>(
    control: &mut tokio::net::UnixStream,
) -> Result<T, SandboxError> {
    let mut bytes = Vec::new();
    for _ in 0..MAX_STATUS_BYTES {
        let byte = control.read_u8().await.map_err(|_| SandboxError)?;
        if byte == b'\n' {
            return serde_json::from_slice(&bytes).map_err(|_| SandboxError);
        }
        bytes.push(byte);
    }
    Err(SandboxError)
}

/// Infrastructure-selected existing service executable and system Seatbelt launcher.
/// Construction performs no command execution and accepts no worker-authored policy.
pub struct Runner {
    helper: PathBuf,
    sandbox_exec: PathBuf,
}
impl Runner {
    /// Requires explicit absolute trusted binaries; no PATH search or unconstrained fallback.
    pub fn new(helper: PathBuf, sandbox_exec: PathBuf) -> Result<Self, SandboxError> {
        if !helper.is_absolute() || !sandbox_exec.is_absolute() {
            return Err(SandboxError);
        }
        Ok(Self {
            helper,
            sandbox_exec,
        })
    }
    /// Starts the trusted original anchor blocked on its private bounded request stream.
    /// The original kernel identity must be durable before staging or releasing a payload.
    pub async fn prepare(&self, launch: Launch) -> Result<PendingLaunch, SandboxError> {
        launch.validate()?;
        let request = serde_json::to_vec(&Request {
            parent_pid: std::process::id(),
            sandbox_exec: self.sandbox_exec.clone(),
            launch,
        })
        .map_err(|_| SandboxError)?;
        if request.len() >= crate::launch::MAX_REQUEST_BYTES {
            return Err(SandboxError);
        }
        let (parent, child) = ControlStream::pair().map_err(|_| SandboxError)?;
        parent.set_nonblocking(true).map_err(|_| SandboxError)?;
        let mut command = tokio::process::Command::new(&self.helper);
        command
            .arg("sandbox-child")
            .env_clear()
            .stdin(Stdio::from(OwnedFd::from(child)))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = command.spawn().map_err(|_| SandboxError)?;
        Ok(PendingLaunch {
            child,
            control: Some(tokio::net::UnixStream::from_std(parent).map_err(|_| SandboxError)?),
            request,
            observation: None,
            released: false,
        })
    }
}
/// Original trusted helper and private control stream while its command remains blocked.
pub struct PendingLaunch {
    child: tokio::process::Child,
    control: Option<tokio::net::UnixStream>,
    request: Vec<u8>,
    observation: Option<MacObservation>,
    released: bool,
}
impl PendingLaunch {
    /// Exact original helper handle, never a caller-selected process.
    pub fn child(&mut self) -> &mut tokio::process::Child {
        &mut self.child
    }
    /// Installs actual containment and captures the distinct blocked payload before release.
    /// The caller must durably record both helper and payload identities and current authority.
    pub async fn stage(&mut self, original: &Identity) -> Result<Identity, SandboxError> {
        if self.child.id() != Some(original.pid)
            || self.request.is_empty()
            || self.observation.is_some()
        {
            return Err(SandboxError);
        }
        let root_exit = ExitObservation::new(original)?;
        let baseline = Snapshot::capture()?;
        let control = self.control.as_mut().ok_or(SandboxError)?;
        control
            .write_all(&self.request)
            .await
            .map_err(|_| SandboxError)?;
        control.write_all(b"\n").await.map_err(|_| SandboxError)?;
        self.request.clear();
        let stage: Stage = message(control).await?;
        if process::child_identity(stage.payload.pid, original)? != stage.payload {
            return Err(SandboxError);
        }
        let payload_exit = ExitObservation::new(&stage.payload)?;
        self.observation = Some(MacObservation {
            root: original.clone(),
            payload: stage.payload.clone(),
            root_exit,
            payload_exit,
            baseline,
            control: None,
            released: false,
            status_bytes: Vec::new(),
        });
        Ok(stage.payload)
    }
    /// Releases only the existing blocked payload after the caller's final durable authority check.
    pub async fn release(&mut self) -> Result<(), SandboxError> {
        if self.observation.is_none() || self.released {
            return Err(SandboxError);
        }
        self.control
            .as_mut()
            .ok_or(SandboxError)?
            .write_all(&[RELEASE])
            .await
            .map_err(|_| SandboxError)?;
        self.released = true;
        Ok(())
    }
    /// Transfers the same original observers/control stream, never a new post-launch observation.
    pub fn take_observation(&mut self, payload: &Identity) -> Result<MacObservation, SandboxError> {
        if self.observation.as_ref().map(|value| &value.payload) != Some(payload) {
            return Err(SandboxError);
        }
        let mut value = self.observation.take().ok_or(SandboxError)?;
        value.control = self.control.take();
        value.released = self.released;
        Ok(value)
    }
    /// Transfers the same original helper handle to its retained output/cleanup monitor.
    pub fn into_child(self) -> tokio::process::Child {
        self.child
    }
}
/// Retained original Mac observers and private launch control, distinct from a Linux namespace.
pub struct MacObservation {
    pub(crate) root: Identity,
    pub(crate) payload: Identity,
    pub(crate) root_exit: ExitObservation,
    pub(crate) payload_exit: ExitObservation,
    pub(crate) baseline: Snapshot,
    control: Option<tokio::net::UnixStream>,
    pub(crate) released: bool,
    status_bytes: Vec<u8>,
}
impl MacObservation {
    pub(crate) async fn request_stop(&mut self) -> Result<(), SandboxError> {
        self.control
            .as_mut()
            .ok_or(SandboxError)?
            .write_all(&[STOP])
            .await
            .map_err(|_| SandboxError)
    }
    pub(crate) async fn completion(&mut self) -> Result<Completion, SandboxError> {
        while self.status_bytes.len() < MAX_STATUS_BYTES {
            let mut byte = [0];
            let count = self
                .control
                .as_mut()
                .ok_or(SandboxError)?
                .read(&mut byte)
                .await
                .map_err(|_| SandboxError)?;
            if count != 1 {
                return Err(SandboxError);
            }
            if byte[0] == b'\n' {
                return serde_json::from_slice(&self.status_bytes).map_err(|_| SandboxError);
            }
            self.status_bytes.push(byte[0]);
        }
        Err(SandboxError)
    }
}

fn private_stdin() -> Result<std::fs::File, SandboxError> {
    let fd = nix::unistd::dup(std::io::stdin()).map_err(|_| SandboxError)?;
    nix::fcntl::fcntl(
        &fd,
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC),
    )
    .map_err(|_| SandboxError)?;
    Ok(std::fs::File::from(fd))
}
fn kill_original_group() {
    let pid = nix::unistd::getpid();
    if nix::unistd::getpgid(None) == Ok(pid) && nix::unistd::getsid(None) == Ok(pid) {
        let _ = nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGKILL);
    }
}
/// Existing service-binary helper entrypoint, called before any async service runtime.
/// It retains the original session/group anchor and never shares its private channel with payload.
pub fn child_main() -> Result<(), SandboxError> {
    nix::unistd::setsid().map_err(|_| SandboxError)?;
    let result = anchor();
    // Premature parent/control loss does not allow an original command to continue deliberately.
    // Abrupt service loss before this is observed still retains durable uncertainty on recovery.
    kill_original_group();
    result
}
fn anchor() -> Result<(), SandboxError> {
    let mut control = private_stdin()?;
    let request: Request = receive(&mut control, crate::launch::MAX_REQUEST_BYTES)?;
    if nix::unistd::getppid().as_raw() as u32 != request.parent_pid
        || !request.sandbox_exec.is_absolute()
    {
        return Err(SandboxError);
    }
    let helper = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|_| SandboxError)?;
    let mut profile = Profile::for_launch(&request.launch)?;
    profile.allow_helper(&helper)?;
    let (mut child_control, payload_control) = ControlStream::pair().map_err(|_| SandboxError)?;
    let mut payload = Command::new(request.sandbox_exec)
        .args(["-p", profile.as_str()])
        .arg(&helper)
        .arg(ironloom_core::SANDBOX_RELEASE_EXEC)
        .arg(std::process::id().to_string())
        .args(&request.launch.command)
        .current_dir(std::fs::canonicalize(&request.launch.worktree).map_err(|_| SandboxError)?)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .stdin(Stdio::from(OwnedFd::from(payload_control)))
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|_| SandboxError)?;
    let ready: String = receive(&mut child_control, MAX_STATUS_BYTES)?;
    if ready != READY {
        return Err(SandboxError);
    }
    let payload_identity =
        process::child_identity(payload.id(), &process::identity(std::process::id())?)?;
    send(
        &mut control,
        &Stage {
            payload: payload_identity.clone(),
        },
    )?;
    let mut release = [0];
    control.read_exact(&mut release).map_err(|_| SandboxError)?;
    if nix::unistd::getppid().as_raw() as u32 != request.parent_pid {
        return Err(SandboxError);
    }
    let exit = ExitObservation::new(&payload_identity)?;
    let status = if release == [STOP] {
        // Sole owner: the child cannot be reaped/reused concurrently with this signal.
        payload.kill().map_err(|_| SandboxError)?;
        payload.wait().map_err(|_| SandboxError)?
    } else if release == [RELEASE] {
        child_control
            .write_all(&release)
            .map_err(|_| SandboxError)?;
        child_control
            .shutdown(std::net::Shutdown::Write)
            .map_err(|_| SandboxError)?;
        enum Event {
            Control(bool),
            Exit(Result<i32, SandboxError>),
        }
        let (events, incoming) = std::sync::mpsc::channel();
        let mut loss_control = control.try_clone().map_err(|_| SandboxError)?;
        let commands = events.clone();
        let control_task = std::thread::spawn(move || {
            let mut byte = [0];
            let stop = loss_control.read_exact(&mut byte).is_ok() && byte == [STOP];
            let _ = commands.send(Event::Control(stop));
        });
        let exit_task = std::thread::spawn(move || {
            let _ = events.send(Event::Exit(exit.wait_blocking(None)));
        });
        let event = incoming.recv().map_err(|_| SandboxError)?;
        let stop = matches!(event, Event::Control(_));
        if stop {
            payload.kill().map_err(|_| SandboxError)?;
        }
        let status = payload.wait().map_err(|_| SandboxError)?;
        exit_task.join().map_err(|_| SandboxError)?;
        match event {
            Event::Exit(Ok(raw)) if raw == status.into_raw() => {}
            Event::Control(true) => {}
            _ => return Err(SandboxError),
        }
        send(
            &mut control,
            &Completion {
                status: status.into_raw(),
            },
        )?;
        // Stay the original group anchor after exact payload reap. No further PID signal.
        if !stop {
            let _ = incoming.recv().map_err(|_| SandboxError)?;
        }
        control_task.join().map_err(|_| SandboxError)?;
        // The service still owns this anchor and performs the final group kill/reap.
        let mut byte = [0];
        let _ = control.read_exact(&mut byte);
        return Err(SandboxError);
    } else {
        return Err(SandboxError);
    };
    // Blocked cancellation never launched untrusted argv; its exact child was still owned.
    send(
        &mut control,
        &Completion {
            status: status.into_raw(),
        },
    )?;
    let mut byte = [0];
    let _ = control.read_exact(&mut byte);
    Err(SandboxError)
}
/// Existing private release entrypoint after Seatbelt is installed, before untrusted argv executes.
/// Its control stdin is replaced by null at exec; every duplicated control descriptor is CLOEXEC.
pub fn release_main(argv: Vec<String>) -> Result<(), SandboxError> {
    let (parent, args) = argv.split_first().ok_or(SandboxError)?;
    let parent: i32 = parent.parse().map_err(|_| SandboxError)?;
    if parent <= 0
        || args.is_empty()
        || args.iter().any(|arg| arg.contains('\0'))
        || nix::unistd::getppid().as_raw() != parent
    {
        return Err(SandboxError);
    }
    let mut control = private_stdin()?;
    send(&mut control, &READY)?;
    let mut release = [0];
    control.read_exact(&mut release).map_err(|_| SandboxError)?;
    let mut end = [0];
    if release != [RELEASE]
        || control.read(&mut end).map_err(|_| SandboxError)? != 0
        || nix::unistd::getppid().as_raw() != parent
    {
        return Err(SandboxError);
    }
    drop(control);
    let _ = Command::new(&args[0])
        .args(&args[1..])
        .stdin(Stdio::null())
        .exec();
    Err(SandboxError)
}
