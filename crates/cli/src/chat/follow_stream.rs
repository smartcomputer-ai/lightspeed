use std::{io, time::Duration};

use anyhow::{Result, ensure};
use api::{SessionEventsReadParams, SessionFollowNotification};
use futures_util::TryStreamExt;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio_util::io::StreamReader;

use crate::api_client::HttpAgentApi;

/// Reads one chat connection and validates the durable cursor as events arrive.
pub(super) struct SessionFollowStream {
    reader: std::pin::Pin<Box<dyn AsyncBufRead + Send>>,
    cursor: u64,
}

impl SessionFollowStream {
    pub(super) async fn open(client: &HttpAgentApi, session: &str, cursor: u64) -> Result<Self> {
        let response = client.open_follow(session, cursor).await?;
        let bytes = response.bytes_stream().map_err(io::Error::other);
        Ok(Self {
            reader: Box::pin(BufReader::new(StreamReader::new(bytes))),
            cursor,
        })
    }
    pub(super) async fn next(
        &mut self,
        client: &HttpAgentApi,
        session: &str,
    ) -> Result<Option<SessionFollowNotification>> {
        let Some(mut frame) = next_notification(&mut self.reader).await? else {
            return Ok(None);
        };
        if let SessionFollowNotification::Read { after, through } = frame {
            ensure!(
                after.seq == self.cursor && after.seq.checked_add(1) == Some(through.seq),
                "session follow cursor gap"
            );
            let page = client
                .read_session_events(SessionEventsReadParams {
                    session_id: session.into(),
                    direction: Default::default(),
                    after: Some(after),
                    before: None,
                    limit: Some(1),
                    wait_ms: None,
                })
                .await?;
            frame = SessionFollowNotification::Events {
                events: page.events,
                through,
            };
        }
        if let SessionFollowNotification::Events { events, through } = &frame {
            ensure!(
                !events.is_empty()
                    && events.last().is_some_and(|e| e.cursor.seq == through.seq)
                    && events
                        .iter()
                        .enumerate()
                        .all(|(i, e)| self.cursor.checked_add(i as u64 + 1) == Some(e.cursor.seq)),
                "session follow cursor gap"
            );
            self.cursor = through.seq;
        }
        Ok(Some(frame))
    }
}

async fn next_notification(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> Result<Option<SessionFollowNotification>> {
    const MAX_FRAME: u64 = 16 * 1024 * 1024;
    let mut name = String::new();
    let mut data = String::new();
    loop {
        let mut line = String::new();
        let read = tokio::time::timeout(
            Duration::from_secs(45),
            (&mut *reader).take(MAX_FRAME + 1).read_line(&mut line),
        )
        .await
        .map_err(|_| {
            io::Error::new(io::ErrorKind::TimedOut, "session follow heartbeat expired")
        })??;
        if read == 0 {
            return Ok(None);
        }
        ensure!(read as u64 <= MAX_FRAME, "session follow line too large");
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if data.is_empty() {
                name.clear();
                continue;
            }
            if name == "session/follow/end" {
                return Ok(None);
            }
            let params: serde_json::Value = serde_json::from_str(&data)?;
            return Ok(Some(serde_json::from_value(
                serde_json::json!({"method":name,"params":params}),
            )?));
        }
        if let Some(value) = line.strip_prefix("event:") {
            name = value.trim_start().to_owned();
        } else if let Some(value) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
            ensure!(
                data.len() as u64 <= MAX_FRAME,
                "session follow frame too large"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn decodes_heartbeats_and_replacement_snapshot_until_stream_end() {
        let bytes=b": heartbeat\n\nevent: session/follow/snapshot\ndata: {\"head\":{\"seq\":8},\"revision\":3,\"items\":[]}\n\nevent: session/follow/end\ndata: {}\n\n";
        let mut reader = BufReader::new(bytes.as_slice());
        let Some(SessionFollowNotification::Snapshot(snapshot)) =
            next_notification(&mut reader).await.unwrap()
        else {
            panic!("expected snapshot")
        };
        assert_eq!(snapshot.head.seq, 8);
        assert_eq!(snapshot.revision, 3);
        assert!(next_notification(&mut reader).await.unwrap().is_none());
    }
}
