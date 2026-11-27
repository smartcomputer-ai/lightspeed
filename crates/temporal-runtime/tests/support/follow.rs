use anyhow::{Context, ensure};
use api::SessionFollowNotification;
use serde_json::{Value, json};

pub async fn snapshot(url: &str, after: u64) -> anyhow::Result<api::SessionFollowSnapshot> {
    let mut response = reqwest::Client::new()
        .get(url)
        .query(&[("after", after)])
        .header("accept", "text/event-stream")
        .send()
        .await?
        .error_for_status()?;
    let mut buffer = Vec::new();
    let mut cursor = after;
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
            match serde_json::from_value(json!({"method":name,"params":params}))? {
                SessionFollowNotification::Events { events, through } => {
                    for event in events {
                        cursor += 1;
                        ensure!(cursor == event.cursor.seq);
                    }
                    ensure!(cursor == through.seq);
                }
                SessionFollowNotification::Snapshot(snapshot) => {
                    ensure!(snapshot.head.seq == cursor);
                    return Ok(snapshot);
                }
                other => anyhow::bail!("unexpected initial notification: {other:?}"),
            }
        } else {
            buffer.extend(
                response
                    .chunk()
                    .await?
                    .context("follow ended before its snapshot")?,
            );
        }
    }
}
