use std::{io, time::Duration};

use anyhow::{Result, ensure};
use api::{
    EventCursor, SessionEventsReadParams, SessionFollowNotification, SessionFollowRead,
    SessionFollowUpdate,
};
use futures_util::TryStreamExt;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio_util::io::StreamReader;

use crate::api_client::HttpAgentApi;

/// Decodes one follow connection into applicable updates.
pub(super) struct SessionFollowStream {
    reader: std::pin::Pin<Box<dyn AsyncBufRead + Send>>,
}

impl SessionFollowStream {
    pub(super) async fn open(client: &HttpAgentApi, session: &str, cursor: u64) -> Result<Self> {
        let response = client.open_follow(session, cursor).await?;
        let bytes = response.bytes_stream().map_err(io::Error::other);
        Ok(Self {
            reader: Box::pin(BufReader::new(StreamReader::new(bytes))),
        })
    }

    /// The next update. An event too large for a frame is read by itself.
    pub(super) async fn next(
        &mut self,
        client: &HttpAgentApi,
        session: &str,
    ) -> Result<Option<SessionFollowUpdate>> {
        Ok(match next_notification(&mut self.reader).await? {
            None => None,
            Some(SessionFollowNotification::Update(update)) => Some(update),
            Some(SessionFollowNotification::Read(SessionFollowRead { after, drafts })) => {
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
                Some(SessionFollowUpdate {
                    events: page.events,
                    through: EventCursor {
                        seq: after.seq.saturating_add(1),
                    },
                    drafts,
                })
            }
        })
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

    #[tokio::test(flavor = "current_thread")]
    async fn decodes_heartbeats_and_an_update_until_stream_end() {
        let bytes = b": heartbeat\n\nevent: session/follow/update\ndata: {\"events\":[],\"through\":{\"seq\":8},\"drafts\":[]}\n\nevent: session/follow/end\ndata: {}\n\n";
        let mut reader = BufReader::new(bytes.as_slice());
        let Some(SessionFollowNotification::Update(update)) =
            next_notification(&mut reader).await.unwrap()
        else {
            panic!("expected an update")
        };
        assert_eq!(update.through.seq, 8);
        assert!(update.events.is_empty() && update.drafts.is_empty());
        assert!(next_notification(&mut reader).await.unwrap().is_none());
    }
}
