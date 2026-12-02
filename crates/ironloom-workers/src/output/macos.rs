//! Retained Mac command output and anchored best-effort cleanup, not namespace proof.
use super::{Capture, Chunk, DRAIN_TIMEOUT, Outcome, drain};
use crate::{
    process::{self, Identity, Snapshot},
    sandbox::{MacObservation, SandboxError},
};
use ironloom_core::CommandCleanupReceipt;
use std::{os::unix::process::ExitStatusExt, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

async fn finish_drain(
    task: &mut JoinHandle<Result<Capture, SandboxError>>,
) -> Result<Capture, SandboxError> {
    match tokio::time::timeout(DRAIN_TIMEOUT, &mut *task).await {
        Ok(result) => result.map_err(|_| SandboxError)?,
        Err(_) => {
            task.abort();
            let _ = task.await;
            Err(SandboxError)
        }
    }
}
/// Owns the same helper, payload observations, private control and output until settlement.
/// Dropping this awaiter does not drop the retained monitor; control loss requests cleanup.
/// Any observation/join/control failure returns uncertainty without a cleanup receipt.
pub async fn monitor(
    child: tokio::process::Child,
    identity: Identity,
    observation: MacObservation,
    lifetime: Duration,
    cancel: watch::Receiver<bool>,
    sink: mpsc::Sender<Chunk>,
) -> Result<Outcome, SandboxError> {
    tokio::spawn(owned(child, identity, observation, lifetime, cancel, sink))
        .await
        .map_err(|_| SandboxError)?
}
async fn owned(
    mut child: tokio::process::Child,
    original: Identity,
    mut observation: MacObservation,
    lifetime: Duration,
    mut cancel: watch::Receiver<bool>,
    sink: mpsc::Sender<Chunk>,
) -> Result<Outcome, SandboxError> {
    if observation.root != original || child.id() != Some(original.pid) {
        return Err(SandboxError);
    }
    let stdout = child.stdout.take().ok_or(SandboxError)?;
    let stderr = child.stderr.take().ok_or(SandboxError)?;
    let mut out = tokio::spawn(drain(stdout, false, sink.clone()));
    let mut err = tokio::spawn(drain(stderr, true, sink));
    let mut timed_out = false;
    let mut cancelled = false;
    let mut failed = false;
    let mut expected_status = None;
    let deadline = tokio::time::sleep(lifetime);
    tokio::pin!(deadline);
    loop {
        if *cancel.borrow() {
            cancelled = true;
            break;
        }
        tokio::select! {
            result=observation.completion(), if observation.released => {
                match result {Ok(value)=>expected_status=Some(value.status), Err(_)=>failed=true}; break;
            },
            result=child.wait()=>{let _=result; failed=true;break;},
            _=&mut deadline=>{timed_out=true;break;},
            changed=cancel.changed()=>{if changed.is_err(){cancelled=true;break;}},
        }
    }
    // The trusted original helper remains the session/group anchor until this point.
    // A separately detached exact payload is also owned; no unattributed PID is signalled.
    if process::stop_payload(&observation.payload).is_err() {
        failed = true;
    }
    if process::stop(&mut child, &original).await.is_err() {
        failed = true;
    }
    let (payload_exit, root_exit) = tokio::join!(
        observation.payload_exit.wait(DRAIN_TIMEOUT),
        observation.root_exit.wait(DRAIN_TIMEOUT)
    );
    let (stdout, stderr) = tokio::join!(finish_drain(&mut out), finish_drain(&mut err));
    let status = payload_exit?;
    root_exit?;
    if failed || expected_status.is_some_and(|expected| expected != status) {
        return Err(SandboxError);
    }
    let current = tokio::task::spawn_blocking(Snapshot::capture)
        .await
        .map_err(|_| SandboxError)??;
    observation
        .baseline
        .reconcile(&current, &original, &observation.payload)?;
    Ok(Outcome {
        status: std::process::ExitStatus::from_raw(status),
        cleanup: CommandCleanupReceipt::MacBestEffortObserved,
        timed_out,
        cancelled,
        stdout: stdout?,
        stderr: stderr?,
    })
}
