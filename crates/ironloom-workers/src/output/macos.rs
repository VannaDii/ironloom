//! Retained native Mac command owner with explicitly best-effort descendant cleanup.
use super::{Chunk, Execution, ReleaseHandle, capture};
use crate::{
    process::{
        self, Identity,
        tracker::{CheckFailed, Tracker},
    },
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
    let Some(mut task) = task else {
        return;
    };
    let result = match tokio::time::timeout(DRAIN_GRACE, &mut task).await {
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
async fn joined(
    task: &mut Option<Drain>,
) -> Result<Result<(), CommandStreamError>, tokio::task::JoinError> {
    match task.as_mut() {
        Some(task) => task.await,
        None => pending().await,
    }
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

async fn frame(
    control: &mut Option<tokio::net::UnixStream>,
    bytes: &mut Vec<u8>,
) -> Result<Frame, crate::sandbox::SandboxError> {
    message(control.as_mut().ok_or(crate::sandbox::SandboxError)?, bytes).await
}
async fn event(tracker: &mut Option<Tracker>) -> Result<(), CheckFailed> {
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
    let out = owner.child.stdout.take().map(|pipe| {
        tokio::spawn(capture::drain(
            pipe,
            false,
            sink.clone(),
            signals.facts.clone(),
        ))
    });
    let err = owner
        .child
        .stderr
        .take()
        .map(|pipe| tokio::spawn(capture::drain(pipe, true, sink, signals.facts.clone())));
    run_owner(owner, lifetime, signals, (out, err)).await
}
async fn run_owner(
    mut owner: Owner,
    lifetime: Duration,
    signals: Signals,
    drains: (Option<Drain>, Option<Drain>),
) -> CommandExecutionFacts {
    let Signals {
        facts,
        mut stops,
        mut releases,
    } = signals;
    let (mut out, mut err) = drains;
    if let Some(cause) = *stops.borrow() {
        stop(&facts, cause);
    }
    if owner.root.is_none() && owner.requested {
        record_error(&facts, CommandScopeError::Observation);
        stop(&facts, CommandStopCause::ControlFailure);
    }
    for (missing, stderr) in [(out.is_none(), false), (err.is_none(), true)] {
        if missing {
            stream_done(&facts, stderr, Ok(Err(CommandStreamError::Read)));
            stop(&facts, CommandStopCause::OutputFailure);
        }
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
            result = joined(&mut out) => {
                out.take();
                if stream_done(&facts, false, result) { stop(&facts, CommandStopCause::OutputFailure); }
            }
            result = joined(&mut err) => {
                err.take();
                if stream_done(&facts, true, result) { stop(&facts, CommandStopCause::OutputFailure); }
            }
            result = event(&mut owner.tracker), if owner.tracker.as_ref().is_some_and(|tracker| !tracker.is_empty()) => {
                if let Err(error) = result { error.log(); record_error(&facts, CommandScopeError::Observation); stop(&facts, CommandStopCause::ControlFailure); }
            }
            result = frame(&mut owner.control, &mut owner.bytes), if !control_done => {
                match result {
                    Ok(Frame::Released) if release_requested && !released => {
                        released = true;
                        execution_deadline = Some(tokio::time::Instant::now() + lifetime);
                        if let Some(answer) = answer.take() && answer.send(true).is_err() { stop(&facts, CommandStopCause::ControlFailure); }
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
                        Err(error) => { error.log(); record_error(&facts, CommandScopeError::Observation); },
                        Ok(false) => {},
                    }
                }
                // Pipe deadlines settle collection independently, even if a known
                // escaped process is still awaiting its actual exit event.
                drain_join(out.take(), false, &facts).await;
                drain_join(err.take(), true, &facts).await;
                // Exit events may already be queued; known-process closure is
                // awaited independently rather than inferred from the grace deadline.
            }
        }
    }
    if let Some(answer) = answer {
        let _ = answer.send(false);
    }
    if let Some(tracker) = owner.tracker.as_mut()
        && let Err(error) = tracker.close().await
    {
        error.log();
        record_error(&facts, CommandScopeError::Observation);
    }
    if out.is_some() {
        drain_join(out, false, &facts).await;
    }
    if err.is_some() {
        drain_join(err, true, &facts).await;
    }
    if reaped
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::tracker::tests::captured_log;
    use tokio::io::{AsyncBufReadExt, BufReader};
    const LIMIT: Duration = Duration::from_secs(5);
    const GRACE: Duration = Duration::from_millis(20);
    async fn original() -> (Owner, tokio::net::UnixStream) {
        let mut child = tokio::process::Command::new("/usr/bin/perl")
            .args(["-MPOSIX=setsid", "-e", "setsid()==$$ or die; $SIG{TERM}='IGNORE'; $|=1; print qq(ready\\n); read(STDIN,my $gate,1);"])
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .await
            .unwrap();
        assert_eq!(line, "ready\n");
        let root = process::identity(child.id().unwrap()).unwrap();
        let tracker = Tracker::new(std::slice::from_ref(&root)).unwrap();
        let (control, peer) = tokio::net::UnixStream::pair().unwrap();
        (
            Owner {
                child,
                root: Some(root),
                payload: None,
                tracker: Some(tracker),
                control: Some(control),
                requested: true,
                grace: GRACE,
                bytes: Vec::new(),
            },
            peer,
        )
    }
    type TestSignals = (
        Signals,
        watch::Receiver<CommandExecutionFacts>,
        watch::Sender<Option<CommandStopCause>>,
        mpsc::Sender<oneshot::Sender<bool>>,
    );
    fn signals(initial: CommandExecutionFacts) -> TestSignals {
        let (facts, latest) = watch::channel(initial);
        let (stop, stops) = watch::channel(None);
        let (release, releases) = mpsc::channel(1);
        (
            Signals {
                facts,
                stops,
                releases,
            },
            latest,
            stop,
            release,
        )
    }
    async fn observe(
        latest: &mut watch::Receiver<CommandExecutionFacts>,
        predicate: impl Fn(&CommandExecutionFacts) -> bool,
    ) {
        tokio::time::timeout(LIMIT, async {
            loop {
                if predicate(&latest.borrow()) {
                    break;
                }
                latest.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn original_owner_stops_on_collector_failure_but_not_successful_eof() {
        for failure in [false, true] {
            let (owner, _peer) = original().await;
            let mut initial = CommandExecutionFacts::empty();
            initial.stdout.captured = b"prefix".to_vec();
            initial.stdout.total_bytes = Counter::new(6);
            let (signals, mut latest, stop, _release) = signals(initial);
            let out = tokio::spawn(async move {
                if failure {
                    Err(CommandStreamError::Read)
                } else {
                    Ok(())
                }
            });
            let err = tokio::spawn(async { Ok(()) });
            let finished = tokio::spawn(run_owner(owner, LIMIT, signals, (Some(out), Some(err))));
            observe(&mut latest, |facts| {
                facts.stdout.state != CommandStreamState::Pending
            })
            .await;
            if failure {
                observe(&mut latest, |facts| facts.physical_stop.is_some()).await;
                assert_eq!(
                    latest.borrow().physical_stop.as_ref().unwrap().cause,
                    CommandStopCause::OutputFailure
                );
            } else {
                assert_eq!(latest.borrow().physical_stop, None);
                assert!(
                    !finished.is_finished(),
                    "EOF alone does not stop an active original"
                );
                stop.send(Some(CommandStopCause::Cancellation)).unwrap();
            }
            let facts = tokio::time::timeout(LIMIT, finished)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(facts.stdout.captured, b"prefix");
            assert_eq!(
                facts.stdout.state,
                if failure {
                    CommandStreamState::Failed {
                        error: CommandStreamError::Read,
                    }
                } else {
                    CommandStreamState::Complete
                }
            );
            assert_eq!(
                facts.payload, None,
                "helper status never supplies payload exit"
            );
        }
    }
    #[tokio::test]
    async fn lost_original_release_reply_stops_without_resending() {
        use tokio::io::AsyncReadExt;
        let (owner, mut peer) = original().await;
        let (signals, mut latest, _stop, release) = signals(CommandExecutionFacts::empty());
        let finished = tokio::spawn(run_owner(
            owner,
            LIMIT,
            signals,
            (
                Some(tokio::spawn(async { Ok(()) })),
                Some(tokio::spawn(async { Ok(()) })),
            ),
        ));
        let (reply, receiver) = oneshot::channel();
        drop(receiver);
        release.send(reply).await.unwrap();
        assert_eq!(peer.read_u8().await.unwrap(), RELEASE);
        peer.write_all(b"{\"kind\":\"released\"}\n").await.unwrap();
        observe(&mut latest, |facts| facts.physical_stop.is_some()).await;
        assert_eq!(
            latest.borrow().physical_stop.as_ref().unwrap().cause,
            CommandStopCause::ControlFailure
        );
        let facts = tokio::time::timeout(LIMIT, finished)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(facts.payload, None);
    }
    /// Known gap: a process that leaves the group is missed when its parent exits before tracking.
    /// Nothing stops it. The log can say so only while the kernel still lists that parent.
    #[tokio::test]
    async fn stop_reaches_an_untracked_grandchild_only_inside_the_process_group() {
        let script = r#"use POSIX qw(setsid); my($detach,$collect)=@ARGV; setsid()==$$ or die;
$SIG{TERM}='IGNORE'; $|=1; alarm 30; read(STDIN,my $b,1)==1 or die; pipe(my $r,my $w) or die;
my $child=fork(); defined($child) or die;
if(!$child){ close $w; my $pid=fork(); defined($pid) or die;
  if(!$pid){ close $r; if($detach){ setsid()==$$ or die; } print getppid()." $$\n"; sleep 30; exit 0; }
  read($r,$b,1); exit 7; }
close $r; read(STDIN,$b,1)==1 or die; close $w;
if($collect){ waitpid($child,0)==$child or die; } print "ready\n"; read(STDIN,$b,1);"#;
        for (detached, collected) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = format!("detached {detached}, collected {collected}");
            let mut child = tokio::process::Command::new("/usr/bin/perl")
                .args(["-e", script])
                .args([detached, collected].map(|on| if on { "1" } else { "0" }))
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let root = process::identity(child.id().unwrap()).unwrap();
            let tracker = Tracker::new(std::slice::from_ref(&root)).unwrap();
            child.stdin.as_mut().unwrap().write_all(b"s").await.unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
            let line = output.next_line().await.unwrap().unwrap();
            let (parent, grandchild) = line.split_once(' ').unwrap();
            let parent = process::identity(parent.parse().unwrap()).unwrap();
            let grandchild = process::identity(grandchild.parse().unwrap()).unwrap();
            let parent_exit = process::ExitObservation::new(&parent).unwrap();
            let grandchild_exit = process::ExitObservation::new(&grandchild).unwrap();
            child.stdin.as_mut().unwrap().write_all(b"x").await.unwrap();
            tokio::task::spawn_blocking(move || parent_exit.wait_blocking(Some(LIMIT)))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(output.next_line().await.unwrap().unwrap(), "ready");

            let (control, _peer) = tokio::net::UnixStream::pair().unwrap();
            let owner = Owner {
                child,
                root: Some(root.clone()),
                payload: None,
                tracker: Some(tracker),
                control: Some(control),
                requested: true,
                grace: GRACE,
                bytes: Vec::new(),
            };
            let (signals, _latest, stop, _release) = signals(CommandExecutionFacts::empty());
            let (log, mut lines) = captured_log();
            let finished = tokio::spawn(
                run_owner(
                    owner,
                    LIMIT,
                    signals,
                    (
                        Some(tokio::spawn(async { Ok(()) })),
                        Some(tokio::spawn(async { Ok(()) })),
                    ),
                )
                .with_subscriber(log),
            );
            if !collected {
                let line = tokio::time::timeout(LIMIT, lines.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    line.contains(
                        "exited before it could be tracked; a process it started may still run"
                    ) && line.contains(&format!("child_pid={}", parent.pid)),
                    "{case}: {line}"
                );
            }
            stop.send(Some(CommandStopCause::Cancellation)).unwrap();
            let facts = tokio::time::timeout(LIMIT, finished)
                .await
                .unwrap()
                .unwrap();
            let mut expected = CommandExecutionFacts::empty();
            expected.stdout.state = CommandStreamState::Complete;
            expected.stderr.state = CommandStreamState::Complete;
            expected.physical_stop = Some(CommandStopTrigger {
                cause: CommandStopCause::Cancellation,
                order: Counter::new(1),
            });
            expected.closure = Some(CommandCleanupReceipt::MacBestEffortObserved {
                helper: native(&root),
                payload: None,
            });
            assert_eq!(facts, expected, "{case}");
            assert!(lines.try_recv().is_err(), "{case}: nothing else is logged");
            if detached {
                assert_eq!(
                    process::identity(grandchild.pid).unwrap(),
                    grandchild,
                    "{case}: nothing stops a process that left the group"
                );
                nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(i32::try_from(grandchild.pid).unwrap()),
                    Signal::SIGKILL,
                )
                .unwrap();
            }
            tokio::task::spawn_blocking(move || grandchild_exit.wait_blocking(Some(LIMIT)))
                .await
                .unwrap()
                .unwrap_or_else(|_| panic!("{case}: the grandchild must be gone"));
        }
    }
    #[tokio::test]
    async fn discovery_failure_retains_a_known_detached_child_until_actual_exit() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("detached");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        let script = r#"use POSIX qw(setsid); setsid()==$$ or die; $SIG{TERM}='IGNORE'; $|=1; alarm 15;
read(STDIN,my $start,1)==1 or die; my $pid=fork(); defined($pid) or die;
if(!$pid){ alarm 15; setsid()==$$ or die; print "$$\n"; open(my $gate,'<',$ARGV[0]) or die; <$gate>; exit 0; }
read(STDIN,$start,1);"#;
        let mut child = tokio::process::Command::new("/usr/bin/perl")
            .args(["-e", script, fifo.to_str().unwrap()])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let root = process::identity(child.id().unwrap()).unwrap();
        let mut tracker = Tracker::new(std::slice::from_ref(&root)).unwrap();
        child.stdin.as_mut().unwrap().write_all(b"s").await.unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .await
            .unwrap();
        let pid: u32 = line.trim().parse().unwrap();
        tracker
            .observe(process::child_identity(pid, &root).unwrap())
            .unwrap();
        let root_exit = process::ExitObservation::new(&root).unwrap();
        tracker.fail_next_discovery();
        let (control, _peer) = tokio::net::UnixStream::pair().unwrap();
        let owner = Owner {
            child,
            root: Some(root),
            payload: None,
            tracker: Some(tracker),
            control: Some(control),
            requested: true,
            grace: GRACE,
            bytes: Vec::new(),
        };
        let (signals, mut latest, _stop, _release) = signals(CommandExecutionFacts::empty());
        let (log, mut lines) = captured_log();
        let finished = tokio::spawn(
            run_owner(
                owner,
                LIMIT,
                signals,
                (
                    Some(tokio::spawn(async { Ok(()) })),
                    Some(tokio::spawn(async { Ok(()) })),
                ),
            )
            .with_subscriber(log),
        );
        observe(&mut latest, |facts| {
            facts.scope_errors.contains(&CommandScopeError::Observation)
        })
        .await;
        let line = lines.try_recv().unwrap();
        assert!(
            line.contains("injected test failure") && line.contains("errno=5"),
            "the log names the failed check and the kernel's answer: {line}"
        );
        tokio::time::timeout(
            LIMIT,
            tokio::task::spawn_blocking(move || root_exit.wait_blocking(Some(LIMIT))),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(
            !finished.is_finished(),
            "a surviving original owner must retain the known escaped process"
        );
        assert!(process::identity(pid).is_ok());
        let writer = tokio::task::spawn_blocking(move || {
            // The child waits for a line. macOS can lose the end-of-stream signal of a named pipe.
            std::fs::write(fifo, "\n").unwrap();
        });
        tokio::time::timeout(LIMIT, writer).await.unwrap().unwrap();
        let facts = tokio::time::timeout(LIMIT, finished)
            .await
            .unwrap()
            .unwrap();
        assert!(facts.scope_errors.contains(&CommandScopeError::Observation));
        assert!(
            matches!(
                facts.closure,
                Some(CommandCleanupReceipt::MacBestEffortObserved { .. })
            ),
            "actual known exits permit limited cleanup independently of the retained operation error"
        );
    }
}
