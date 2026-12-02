//! Trusted Linux command supervisor inside the original PID namespace.
use super::{RELEASE_BYTE, SandboxError, TRUSTED_HELPER};
use ironloom_core::{CommandPayloadExit, SANDBOX_RELEASE_EXEC};
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, FdFlag, fcntl},
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::{
        signal::{SigSet, Signal, kill},
        signalfd::{SfdFlags, SignalFd},
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::{Pid, dup},
};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    os::{fd::AsFd, unix::net::UnixStream},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub(super) const SUPERVISOR_MODE: &str = "command-supervisor";
pub(super) const PAYLOAD_MODE: &str = "command-payload";
pub(crate) const STOP_BYTE: u8 = b's';
pub(super) const MAX_COMPLETION_BYTES: usize = 128;

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Frame {
    Released {},
    Payload { status: CommandPayloadExit },
}
fn report(control: &mut UnixStream, frame: Frame) -> Result<(), SandboxError> {
    let mut bytes = serde_json::to_vec(&frame).map_err(|_| SandboxError)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_COMPLETION_BYTES {
        return Err(SandboxError);
    }
    control.write_all(&bytes).map_err(|_| SandboxError)
}

fn terminate() -> Result<(), SandboxError> {
    // Linux kill(-1) cannot reach processes outside this PID namespace and excludes
    // the calling supervisor and namespace init. Session/group changes do not escape it.
    match kill(Pid::from_raw(-1), Signal::SIGTERM) {
        Ok(()) | Err(Errno::ESRCH) => Ok(()),
        Err(_) => Err(SandboxError),
    }
}

fn begin_stop(deadline: &mut Option<Instant>, grace: Duration) -> Result<(), SandboxError> {
    if deadline.is_none() {
        *deadline = Some(Instant::now().checked_add(grace).ok_or(SandboxError)?);
        terminate()?;
    }
    Ok(())
}

pub(super) fn run(argv: &[String]) -> Result<(), SandboxError> {
    let [parent, grace, command @ ..] = argv else {
        return Err(SandboxError);
    };
    let parent: i32 = parent.parse().map_err(|_| SandboxError)?;
    let grace = Duration::from_nanos(grace.parse().map_err(|_| SandboxError)?);
    if parent != 1 || command.is_empty() || nix::unistd::getppid().as_raw() != parent {
        return Err(SandboxError);
    }
    nix::sys::prctl::set_pdeathsig(Signal::SIGKILL).map_err(|_| SandboxError)?;
    nix::sys::prctl::set_dumpable(false).map_err(|_| SandboxError)?;
    nix::sys::prctl::set_child_subreaper(true).map_err(|_| SandboxError)?;
    if nix::unistd::getppid().as_raw() != parent {
        return Err(SandboxError);
    }
    let mut control = UnixStream::from(dup(std::io::stdin()).map_err(|_| SandboxError)?);
    fcntl(&control, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(|_| SandboxError)?;
    let null = std::fs::File::open("/dev/null").map_err(|_| SandboxError)?;
    nix::unistd::dup2_stdin(&null).map_err(|_| SandboxError)?;
    let mut release = [0];
    control.read_exact(&mut release).map_err(|_| SandboxError)?;
    if release[0] != RELEASE_BYTE {
        return Err(SandboxError);
    }
    let mut blocked = SigSet::empty();
    blocked.add(Signal::SIGCHLD);
    blocked.thread_block().map_err(|_| SandboxError)?;
    let signals = SignalFd::with_flags(&blocked, SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK)
        .map_err(|_| SandboxError)?;
    // The child installs its own parent-death check before exec; no unsafe pre_exec hook.
    let mut payload = Command::new(TRUSTED_HELPER)
        .arg(SANDBOX_RELEASE_EXEC)
        .arg(PAYLOAD_MODE)
        .arg(std::process::id().to_string())
        .args(command)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|_| SandboxError)?;
    payload
        .stdin
        .take()
        .ok_or(SandboxError)?
        .write_all(&[RELEASE_BYTE])
        .map_err(|_| SandboxError)?;
    control.set_nonblocking(true).map_err(|_| SandboxError)?;
    let payload_pid = Pid::from_raw(i32::try_from(payload.id()).map_err(|_| SandboxError)?);
    let release_reported = report(&mut control, Frame::Released {}).is_ok();
    let mut payload_reported = false;
    let mut deadline = None;
    if !release_reported {
        begin_stop(&mut deadline, grace)?;
    }
    let mut control_open = true;
    loop {
        // This is the sole reaper: no other task may reap a PID before its scope signal.
        loop {
            match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) => break,
                Ok(status) => {
                    let result = match status {
                        WaitStatus::Exited(pid, code) if pid == payload_pid => {
                            Some(CommandPayloadExit::Code { code })
                        }
                        WaitStatus::Signaled(pid, signal, _) if pid == payload_pid => {
                            Some(CommandPayloadExit::Signal {
                                signal: signal as i32,
                            })
                        }
                        _ => None,
                    };
                    if let Some(result) = result {
                        if payload_reported {
                            return Err(SandboxError);
                        }
                        payload_reported = true;
                        // A lost report stays unobserved at the host; it never fabricates a result.
                        let _ = report(&mut control, Frame::Payload { status: result });
                        begin_stop(&mut deadline, grace)?;
                    }
                }
                Err(Errno::ECHILD) if payload_reported => return Ok(()),
                Err(Errno::EINTR) => continue,
                Err(_) => return Err(SandboxError),
            }
        }
        let timeout = match deadline {
            Some(deadline) => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    // Returning exits PID2. Bwrap's existing parent-death chain forces
                    // namespace init; the host still awaits its original pidfd closure.
                    return Ok(());
                };
                PollTimeout::try_from(remaining).map_err(|_| SandboxError)?
            }
            None => PollTimeout::NONE,
        };
        let mut events = [
            PollFd::new(signals.as_fd(), PollFlags::POLLIN),
            PollFd::new(
                control.as_fd(),
                if control_open {
                    PollFlags::POLLIN
                } else {
                    PollFlags::empty()
                },
            ),
        ];
        match poll(
            if control_open {
                &mut events[..]
            } else {
                &mut events[..1]
            },
            timeout,
        ) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(_) => return Err(SandboxError),
        }
        if events[0]
            .revents()
            .is_some_and(|flags| flags.contains(PollFlags::POLLIN))
        {
            while signals.read_signal().map_err(|_| SandboxError)?.is_some() {}
        }
        if control_open && events[1].revents().is_some_and(|flags| !flags.is_empty()) {
            match control.read(&mut release) {
                Ok(1) if release[0] == STOP_BYTE => begin_stop(&mut deadline, grace)?,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                _ => {
                    control_open = false;
                    begin_stop(&mut deadline, grace)?;
                }
            }
        }
    }
}

pub(super) fn unblock_payload_signals() -> Result<(), SandboxError> {
    let mut signals = SigSet::empty();
    signals.add(Signal::SIGCHLD);
    signals.thread_unblock().map_err(|_| SandboxError)
}
