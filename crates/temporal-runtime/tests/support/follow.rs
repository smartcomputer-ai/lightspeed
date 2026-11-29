use std::time::Duration;

use anyhow::{Context, ensure};
use api::{EventCursor, SessionDraftChange, SessionDraftItemView, SessionFollowNotification};
use serde_json::{Value, json};

/// A connection that sends no frame for this long has caught up.
const SETTLE: Duration = Duration::from_millis(500);

/// What one follow connection holds once it has caught up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub head: EventCursor,
    pub items: Vec<SessionDraftItemView>,
}

/// Open a connection after `after` and apply its frames until none arrive for a while.
/// The connection's first frame always arrives; long drafts may follow in more frames.
pub async fn snapshot(url: &str, after: u64) -> anyhow::Result<Snapshot> {
    let mut response = reqwest::Client::new()
        .get(url)
        .query(&[("after", after)])
        .header("accept", "text/event-stream")
        .send()
        .await?
        .error_for_status()?;
    let mut buffer = Vec::new();
    let mut state = Snapshot {
        head: EventCursor { seq: after },
        items: Vec::new(),
    };
    let mut framed = false;
    loop {
        if let Some(end) = buffer.windows(2).position(|b| b == b"\n\n") {
            let frame: Vec<_> = buffer.drain(..end + 2).collect();
            let text = std::str::from_utf8(&frame)?;
            let Some(name) = text.lines().find_map(|line| line.strip_prefix("event: ")) else {
                continue;
            };
            let params: Value = serde_json::from_str(
                text.lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .context("missing SSE data")?,
            )?;
            let SessionFollowNotification::Update(update) =
                serde_json::from_value(json!({"method":name,"params":params}))?
            else {
                anyhow::bail!("unexpected oversize event in {name}");
            };
            for (event, seq) in update.events.iter().zip(state.head.seq + 1..) {
                ensure!(event.cursor.seq == seq, "follow skipped an event");
            }
            ensure!(state.head.seq + update.events.len() as u64 == update.through.seq);
            state.head = update.through;
            for change in update.drafts {
                let items = &mut state.items;
                let at = |items: &[SessionDraftItemView], key: &api::SessionDraftKey| {
                    items.iter().position(|item| &item.key == key)
                };
                match change {
                    SessionDraftChange::Put { item } => match at(items, &item.key) {
                        Some(index) => items[index] = item,
                        None => items.push(item),
                    },
                    SessionDraftChange::Append { key, text } => {
                        let index = at(items, &key).context("append to an unknown draft")?;
                        items[index].text.push_str(&text);
                    }
                    SessionDraftChange::Remove { key } => {
                        let index = at(items, &key).context("removal of an unknown draft")?;
                        items.remove(index);
                    }
                }
            }
            framed = true;
            continue;
        }
        let chunk = if framed {
            match tokio::time::timeout(SETTLE, response.chunk()).await {
                Ok(chunk) => chunk?,
                Err(_) => return Ok(state),
            }
        } else {
            response.chunk().await?
        };
        buffer.extend(chunk.context("follow ended before its first frame")?);
    }
}
