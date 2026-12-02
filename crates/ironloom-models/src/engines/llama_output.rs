//! Bounded original-helper output notification and actual pipe-drain observations.
use crate::providers::AdapterError;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{oneshot, watch},
};

const READ_BYTES: usize = 4096;
const MAX_LOG_LINE_BYTES: usize = 16 * 1024;
// Pinned server_run_instance SRV_INF, with the upstream twelve-character function prefix.
const READY_MESSAGE: &str = "srv  server_run_i: model loaded\n";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Drain {
    Open,
    Eof,
    Failed,
}

/// Actual drain state of the two original pipes; readiness never substitutes for EOF.
pub(super) struct Output {
    stdout: watch::Receiver<Drain>,
    stderr: watch::Receiver<Drain>,
}
impl Output {
    /// Transfers both original pipes to detached bounded readers and returns one startup hint.
    pub(super) fn start(
        stdout: impl AsyncRead + Unpin + Send + 'static,
        stderr: impl AsyncRead + Unpin + Send + 'static,
    ) -> (Self, oneshot::Receiver<Result<(), AdapterError>>) {
        let (hint, waiting) = oneshot::channel();
        let (out, stdout_state) = watch::channel(Drain::Open);
        let (err, stderr_state) = watch::channel(Drain::Open);
        // Detached readers retain the original pipes even after startup/caller cancellation.
        tokio::spawn(drain(stdout, out, Some(hint)));
        tokio::spawn(drain(stderr, err, None));
        (
            Self {
                stdout: stdout_state,
                stderr: stderr_state,
            },
            waiting,
        )
    }
    /// Reports only positively observed EOF on both original pipes.
    pub(super) fn drained(&self) -> bool {
        *self.stdout.borrow() == Drain::Eof && *self.stderr.borrow() == Drain::Eof
    }
    /// Waits for both real EOF observations, preserving read failures as uncertainty.
    pub(super) async fn wait(&self) -> Result<(), AdapterError> {
        let mut out = self.stdout.clone();
        let mut err = self.stderr.clone();
        loop {
            let stdout = *out.borrow_and_update();
            let stderr = *err.borrow_and_update();
            if stdout == Drain::Failed || stderr == Drain::Failed {
                return Err(AdapterError::Unavailable);
            }
            if stdout == Drain::Eof && stderr == Drain::Eof {
                return Ok(());
            }
            tokio::select! {
                result = out.changed(), if stdout == Drain::Open => result.map_err(|_| AdapterError::Unavailable)?,
                result = err.changed(), if stderr == Drain::Open => result.map_err(|_| AdapterError::Unavailable)?,
            }
        }
    }
}
fn ready(line: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(line).is_ok_and(|value| {
        value.get("type").and_then(|v| v.as_str()) == Some("log")
            && value.get("level").and_then(|v| v.as_str()) == Some("info")
            && value.get("msg").and_then(|v| v.as_str()) == Some(READY_MESSAGE)
    })
}
async fn drain(
    mut pipe: impl AsyncRead + Unpin,
    state: watch::Sender<Drain>,
    mut hint: Option<oneshot::Sender<Result<(), AdapterError>>>,
) {
    let mut chunk = [0; READ_BYTES];
    let mut line = Vec::new();
    loop {
        let size = match pipe.read(&mut chunk).await {
            Ok(0) => {
                state.send_replace(Drain::Eof);
                break;
            }
            Ok(size) => size,
            Err(_) => {
                state.send_replace(Drain::Failed);
                break;
            }
        };
        // Once notified/rejected, discard further output while still draining to actual EOF.
        if hint.is_none() {
            continue;
        }
        for byte in &chunk[..size] {
            if *byte == b'\n' {
                if ready(&line) {
                    if let Some(sender) = hint.take() {
                        let _ = sender.send(Ok(()));
                    }
                    break;
                }
                line.clear();
            } else if line.len() < MAX_LOG_LINE_BYTES {
                line.push(*byte);
            } else {
                if let Some(sender) = hint.take() {
                    let _ = sender.send(Err(AdapterError::Unavailable));
                }
                line.clear();
                break;
            }
        }
    }
    if let Some(sender) = hint {
        let _ = sender.send(Err(AdapterError::Unavailable));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn only_pinned_json_log_envelope_is_a_hint() {
        let event = serde_json::json!({"type":"log","level":"info","msg":READY_MESSAGE});
        assert!(ready(&serde_json::to_vec(&event).unwrap()));
        for changed in [
            serde_json::json!({"type":"log","level":"warn","msg":READY_MESSAGE}),
            serde_json::json!({"type":"log","level":"info","msg":"model loaded\n"}),
            serde_json::json!({"type":"status","level":"info","msg":READY_MESSAGE}),
        ] {
            assert!(!ready(&serde_json::to_vec(&changed).unwrap()));
        }
        assert!(!ready(b"model loaded"));
        assert!(!ready(b"{broken"));
    }

    #[tokio::test]
    async fn readiness_does_not_substitute_for_both_actual_pipe_eofs() {
        let (mut stdout, out) = tokio::io::duplex(READ_BYTES);
        let (stderr, err) = tokio::io::duplex(READ_BYTES);
        let (output, hint) = Output::start(out, err);
        let mut event = serde_json::to_vec(
            &serde_json::json!({"type":"log","level":"info","msg":READY_MESSAGE}),
        )
        .unwrap();
        event.push(b'\n');
        stdout.write_all(&event).await.unwrap();
        hint.await.unwrap().unwrap();
        assert!(!output.drained());
        drop(stdout);
        let waiting = output.wait();
        tokio::pin!(waiting);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                waiting.as_mut().poll(cx).is_pending()
            ))
            .await
        );
        drop(stderr);
        waiting.await.unwrap();
        assert!(output.drained());
    }
}
