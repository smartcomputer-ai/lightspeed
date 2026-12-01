//! Frame stdout before journal admission, and drain stderr independently.

use std::{io, time::Duration};

use environment_protocol::{bytes::ByteChunk, data::server::ServerMessage, error::ProtocolError};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{ChildStderr, ChildStdout},
};

use crate::process_group::OUTPUT_DRAIN_GRACE;
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

use super::{Instance, Manager};

/// How often a full timed-release journal is offered its held line again.
const TIMED_RELEASE_POLL: Duration = Duration::from_secs(1);

/// Once the group is gone, only pipe I/O uses this grace period. An importer
/// can take any amount of time to acknowledge a journal that is still full.
struct Pipe<T> {
    reader: T,
    remaining: Duration,
}

impl<T: AsyncRead + Unpin> Pipe<T> {
    fn new(reader: T) -> Self {
        Self {
            reader,
            remaining: OUTPUT_DRAIN_GRACE,
        }
    }

    async fn read(
        &mut self,
        buffer: &mut [u8],
        swept: &CancellationToken,
    ) -> Result<usize, ProtocolError> {
        if !swept.is_cancelled() {
            tokio::select! {
                biased;
                _ = swept.cancelled() => {},
                n = self.reader.read(buffer) => return n.map_err(capture_error),
            }
        }
        let stalled = || {
            ProtocolError::process_failed(
                "server output pipe remained open after its process group exited",
            )
        };
        if self.remaining.is_zero() {
            return Err(stalled());
        }
        let started = Instant::now();
        let n = timeout(self.remaining, self.reader.read(buffer))
            .await
            .map_err(|_| stalled())?;
        self.remaining = self.remaining.saturating_sub(started.elapsed());
        n.map_err(capture_error)
    }
}

pub(super) async fn stdout(
    stdout: ChildStdout,
    manager: &Manager,
    live: &Instance,
) -> Result<(), ProtocolError> {
    let origin = Instant::now();
    let limit = manager.config.limits.max_message_bytes;
    let mut pipe = Pipe::new(stdout);
    let mut body = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let n = pipe.read(&mut buffer, &live.swept).await?;
        if n == 0 {
            return if body.is_empty() {
                Ok(())
            } else {
                Err(ProtocolError::process_failed(
                    "server stdout ended in an unterminated line",
                ))
            };
        }
        let received_ms = origin.elapsed().as_millis() as u64;
        for piece in buffer[..n].split_inclusive(|byte| *byte == b'\n') {
            let line_end = piece.last() == Some(&b'\n');
            let bytes = &piece[..piece.len() - usize::from(line_end)];
            if body.len() as u64 + bytes.len() as u64 > limit {
                return Err(ProtocolError::payload_too_large(
                    limit,
                    "server stdout line exceeds maxMessageBytes",
                ));
            }
            body.extend_from_slice(bytes);
            if line_end {
                let message = ServerMessage::new(ByteChunk::from(std::mem::take(&mut body)))
                    .map_err(|e| ProtocolError::internal(e.to_string()))?;
                let mut space = live.space.subscribe();
                while !manager
                    .store
                    .append(&live.id, message.clone(), received_ms)
                    .await?
                {
                    if live.timed {
                        // Time frees a timed journal, and nothing signals it.
                        let _ = timeout(TIMED_RELEASE_POLL, space.changed()).await;
                    } else {
                        space.changed().await.expect("instance owns space sender");
                    }
                }
                live.changed.send_replace(());
            }
        }
    }
}

pub(super) async fn stderr(
    stderr: ChildStderr,
    manager: &Manager,
    live: &Instance,
) -> Result<(), ProtocolError> {
    let mut pipe = Pipe::new(stderr);
    let mut buffer = [0; 8192];
    loop {
        let n = pipe.read(&mut buffer, &live.swept).await?;
        if n == 0 {
            return Ok(());
        }
        manager
            .store
            .append_stderr(&live.id, buffer[..n].to_vec())
            .await?;
    }
}

fn capture_error(error: io::Error) -> ProtocolError {
    ProtocolError::process_failed(format!("read server output: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use environment_protocol::error::ProtocolErrorKind;
    use tokio::io::AsyncWriteExt;

    #[tokio::test(flavor = "current_thread")]
    async fn escaped_pipe_owner_fails_after_group_sweep() {
        let (_escaped_writer, reader) = tokio::io::duplex(16);
        let swept = CancellationToken::new();
        let mut pipe = Pipe::new(reader);
        let mut buffer = [0; 8];
        let waiting = pipe.read(&mut buffer, &swept);
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("live pipes must wait for data"),
            _ = std::future::ready(()) => {}
        }
        swept.cancel();
        assert_eq!(
            waiting.await.unwrap_err().kind(),
            ProtocolErrorKind::ProcessFailed
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn journal_backpressure_does_not_exhaust_pipe_drain_grace() {
        let (mut writer, reader) = tokio::io::duplex(16);
        writer.write_all(b"xy").await.unwrap();
        drop(writer);
        let swept = CancellationToken::new();
        swept.cancel();
        let mut pipe = Pipe::new(reader);
        let mut byte = [0; 1];
        assert_eq!(pipe.read(&mut byte, &swept).await.unwrap(), 1);
        assert_eq!(byte, *b"x");
        tokio::time::sleep(OUTPUT_DRAIN_GRACE + Duration::from_millis(1)).await;
        assert_eq!(pipe.read(&mut byte, &swept).await.unwrap(), 1);
        assert_eq!(byte, *b"y");
        assert_eq!(pipe.read(&mut byte, &swept).await.unwrap(), 0);
    }
}
