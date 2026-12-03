//! Retained native Mac command owner with explicitly best-effort descendant cleanup.
use super::{Chunk, Execution, ReleaseHandle, capture};
use crate::{
    process::{self, Identity, tracker::Tracker},
    sandbox::{CommandObservation, Frame, PendingLaunch, RELEASE, STOP, message},
};
use ironloom_core::{
    CommandCleanupReceipt, CommandExecutionFacts, CommandPayloadExit, CommandProcessIdentity,
    CommandScopeError, CommandStopCause, CommandStopTrigger, CommandStreamError,
    CommandStreamState, Counter,
};
use nix::sys::signal::Signal;
use std::{future::pending, os::unix::process::ExitStatusExt, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    process::Child,
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use tracing::{Instrument, instrument::WithSubscriber};

const DRAIN_GRACE: Duration = Duration::from_secs(2);
type Drain = JoinHandle<Result<(), CommandStreamError>>;
struct Owner {
    child: Child,
    root: Option<Identity>,
    payload: Option<Identity>,
    tracker: Option<Tracker>,
    control: Option<tokio::net::UnixStream>,
    requested: bool,
    grace: Duration,
    bytes: Vec<u8>,
}
struct Signals {
    facts: watch::Sender<CommandExecutionFacts>,
    stops: watch::Receiver<Option<CommandStopCause>>,
    releases: mpsc::Receiver<oneshot::Sender<bool>>,
}
/// Starts the original blocked owner; display or caller loss does not cancel its work.
/// Its receipt describes known-process best-effort cleanup, never complete scope closure.
pub fn monitor(
    child: Child,
    original: Identity,
    observation: CommandObservation,
    lifetime: Duration,
    sink: mpsc::Sender<Chunk>,
) -> Execution {
    let valid = child.id() == Some(original.pid) && observation.tracker.contains(&original);
    start(
        Owner {
            child,
            root: valid.then_some(original),
            payload: observation.payload,
            tracker: Some(observation.tracker),
            control: Some(observation.control),
            requested: true,
            grace: observation.stop_grace,
            bytes: observation.status_bytes,
        },
        lifetime,
        sink,
        None,
        true,
    )
}
pub(crate) fn abort(
    mut launch: PendingLaunch,
    original: Option<Identity>,
    cause: CommandStopCause,
) -> Execution {
    let root = launch.original.take().or(original).or_else(|| {
        launch
            .child
            .id()
            .and_then(|pid| process::identity(pid).ok())
    });
    let (sink, _viewer) = super::channel();
    start(
        Owner {
            child: launch.child,
            root,
            payload: launch.payload,
            tracker: launch.tracker,
            control: launch.control,
            requested: launch.request_started,
            grace: launch.stop_grace,
            bytes: Vec::new(),
        },
        Duration::ZERO,
        sink,
        Some(cause),
        false,
    )
}
fn start(
    owner: Owner,
    lifetime: Duration,
    sink: mpsc::Sender<Chunk>,
    cause: Option<CommandStopCause>,
    releasable: bool,
) -> Execution {
    let (facts, latest) = watch::channel(CommandExecutionFacts::empty());
    let (stop, stops) = watch::channel(cause);
    let (release, releases) = mpsc::channel(1);
    let finished = tokio::spawn(
        owned(
            owner,
            lifetime,
            sink,
            Signals {
                facts,
                stops,
                releases,
            },
        )
        .in_current_span()
        .with_current_subscriber(),
    );
    Execution {
        facts: latest,
        finished,
        stop,
        release: ReleaseHandle {
            request: releasable.then_some(release),
        },
    }
}
fn record_error(facts: &watch::Sender<CommandExecutionFacts>, error: CommandScopeError) {
    facts.send_modify(|latest| {
        if !latest.scope_errors.contains(&error) {
            latest.scope_errors.push(error);
        }
    });
}
fn stop(facts: &watch::Sender<CommandExecutionFacts>, cause: CommandStopCause) {
    facts.send_modify(|latest| {
        if latest.physical_stop.is_none() {
            latest.physical_stop = Some(CommandStopTrigger {
                cause,
                order: Counter::new(1),
            });
        }
    });
}
fn native(identity: &Identity) -> CommandProcessIdentity {
    CommandProcessIdentity::Mac {
        boot: identity.boot.clone(),
        pid: identity.pid,
        birth_absolute: identity.start,
    }
}
async fn drain_join(
    task: Option<Drain>,
    stderr: bool,
    facts: &watch::Sender<CommandExecutionFacts>,
) {
    let result = match task {
        Some(mut task) => match tokio::time::timeout(DRAIN_GRACE, &mut task).await {
            Ok(Ok(Ok(()))) => CommandStreamState::Complete,
            Ok(Ok(Err(error))) => CommandStreamState::Failed { error },
            Ok(Err(_)) => CommandStreamState::Failed {
                error: CommandStreamError::Join,
            },
            Err(_) => {
                task.abort();
                let _ = task.await;
                CommandStreamState::Failed {
                    error: CommandStreamError::Deadline,
                }
            }
        },
        None => CommandStreamState::Failed {
            error: CommandStreamError::Read,
        },
    };
    facts.send_modify(|latest| {
        let stream = if stderr {
            &mut latest.stderr
        } else {
            &mut latest.stdout
        };
        stream.state = result;
    });
}
async fn frame(
    control: &mut Option<tokio::net::UnixStream>,
    bytes: &mut Vec<u8>,
) -> Result<Frame, crate::sandbox::SandboxError> {
    message(control.as_mut().ok_or(crate::sandbox::SandboxError)?, bytes).await
}
async fn event(tracker: &mut Option<Tracker>) -> Result<(), crate::sandbox::SandboxError> {
    match tracker {
        Some(tracker) => tracker.next().await,
        None => pending().await,
    }
}
async fn until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => pending().await,
    }
}
async fn owned(
    mut owner: Owner,
    lifetime: Duration,
    sink: mpsc::Sender<Chunk>,
    signals: Signals,
) -> CommandExecutionFacts {
    let Signals {
        facts,
        mut stops,
        mut releases,
    } = signals;
    if let Some(cause) = *stops.borrow() {
        stop(&facts, cause);
    }
    if owner.root.is_none() && owner.requested {
        record_error(&facts, CommandScopeError::Observation);
        stop(&facts, CommandStopCause::ControlFailure);
    }
    let mut out = owner
        .child
        .stdout
        .take()
        .map(|pipe| tokio::spawn(capture::drain(pipe, false, sink.clone(), facts.clone())));
    let mut err = owner
        .child
        .stderr
        .take()
        .map(|pipe| tokio::spawn(capture::drain(pipe, true, sink, facts.clone())));
    if out.is_none() || err.is_none() {
        stop(&facts, CommandStopCause::OutputFailure);
    }
    if !owner.requested {
        // No request byte was attempted; the sole retained Child is still trusted and blocked.
        let _ = owner.child.start_kill();
        match owner.child.wait().await {
            Ok(_) => {
                facts.send_modify(|latest| {
                    latest.closure = Some(CommandCleanupReceipt::ScopeNotCreated {
                        helper: owner.root.as_ref().map(native),
                    })
                });
            }
            Err(_) => record_error(&facts, CommandScopeError::Termination),
        }
        drain_join(out, false, &facts).await;
        drain_join(err, true, &facts).await;
        return facts.borrow().clone();
    }
    let mut released = false;
    let mut release_requested = false;
    let mut answer: Option<oneshot::Sender<bool>> = None;
    let mut execution_deadline = None;
    let mut force_at = None;
    let mut stop_sent = false;
    let mut control_done = false;
    let mut tracker_failed = owner.tracker.is_none();
    let mut forced = false;
    let mut reaped = false;
    let mut stops_open = true;
    let mut releases_open = true;
    loop {
        if let Some(cause) = *stops.borrow() {
            stop(&facts, cause);
        }
        let stopping = facts.borrow().physical_stop.is_some() || facts.borrow().payload.is_some();
        if stopping && !stop_sent {
            stop_sent = true;
            force_at = Some(tokio::time::Instant::now() + owner.grace);
            // Arm escalation first. The original unreaped anchor reserves this group identity.
            if let Some(root) = &owner.root {
                if process::signal_group(&owner.child, root, Signal::SIGTERM).is_err() {
                    record_error(&facts, CommandScopeError::Termination);
                }
            } else {
                record_error(&facts, CommandScopeError::Observation);
            }
            if facts.borrow().payload.is_none()
                && let Some(control) = owner.control.as_mut()
            {
                tokio::select! {
                    result = control.write_all(&[STOP]) => if result.is_err() { record_error(&facts, CommandScopeError::Control); },
                    _ = until(force_at) => {},
                }
            }
        }
        if reaped && owner.tracker.as_ref().is_some_and(Tracker::is_empty) {
            break;
        }
        tokio::select! {
            result = event(&mut owner.tracker), if !tracker_failed => {
                if result.is_err() { tracker_failed = true; record_error(&facts, CommandScopeError::Observation); stop(&facts, CommandStopCause::ControlFailure); }
            }
            result = frame(&mut owner.control, &mut owner.bytes), if !control_done => {
                match result {
                    Ok(Frame::Released) if release_requested && !released => {
                        released = true;
                        execution_deadline = Some(tokio::time::Instant::now() + lifetime);
                        if let Some(answer) = answer.take() { let _ = answer.send(true); }
                        owner.bytes.clear();
                    }
                    Ok(Frame::Payload { status }) if released && facts.borrow().payload.is_none() => {
                        let status = std::process::ExitStatus::from_raw(status);
                        let payload = status.code().map(|code| CommandPayloadExit::Code { code }).or_else(|| status.signal().map(|signal| CommandPayloadExit::Signal { signal }));
                        facts.send_modify(|latest| latest.payload = payload);
                        owner.bytes.clear();
                    }
                    _ => {
                        control_done = true;
                        if !stop_sent && facts.borrow().payload.is_none() { record_error(&facts, CommandScopeError::Control); stop(&facts, CommandStopCause::ControlFailure); }
                    }
                }
            }
            request = releases.recv(), if releases_open => {
                match request {
                    Some(reply) if !release_requested && facts.borrow().physical_stop.is_none() && stops.borrow().is_none() => {
                        release_requested = true;
                        answer = Some(reply);
                        if let Some(control) = owner.control.as_mut() {
                            tokio::select! {
                                biased;
                                _ = stops.changed() => stop(&facts, stops.borrow().unwrap_or(CommandStopCause::ControlFailure)),
                                result = control.write_all(&[RELEASE]) => if result.is_err() { record_error(&facts, CommandScopeError::Control); stop(&facts, CommandStopCause::ControlFailure); },
                            }
                        } else { stop(&facts, CommandStopCause::ControlFailure); }
                    }
                    Some(reply) => { let _ = reply.send(false); },
                    None => { releases_open = false; if !release_requested { stop(&facts, CommandStopCause::ControlFailure); } },
                }
            }
            changed = stops.changed(), if stops_open => { if changed.is_err() { stops_open = false; } }
            _ = until(execution_deadline), if execution_deadline.is_some() && facts.borrow().payload.is_none() => { execution_deadline = None; stop(&facts, CommandStopCause::Timeout); }
            _ = until(force_at), if force_at.is_some() && !forced => {
                forced = true;
                if let Some(root) = &owner.root && process::signal_group(&owner.child, root, Signal::SIGKILL).is_err() { record_error(&facts, CommandScopeError::Termination); }
                // Child-owned fallback never signals a discovered unpinned PID.
                let _ = owner.child.start_kill();
                match owner.child.wait().await { Ok(_) => reaped = true, Err(_) => record_error(&facts, CommandScopeError::Termination) }
                owner.control.take();
                control_done = true;
                if let (Some(root), Some(tracker)) = (&owner.root, &owner.tracker) {
                    match tracker.has_escaped(root.pid) {
                        Ok(true) => record_error(&facts, CommandScopeError::Termination),
                        Err(_) => { record_error(&facts, CommandScopeError::Observation); tracker_failed = true; },
                        Ok(false) => {},
                    }
                }
                // Pipe deadlines settle collection independently, even if a known
                // escaped process is still awaiting its actual exit event.
                drain_join(out.take(), false, &facts).await;
                drain_join(err.take(), true, &facts).await;
                if tracker_failed { break; }
                // Exit events may already be queued; known-process closure is
                // awaited independently rather than inferred from the grace deadline.
            }
        }
    }
    if let Some(answer) = answer {
        let _ = answer.send(false);
    }
    if let Some(tracker) = owner.tracker.as_mut()
        && tracker.close().await.is_err()
    {
        record_error(&facts, CommandScopeError::Observation);
        tracker_failed = true;
    }
    if out.is_some() {
        drain_join(out, false, &facts).await;
    }
    if err.is_some() {
        drain_join(err, true, &facts).await;
    }
    if reaped
        && !tracker_failed
        && owner.tracker.as_ref().is_some_and(Tracker::is_empty)
        && let Some(helper) = owner.root.as_ref().map(native)
    {
        facts.send_modify(|latest| {
            latest.closure = Some(CommandCleanupReceipt::MacBestEffortObserved {
                helper,
                payload: owner.payload.as_ref().map(native),
            })
        });
    }
    facts.borrow().clone()
}
