//! Bounded continuously drained command output, independent from viewers or a slow event sink.
use crate::{
    process::{ExitObservation, Identity, stop},
    sandbox::SandboxError,
};
use std::{process::ExitStatus, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{mpsc, watch},
};

const CAPTURE_BYTES: usize = 64 * 1024;
const READ_BYTES: usize = 4096;
const CHANNEL_CHUNKS: usize = 32;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// One bounded display chunk. Durable final counters/capture remain independent from this channel.
pub struct Chunk {
    /// True for stderr, false for stdout.
    pub stderr: bool,
    /// Lossily decoded display text; arbitrary command bytes are never treated as protocol data.
    pub text: String,
}
/// Bounded capture retained for a final correlated tool outcome.
#[derive(Debug)]
pub struct Capture {
    /// A fixed bound of original bytes, lossily decoded as display text.
    pub text: String,
    /// All continuously consumed bytes, including discarded display overflow.
    pub bytes: u64,
    /// True when final capture was bounded; never silently claims complete output.
    pub truncated: bool,
}
/// Confirmed original-child outcome after both output pipes reached EOF.
pub struct Outcome {
    /// Actual original child status; success is never inferred from EOF.
    pub status: ExitStatus,
    /// True when command lifetime expired and owned stop was requested.
    pub timed_out: bool,
    /// True when live authority/control requested owned stop.
    pub cancelled: bool,
    /// Independently drained stdout.
    pub stdout: Capture,
    /// Independently drained stderr.
    pub stderr: Capture,
}
/// Creates a bounded optional display stream; dropping or stalling its receiver never stops drains.
pub fn channel() -> (mpsc::Sender<Chunk>, mpsc::Receiver<Chunk>) {
    mpsc::channel(CHANNEL_CHUNKS)
}
async fn drain<R: AsyncRead + Unpin>(
    mut reader: R,
    stderr: bool,
    sink: mpsc::Sender<Chunk>,
) -> Result<Capture, SandboxError> {
    let mut buffer = [0u8; READ_BYTES];
    let mut captured = Vec::new();
    let mut bytes = 0u64;
    loop {
        let count = reader.read(&mut buffer).await.map_err(|_| SandboxError)?;
        if count == 0 {
            break;
        }
        bytes = bytes.checked_add(count as u64).ok_or(SandboxError)?;
        let remaining = CAPTURE_BYTES.saturating_sub(captured.len());
        captured.extend_from_slice(&buffer[..count.min(remaining)]);
        // Display is best effort; final bounded capture and total byte count still cover all drains.
        let _ = sink.try_send(Chunk {
            stderr,
            text: String::from_utf8_lossy(&buffer[..count]).into_owned(),
        });
    }
    Ok(Capture {
        text: String::from_utf8_lossy(&captured).into_owned(),
        bytes,
        truncated: bytes > CAPTURE_BYTES as u64,
    })
}
/// Owns output consumption and timeout/cancellation until exact-child exit and both pipe EOFs.
/// Pipe/identity/wait uncertainty returns an error; callers retain durable process/path ownership.
pub async fn monitor(
    mut child: tokio::process::Child,
    identity: Identity,
    namespace: ExitObservation,
    lifetime: Duration,
    mut cancel: watch::Receiver<bool>,
    sink: mpsc::Sender<Chunk>,
) -> Result<Outcome, SandboxError> {
    let stdout = child.stdout.take().ok_or(SandboxError)?;
    let stderr = child.stderr.take().ok_or(SandboxError)?;
    let mut out = tokio::spawn(drain(stdout, false, sink.clone()));
    let mut err = tokio::spawn(drain(stderr, true, sink));
    let result=async {
        let mut timed_out=false;
        let mut cancelled=false;
        let deadline=tokio::time::sleep(lifetime);
        tokio::pin!(deadline);
        let status=loop {
            if *cancel.borrow() {cancelled=true;break stop(&mut child,&identity).await?;}
            tokio::select! {
                status=child.wait()=>break status.map_err(|_|SandboxError)?,
                _=&mut deadline=>{timed_out=true;break stop(&mut child,&identity).await?;},
                changed=cancel.changed()=>{if changed.is_err(){cancelled=true;break stop(&mut child,&identity).await?;}},
            }
        };
        let (stdout,stderr)=tokio::time::timeout(DRAIN_TIMEOUT,async {tokio::try_join!(&mut out,&mut err)}).await.map_err(|_|SandboxError)?.map_err(|_|SandboxError)?;
        // Pipe EOF precedes PID-namespace cleanup in the kernel exit path. Observe
        // the original namespace init itself disappearing before declaring quiescence.
        namespace.wait_gone(DRAIN_TIMEOUT).await?;
        Ok(Outcome {status,timed_out,cancelled,stdout:stdout?,stderr:stderr?})
    }.await;
    if result.is_err() {
        out.abort();
        err.abort();
    }
    result
}
#[cfg(test)]
mod tests {
    use super::*;
    fn child(script: &str) -> tokio::process::Child {
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args(["-c", &format!("read release; {script}")])
            .stdin(std::process::Stdio::piped())
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        command.spawn().unwrap()
    }
    #[tokio::test]
    async fn slow_or_disconnected_display_never_blocks_both_output_drains() {
        for disconnected in [false, true] {
            let mut child = child("head -c 262144 /dev/zero; head -c 262144 /dev/zero >&2");
            let id = crate::process::identity(child.id().unwrap()).unwrap();
            let namespace = crate::process::observe_exit(&id).unwrap();
            drop(child.stdin.take());
            let (sink, viewer) = channel();
            let viewer = if disconnected {
                drop(viewer);
                None
            } else {
                Some(viewer)
            };
            let (_control, cancel) = watch::channel(false);
            let output = monitor(child, id, namespace, Duration::from_secs(10), cancel, sink)
                .await
                .unwrap();
            assert!(output.status.success());
            for capture in [output.stdout, output.stderr] {
                assert_eq!(capture.bytes, 262144);
                assert_eq!(capture.text.len(), CAPTURE_BYTES);
                assert!(capture.truncated);
            }
            drop(viewer);
        }
    }
    #[tokio::test]
    async fn timeout_and_control_stop_owned_group_then_drain_remaining_output() {
        for cancelled in [false, true] {
            let mut child = child("printf start; sleep 30");
            let id = crate::process::identity(child.id().unwrap()).unwrap();
            let namespace = crate::process::observe_exit(&id).unwrap();
            drop(child.stdin.take());
            let (sink, _viewer) = channel();
            let (_control, cancel) = watch::channel(cancelled);
            let output = monitor(
                child,
                id,
                namespace,
                Duration::from_millis(20),
                cancel,
                sink,
            )
            .await
            .unwrap();
            assert!(!output.status.success());
            assert_eq!(output.cancelled, cancelled);
            assert_eq!(output.timed_out, !cancelled);
        }
    }
}
