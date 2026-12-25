//! macOS custom-Seatbelt command containment.
//! Root exit and process-group cleanup never establish detached descendant absence.
pub use crate::launch::{Launch, SandboxError};
mod profile;
pub use profile::Profile;

use crate::process::{
    self, ExitObservation, Identity,
    tracker::{CheckFailed, Tracker},
};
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

const MAX_STATUS_BYTES: usize = 4096;
pub(crate) const RELEASE: u8 = b'r';
pub(crate) const STOP: u8 = b's';
const READY: &str = "ready";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    parent_pid: u32,
    sandbox_exec: PathBuf,
    launch: Launch,
    stop_grace: std::time::Duration,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stage {
    payload: Identity,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Frame {
    Released,
    Payload { status: i32 },
}

/// Infrastructure-selected trusted service executable and system Seatbelt launcher.
pub struct Runner {
    helper: PathBuf,
    sandbox_exec: PathBuf,
}
impl Runner {
    /// Requires absolute trusted executable paths, without a PATH fallback.
    pub fn new(helper: PathBuf, sandbox_exec: PathBuf) -> Result<Self, SandboxError> {
        if !helper.is_absolute() || !sandbox_exec.is_absolute() {
            return Err(SandboxError);
        }
        Ok(Self {
            helper,
            sandbox_exec,
        })
    }
    /// Creates only the blocked original helper; no untrusted payload is released.
    pub async fn prepare(
        &self,
        launch: Launch,
        stop_grace: std::time::Duration,
    ) -> Result<PendingLaunch, SandboxError> {
        launch.validate()?;
        let mut request = serde_json::to_vec(&Request {
            parent_pid: std::process::id(),
            sandbox_exec: self.sandbox_exec.clone(),
            launch,
            stop_grace,
        })
        .map_err(|_| SandboxError)?;
        if request.len() >= crate::launch::MAX_REQUEST_BYTES {
            return Err(SandboxError);
        }
        request.push(b'\n');
        let (parent, child_control) = ControlStream::pair().map_err(|_| SandboxError)?;
        parent.set_nonblocking(true).map_err(|_| SandboxError)?;
        let control = tokio::net::UnixStream::from_std(parent).map_err(|_| SandboxError)?;
        let child = tokio::process::Command::new(&self.helper)
            .arg("sandbox-child")
            .env_clear()
            .stdin(Stdio::from(OwnedFd::from(child_control)))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| SandboxError)?;
        let original = child.id().and_then(|pid| process::identity(pid).ok());
        Ok(PendingLaunch {
            child,
            control: Some(control),
            request,
            offset: 0,
            request_started: false,
            original,
            payload: None,
            tracker: None,
            status_bytes: Vec::new(),
            stop_grace,
        })
    }
}
/// Same original blocked helper, retained across staging and durable authority checks.
pub struct PendingLaunch {
    pub(crate) child: tokio::process::Child,
    pub(crate) control: Option<tokio::net::UnixStream>,
    request: Vec<u8>,
    offset: usize,
    pub(crate) request_started: bool,
    pub(crate) original: Option<Identity>,
    pub(crate) payload: Option<Identity>,
    pub(crate) tracker: Option<Tracker>,
    status_bytes: Vec<u8>,
    pub(crate) stop_grace: std::time::Duration,
}
impl PendingLaunch {
    /// Returns the exact captured original identity, without a replacement lookup.
    pub fn original_identity(&self) -> Option<&Identity> {
        self.original.as_ref()
    }
    /// Borrows the original helper handle while the payload remains blocked.
    pub fn child(&mut self) -> &mut tokio::process::Child {
        &mut self.child
    }
    /// Installs Seatbelt and observes the actual blocked payload before release.
    pub async fn stage(&mut self, original: &Identity) -> Result<Identity, SandboxError> {
        use tokio::io::AsyncWriteExt;
        if self.original.as_ref() != Some(original) || self.child.id() != Some(original.pid) {
            return Err(SandboxError);
        }
        if let Some(payload) = &self.payload {
            return Ok(payload.clone());
        }
        if self.tracker.is_none() {
            self.tracker =
                Some(Tracker::new(std::slice::from_ref(original)).map_err(CheckFailed::log)?);
        }
        let control = self.control.as_mut().ok_or(SandboxError)?;
        while self.offset < self.request.len() {
            self.request_started = true;
            let count = control
                .write(&self.request[self.offset..])
                .await
                .map_err(|_| SandboxError)?;
            if count == 0 {
                return Err(SandboxError);
            }
            self.offset += count;
        }
        let stage: Stage = message(control, &mut self.status_bytes).await?;
        if process::child_identity(stage.payload.pid, original)? != stage.payload {
            return Err(SandboxError);
        }
        self.tracker
            .as_mut()
            .ok_or(SandboxError)?
            .observe(stage.payload.clone())
            .map_err(CheckFailed::log)?;
        self.payload = Some(stage.payload.clone());
        self.status_bytes.clear();
        Ok(stage.payload)
    }
    /// Transfers the original tracking and private control exactly once, without a new census.
    pub fn take_namespace_exit(
        &mut self,
        payload: &Identity,
    ) -> Result<CommandObservation, SandboxError> {
        if self.payload.as_ref() != Some(payload) {
            return Err(SandboxError);
        }
        Ok(CommandObservation {
            payload: self.payload.clone(),
            tracker: self.tracker.take().ok_or(SandboxError)?,
            control: self.control.take().ok_or(SandboxError)?,
            stop_grace: self.stop_grace,
            status_bytes: Vec::new(),
        })
    }
    /// Transfers the original helper to the same retained physical monitor.
    pub fn into_child(self) -> tokio::process::Child {
        self.child
    }
    /// Retains post-spawn cleanup and independent collection even after staging fails.
    pub fn abort(
        self,
        original: Option<Identity>,
        cause: ironloom_core::CommandStopCause,
    ) -> crate::output::Execution {
        crate::output::macos::abort(self, original, cause)
    }
}
/// Best-effort original Mac tracking/control; never a Linux namespace proof.
pub struct CommandObservation {
    pub(crate) payload: Option<Identity>,
    pub(crate) tracker: Tracker,
    pub(crate) control: tokio::net::UnixStream,
    pub(crate) stop_grace: std::time::Duration,
    pub(crate) status_bytes: Vec<u8>,
}
pub(crate) async fn message<T: DeserializeOwned>(
    control: &mut tokio::net::UnixStream,
    bytes: &mut Vec<u8>,
) -> Result<T, SandboxError> {
    use tokio::io::AsyncReadExt;
    while bytes.len() < MAX_STATUS_BYTES {
        let byte = control.read_u8().await.map_err(|_| SandboxError)?;
        if byte == b'\n' {
            return serde_json::from_slice(bytes).map_err(|_| SandboxError);
        }
        bytes.push(byte);
    }
    Err(SandboxError)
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
    // Keep the group anchor alive during graceful group termination. The trusted
    // payload release entrypoint removes this inherited mask before untrusted exec.
    term_mask(nix::sys::signal::SigmaskHow::SIG_BLOCK)?;
    let result = anchor();
    // Premature parent/control loss does not allow an original command to continue deliberately.
    // Abrupt service loss can miss escaped descendants under the approved best-effort policy.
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
        send(&mut control, &Frame::Released)?;
        enum Event {
            Control,
            Exit(Result<i32, SandboxError>),
        }
        let (events, incoming) = std::sync::mpsc::channel();
        let mut loss_control = control.try_clone().map_err(|_| SandboxError)?;
        let commands = events.clone();
        let control_task = std::thread::spawn(move || {
            let mut byte = [0];
            let _ = loss_control.read_exact(&mut byte);
            let _ = commands.send(Event::Control);
        });
        let exit_task = std::thread::spawn(move || {
            let _ = events.send(Event::Exit(exit.wait_blocking(None)));
        });
        let event = incoming.recv().map_err(|_| SandboxError)?;
        let stop = !matches!(event, Event::Exit(Ok(_)));
        if stop {
            // This sole Child owner cannot reap/reuse the payload while signalling it.
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(i32::try_from(payload.id()).map_err(|_| SandboxError)?),
                nix::sys::signal::Signal::SIGTERM,
            )
            .map_err(|_| SandboxError)?;
            if incoming.recv_timeout(request.stop_grace).is_err() {
                payload.kill().map_err(|_| SandboxError)?;
            }
        }
        let status = payload.wait().map_err(|_| SandboxError)?;
        exit_task.join().map_err(|_| SandboxError)?;
        match event {
            Event::Exit(Ok(raw)) if raw == status.into_raw() => {}
            Event::Control => {}
            _ => return Err(SandboxError),
        }
        send(
            &mut control,
            &Frame::Payload {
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
        &Frame::Payload {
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
    term_mask(nix::sys::signal::SigmaskHow::SIG_UNBLOCK)?;
    let _ = Command::new(&args[0])
        .args(&args[1..])
        .stdin(Stdio::null())
        .exec();
    Err(SandboxError)
}

fn term_mask(how: nix::sys::signal::SigmaskHow) -> Result<(), SandboxError> {
    let mut mask = nix::sys::signal::SigSet::empty();
    mask.add(nix::sys::signal::Signal::SIGTERM);
    nix::sys::signal::pthread_sigmask(how, Some(&mask), None).map_err(|_| SandboxError)
}
