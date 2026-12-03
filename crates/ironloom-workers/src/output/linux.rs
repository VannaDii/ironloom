//! Same-owner Linux control, original cgroup emptiness and independent collection facts.
use super::{Chunk, Execution, ReleaseHandle, capture};
use crate::{
    process::Identity,
    sandbox::{
        CommandObservation, CommandScope, PendingLaunch,
        command::{Frame, STOP_BYTE},
    },
};
use ironloom_core::{
    CommandCleanupReceipt, CommandExecutionFacts, CommandScopeError, CommandStopCause,
    CommandStopTrigger, CommandStreamError, CommandStreamState, Counter,
};
use std::{future::pending, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    process::Child,
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use tracing::{Instrument, instrument::WithSubscriber};

const DRAIN_GRACE: Duration = Duration::from_secs(2);
type Drain = JoinHandle<Result<(), CommandStreamError>>;

struct Signals {
    cancel: watch::Receiver<Option<CommandStopCause>>,
    releases: mpsc::Receiver<oneshot::Sender<bool>>,
    facts: watch::Sender<CommandExecutionFacts>,
}

fn error(facts: &watch::Sender<CommandExecutionFacts>, error: CommandScopeError) {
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
fn stream_done(
    facts: &watch::Sender<CommandExecutionFacts>,
    stderr: bool,
    result: Result<Result<(), CommandStreamError>, tokio::task::JoinError>,
) -> bool {
    let state = match result {
        Ok(Ok(())) => CommandStreamState::Complete,
        Ok(Err(error)) => CommandStreamState::Failed { error },
        Err(_) => CommandStreamState::Failed {
            error: CommandStreamError::Join,
        },
    };
    let failed = state != CommandStreamState::Complete;
    facts.send_modify(|latest| {
        let stream = if stderr {
            &mut latest.stderr
        } else {
            &mut latest.stdout
        };
        stream.state = state;
    });
    failed
}
async fn joined(
    task: &mut Option<Drain>,
) -> Result<Result<(), CommandStreamError>, tokio::task::JoinError> {
    match task.as_mut() {
        Some(task) => task.await,
        None => pending().await,
    }
}
async fn finish_stream(
    task: Option<Drain>,
    stderr: bool,
    facts: &watch::Sender<CommandExecutionFacts>,
) {
    let Some(mut task) = task else {
        return;
    };
    match tokio::time::timeout(DRAIN_GRACE, &mut task).await {
        Ok(result) => {
            stream_done(facts, stderr, result);
        }
        Err(_) => {
            task.abort();
            let _ = task.await;
            facts.send_modify(|latest| {
                let stream = if stderr {
                    &mut latest.stderr
                } else {
                    &mut latest.stdout
                };
                stream.state = CommandStreamState::Failed {
                    error: CommandStreamError::Deadline,
                };
            });
        }
    }
}
/// Starts the retained original owner before returning its cumulative facts and final join.
/// The execution deadline requests termination; only the original cgroup observation confirms empty.
/// Display/caller loss never aborts original control, collection or closure work.
pub fn monitor(
    child: Child,
    original: Identity,
    observation: CommandObservation,
    lifetime: Duration,
    sink: mpsc::Sender<Chunk>,
) -> Execution {
    let (facts, latest) = watch::channel(CommandExecutionFacts::empty());
    let (stop, cancel) = watch::channel(None);
    let (release, requests) = mpsc::channel(1);
    let finished = tokio::spawn(
        owned(
            child,
            original,
            observation,
            lifetime,
            sink,
            Signals {
                cancel,
                releases: requests,
                facts,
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
            request: Some(release),
        },
    }
}
async fn owned(
    mut child: Child,
    original: Identity,
    observation: CommandObservation,
    lifetime: Duration,
    sink: mpsc::Sender<Chunk>,
    signals: Signals,
) -> CommandExecutionFacts {
    let Signals {
        mut cancel,
        mut releases,
        facts,
    } = signals;
    let CommandObservation {
        namespace: _namespace,
        mut scope,
        mut control,
        stop_grace,
        mut completion,
    } = observation;
    let mut out = child
        .stdout
        .take()
        .map(|pipe| tokio::spawn(capture::drain(pipe, false, sink.clone(), facts.clone())));
    let mut err = child
        .stderr
        .take()
        .map(|pipe| tokio::spawn(capture::drain(pipe, true, sink.clone(), facts.clone())));
    for (missing, stderr) in [(out.is_none(), false), (err.is_none(), true)] {
        if missing {
            facts.send_modify(|latest| {
                let stream = if stderr {
                    &mut latest.stderr
                } else {
                    &mut latest.stdout
                };
                stream.state = CommandStreamState::Failed {
                    error: CommandStreamError::Read,
                };
            });
            stop(&facts, CommandStopCause::OutputFailure);
        }
    }
    if child.id() != Some(original.pid) {
        error(&facts, CommandScopeError::Control);
        stop(&facts, CommandStopCause::ControlFailure);
    }
    let mut deadline = None;
    let mut release_requested = false;
    let mut released = false;
    let mut release_answer: Option<oneshot::Sender<bool>> = None;
    let mut requests_open = true;
    scope.close_enrollment();
    let mut empty = match scope.observation() {
        Ok(empty) => Some(empty),
        Err(_) => {
            error(&facts, CommandScopeError::Observation);
            stop(&facts, CommandStopCause::ControlFailure);
            None
        }
    };
    let closed = async {
        match empty.as_mut() {
            Some(empty) => empty.wait_empty().await,
            None => pending().await,
        }
    };
    tokio::pin!(closed);
    let mut observed_error = false;
    let mut control_done = false;
    let mut outer_done = false;
    let mut outer_joined = false;
    let mut force_at = None;
    let mut forced = false;
    let mut stop_sent = false;
    let mut cancel_open = true;
    loop {
        if let Some(cause) = *cancel.borrow() {
            stop(&facts, cause);
        }
        let stopping = facts.borrow().physical_stop.is_some() || facts.borrow().payload.is_some();
        if stopping && force_at.is_none() {
            force_at = Some(tokio::time::Instant::now() + stop_grace);
        }
        if stopping && !stop_sent && facts.borrow().payload.is_none() {
            // A reported payload exit already starts descendant TERM/grace in the same trusted
            // supervisor. It may have reaped every child and closed control; do not send a
            // redundant STOP. The host grace/force and exact namespace wait remain independent.
            // Arm escalation BEFORE the control write: no acknowledgement can delay force.
            stop_sent = true;
            tokio::select! {
                result = control.write_all(&[STOP_BYTE]) => {
                    if result.is_err() { error(&facts, CommandScopeError::Control); }
                }
                _ = tokio::time::sleep_until(force_at.unwrap()) => {
                    forced = true;
                    if scope.force().is_err() { error(&facts, CommandScopeError::Termination); }
                }
            }
        }
        let execution_active = {
            let latest = facts.borrow();
            latest.payload.is_none() && latest.physical_stop.is_none()
        };
        tokio::select! {
            result = &mut closed, if !observed_error => {
                match result {
                    Ok(()) => break,
                    Err(_) => {
                        observed_error = true;
                        error(&facts, CommandScopeError::Observation);
                        stop(&facts, CommandStopCause::ControlFailure);
                    }
                }
            }
            result = CommandObservation::frame(&mut control, &mut completion), if !control_done => {
                match result {
                    Ok(Some(Frame::Released {})) if release_requested && !released => {
                        released = true;
                        deadline = Some(tokio::time::Instant::now() + lifetime);
                        if let Some(answer) = release_answer.take() && answer.send(true).is_err() {
                            stop(&facts, CommandStopCause::ControlFailure);
                        }
                    }
                    Ok(Some(Frame::Payload { status })) if release_requested && facts.borrow().payload.is_none() => {
                        facts.send_modify(|latest| latest.payload = Some(status));
                    }
                    Ok(None) => {
                        control_done = true;
                        if !stop_sent && facts.borrow().payload.is_none() {
                            error(&facts, CommandScopeError::Control);
                            stop(&facts, CommandStopCause::ControlFailure);
                        }
                    }
                    Ok(Some(_)) => {
                        control_done = true;
                        error(&facts, CommandScopeError::Control);
                        stop(&facts, CommandStopCause::ControlFailure);
                    }
                    Err(_) => {
                        control_done = true;
                        error(&facts, CommandScopeError::Control);
                        stop(&facts, CommandStopCause::ControlFailure);
                    }
                }
            }
            request = releases.recv(), if requests_open => {
                match request {
                    Some(answer) if !release_requested && facts.borrow().physical_stop.is_none() && cancel.borrow().is_none() => {
                        release_requested = true;
                        release_answer = Some(answer);
                        // Stop readiness is checked before the first external write poll.
                        tokio::select! {
                            biased;
                            _ = cancel.changed() => { stop(&facts, cancel.borrow().unwrap_or(CommandStopCause::ControlFailure)); }
                            result = control.write_all(b"r") => {
                                if result.is_err() {
                                    error(&facts, CommandScopeError::Control);
                                    stop(&facts, CommandStopCause::ControlFailure);
                                }
                            }
                        }
                    }
                    Some(answer) => { let _ = answer.send(false); }
                    None => {
                        requests_open = false;
                        if !release_requested { stop(&facts, CommandStopCause::ControlFailure); }
                    }
                }
            }
            _ = async { match release_answer.as_mut() { Some(answer) => answer.closed().await, None => pending().await } } => {
                release_answer = None;
                stop(&facts, CommandStopCause::ControlFailure);
            }
            result = child.wait(), if !outer_done => {
                outer_done = true;
                outer_joined = result.is_ok();
                if result.is_err() { error(&facts, CommandScopeError::Control); }
                // Outer status is NEVER a payload result. Drain the private final frame below.
            }
            _ = async { match deadline { Some(at) => tokio::time::sleep_until(at).await, None => pending().await } }, if execution_active => {
                stop(&facts, CommandStopCause::Timeout);
            }
            changed = cancel.changed(), if cancel_open => {
                if changed.is_err() {
                    cancel_open = false;
                    stop(&facts, CommandStopCause::ControlFailure);
                }
            }
            result = joined(&mut out), if out.is_some() => {
                out = None;
                if stream_done(&facts, false, result) { stop(&facts, CommandStopCause::OutputFailure); }
            }
            result = joined(&mut err), if err.is_some() => {
                err = None;
                if stream_done(&facts, true, result) { stop(&facts, CommandStopCause::OutputFailure); }
            }
            _ = async {
                match force_at { Some(at) => tokio::time::sleep_until(at).await, None => pending().await }
            }, if !forced => {
                forced = true;
                if scope.force().is_err() { error(&facts, CommandScopeError::Termination); }
            }
        }
        // Observation failure does not drop ownership or turn its deadline into closure.
        // The original task retains all handles; stream facts continue independently.
    }
    let joined = outer_joined || (!outer_done && child.wait().await.is_ok());
    if !joined {
        error(&facts, CommandScopeError::Control);
    }
    while !control_done {
        match CommandObservation::frame(&mut control, &mut completion).await {
            Ok(Some(Frame::Released {})) if release_requested && !released => {
                released = true;
                if let Some(answer) = release_answer.take() {
                    let _ = answer.send(true);
                }
            }
            Ok(Some(Frame::Payload { status }))
                if release_requested && facts.borrow().payload.is_none() =>
            {
                facts.send_modify(|latest| latest.payload = Some(status));
            }
            Ok(None) => {
                control_done = true;
            }
            _ => {
                control_done = true;
                error(&facts, CommandScopeError::Control);
            }
        }
    }
    finish_stream(out, false, &facts).await;
    finish_stream(err, true, &facts).await;
    if joined {
        let identity = scope.identity().clone();
        if scope.remove().is_err() {
            error(&facts, CommandScopeError::Control);
        }
        facts.send_modify(|latest| {
            latest.closure = Some(CommandCleanupReceipt::LinuxCgroupEmpty { scope: identity })
        });
    }
    drop(sink);
    facts.borrow().clone()
}

/// Continues the same allocated scope and helper after any preparation or stage failure.
pub(crate) fn abort(
    mut launch: PendingLaunch,
    expected: Option<Identity>,
    cause: CommandStopCause,
) -> Execution {
    let (facts, latest) = watch::channel(CommandExecutionFacts::empty());
    stop(&facts, cause);
    let (stop_sender, _cancel) = watch::channel(Some(cause));
    let finished = tokio::spawn(async move {
        if expected.as_ref().is_some_and(|expected| launch.original_identity()!=Some(expected)) {
            error(&facts,CommandScopeError::Observation);
        }
        let Some(mut scope)=launch.take_scope() else {
            error(&facts,CommandScopeError::Observation);
            return pending().await;
        };
        scope.close_enrollment();
        let grace=launch.stop_grace();
        let complete=launch.request_complete();
        let mut out=launch.child().stdout.take().map(|pipe| {let (sink,_viewer)=super::channel();tokio::spawn(capture::drain(pipe,false,sink,facts.clone()))});
        let mut err=launch.child().stderr.take().map(|pipe| {let (sink,_viewer)=super::channel();tokio::spawn(capture::drain(pipe,true,sink,facts.clone()))});
        let force_at=tokio::time::Instant::now()+grace;
        if complete {
            if let Some(control)=launch.abort_control() {
                tokio::select! {
                    result=control.write_all(&[STOP_BYTE]) => if result.is_err() {error(&facts,CommandScopeError::Control);},
                    _=tokio::time::sleep_until(force_at)=>{},
                }
            }
        } else { launch.close_abort_control(); }
        let mut empty=scope.observation().ok();
        let mut observation_failed=empty.is_none();
        if observation_failed {error(&facts,CommandScopeError::Observation);}
        let closed=async { match empty.as_mut(){Some(empty)=>empty.wait_empty().await,None=>pending().await} };
        tokio::pin!(closed);
        let mut forced=false;
        let mut child_done=false;
        let mut child_joined=false;
        loop {
            tokio::select! {
                result=&mut closed, if !observation_failed => {
                    if result.is_ok() {break;}
                    observation_failed=true;
                    error(&facts,CommandScopeError::Observation);
                },
                result=launch.child().wait(), if !child_done => {
                    child_done=true;
                    child_joined=result.is_ok();
                    if !child_joined {error(&facts,CommandScopeError::Control);}
                },
                result=joined(&mut out), if out.is_some() => {
                    out=None;
                    stream_done(&facts,false,result);
                },
                result=joined(&mut err), if err.is_some() => {
                    err=None;
                    stream_done(&facts,true,result);
                },
                _=tokio::time::sleep_until(force_at), if !forced => {
                    forced=true;
                    if scope.force().is_err(){error(&facts,CommandScopeError::Termination);}
                },
                else => pending::<()>().await,
            }
        }
        let joined=child_joined || (!child_done && launch.child().wait().await.is_ok());
        if !joined {error(&facts,CommandScopeError::Control);}
        launch.close_abort_control();
        finish_stream(out,false,&facts).await;
        finish_stream(err,true,&facts).await;
        if joined {
            let identity=scope.identity().clone();
            if scope.remove().is_err(){error(&facts,CommandScopeError::Control);}
            facts.send_modify(|latest|latest.closure=Some(CommandCleanupReceipt::LinuxCgroupEmpty{scope:identity}));
        }
        facts.borrow().clone()
    }.in_current_span().with_current_subscriber());
    Execution {
        facts: latest,
        finished,
        stop: stop_sender,
        release: ReleaseHandle { request: None },
    }
}
/// Retains cleanup for an allocated original scope when no helper was created.
pub(crate) fn abort_scope(mut scope: CommandScope, cause: CommandStopCause) -> Execution {
    let (facts, latest) = watch::channel(CommandExecutionFacts::empty());
    stop(&facts, cause);
    let (stop_sender, _cancel) = watch::channel(Some(cause));
    let finished = tokio::spawn(
        async move {
            scope.close_enrollment();
            facts.send_modify(|latest| {
                latest.stdout.state = CommandStreamState::Complete;
                latest.stderr.state = CommandStreamState::Complete;
            });
            if scope.force().is_err() {
                error(&facts, CommandScopeError::Termination);
            }
            let mut empty = match scope.observation() {
                Ok(empty) => empty,
                Err(_) => {
                    error(&facts, CommandScopeError::Observation);
                    return pending().await;
                }
            };
            if empty.wait_empty().await.is_err() {
                error(&facts, CommandScopeError::Observation);
                return pending().await;
            }
            let identity = scope.identity().clone();
            if scope.remove().is_err() {
                error(&facts, CommandScopeError::Control);
            }
            facts.send_modify(|latest| {
                latest.stdout.state = CommandStreamState::Complete;
                latest.stderr.state = CommandStreamState::Complete;
                latest.closure = Some(CommandCleanupReceipt::LinuxCgroupEmpty { scope: identity });
            });
            facts.borrow().clone()
        }
        .in_current_span()
        .with_current_subscriber(),
    );
    Execution {
        facts: latest,
        finished,
        stop: stop_sender,
        release: ReleaseHandle { request: None },
    }
}
