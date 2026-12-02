//! Original pipe consumption with cumulative bounded bytes, independent of display delivery.
use super::Chunk;
use ironloom_core::{
    COMMAND_OUTPUT_CAPTURE_BYTES, CommandExecutionFacts, CommandStreamError, Counter,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{mpsc, watch},
};

const READ_BYTES: usize = 4096;

pub(super) async fn drain<R: AsyncRead + Unpin>(
    mut reader: R,
    stderr: bool,
    sink: mpsc::Sender<Chunk>,
    facts: watch::Sender<CommandExecutionFacts>,
) -> Result<(), CommandStreamError> {
    let mut buffer = [0; READ_BYTES];
    loop {
        let count = reader
            .read(&mut buffer)
            .await
            .map_err(|_| CommandStreamError::Read)?;
        if count == 0 {
            // The owning monitor records Complete only after this original task is joined.
            return Ok(());
        }
        let mut overflow = false;
        facts.send_modify(|latest| {
            let stream = if stderr {
                &mut latest.stderr
            } else {
                &mut latest.stdout
            };
            if let Some(total) = stream.total_bytes.get().checked_add(count as u64) {
                stream.total_bytes = Counter::new(total);
                let remaining = COMMAND_OUTPUT_CAPTURE_BYTES.saturating_sub(stream.captured.len());
                stream
                    .captured
                    .extend_from_slice(&buffer[..count.min(remaining)]);
            } else {
                overflow = true;
            }
        });
        if overflow {
            return Err(CommandStreamError::Read);
        }
        // Viewers cannot backpressure execution or the independently retained original facts.
        let _ = sink.try_send(Chunk {
            stderr,
            text: String::from_utf8_lossy(&buffer[..count]).into_owned(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::ReadBuf;

    struct PartialRead(bool);
    impl AsyncRead for PartialRead {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.0 {
                return Poll::Ready(Err(io::Error::other("original pipe failed")));
            }
            self.0 = true;
            buffer.put_slice(&[0xff, b'a']);
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn pipe_error_retains_exact_prefix_and_independent_payload_fact() {
        let mut original = CommandExecutionFacts::empty();
        original.payload = Some(ironloom_core::CommandPayloadExit::Code { code: 7 });
        let (facts, latest) = watch::channel(original.clone());
        let (sink, viewer) = super::super::channel();
        drop(viewer);
        assert_eq!(
            drain(PartialRead(false), false, sink, facts).await,
            Err(CommandStreamError::Read)
        );
        let observed = latest.borrow();
        assert_eq!(observed.stdout.captured, [0xff, b'a']);
        assert_eq!(observed.stdout.total_bytes.get(), 2);
        assert_eq!(observed.payload, original.payload);
        assert!(observed.extends(&original));
    }

    #[tokio::test]
    async fn stalled_display_preserves_bounded_bytes_and_full_count() {
        let bytes = vec![0xfe; COMMAND_OUTPUT_CAPTURE_BYTES * 2];
        let (facts, latest) = watch::channel(CommandExecutionFacts::empty());
        let (sink, _viewer) = super::super::channel();
        drain(bytes.as_slice(), true, sink, facts).await.unwrap();
        let observed = latest.borrow();
        assert_eq!(
            observed.stderr.captured,
            bytes[..COMMAND_OUTPUT_CAPTURE_BYTES]
        );
        assert_eq!(observed.stderr.total_bytes.get(), bytes.len() as u64);
        assert!(observed.stderr.truncated());
        assert!(observed.is_valid());
    }
}
