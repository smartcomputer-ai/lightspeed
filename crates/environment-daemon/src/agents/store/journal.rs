//! Indexed sequence reads and incremental reclamation of acknowledged lines.
use environment_protocol::{
    bytes::ByteChunk,
    data::agent::{
        AgentGapReason, AgentJournalEntry, AgentLimits, AgentMessage, AgentStderrTail,
        ReadAgentParams, ReadAgentResponse,
    },
    error::ProtocolError,
    ids::AgentInstanceId,
    limits::{MAX_MESSAGE_BYTES, MAX_RESULT_BYTES},
};
use rusqlite::{OptionalExtension, Transaction, params};

use super::{AgentStore, StoreError, is_live, missing_instance, unknown_instance};

impl AgentStore {
    /// False leaves the journal unchanged. The reader holds the complete frame
    /// and waits for an acknowledgement to free capacity.
    pub(in crate::agents) async fn append(
        &self,
        id: &AgentInstanceId,
        message: AgentMessage,
        received_ms: u64,
    ) -> Result<bool, ProtocolError> {
        let id = id.clone();
        self.transaction(move |tx, limits| {
            let body = message.as_bytes();
            let bytes = body.len() as u64;
            if bytes > limits.max_message_bytes {
                return Err(ProtocolError::payload_too_large(
                    limits.max_message_bytes,
                    "oversized stdout line",
                )
                .into());
            }
            let (live, head, backlog): (bool, i64, u64) = tx
                .query_row(
                    "SELECT live, head, backlog FROM agent_instances WHERE id = ?1",
                    [id.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
                .ok_or_else(|| unknown_instance(&id))?;
            if !live {
                return Err(StoreError::Invalid("stdout after terminal state"));
            }
            let cost = bytes + 1;
            if cost > limits.max_unacknowledged_bytes.saturating_sub(backlog) {
                return Ok(false);
            }
            let seq = head
                .checked_add(1)
                .ok_or(StoreError::Invalid("stdout sequence overflow"))?;
            tx.execute(
                "INSERT INTO agent_messages(id,seq,body,received_ms) VALUES(?1,?2,?3,?4)",
                params![id.as_str(), seq, body, received_ms],
            )?;
            tx.execute(
                "UPDATE agent_instances SET head=?2, backlog=backlog+?3 WHERE id=?1",
                params![id.as_str(), seq, cost],
            )?;
            Ok(true)
        })
        .await
    }

    pub(in crate::agents) async fn append_stderr(
        &self,
        id: &AgentInstanceId,
        data: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        if data.is_empty() {
            return Ok(());
        }
        let id = id.clone();
        self.transaction(move |tx, limits| {
            let (live, previous_end): (bool, u64) = tx
                .query_row(
                    "SELECT live,stderr_end FROM agent_instances WHERE id=?1",
                    [id.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or_else(|| unknown_instance(&id))?;
            if !live {
                return Err(StoreError::Invalid("stderr after terminal state"));
            }
            let end = previous_end
                .checked_add(data.len() as u64)
                .ok_or(StoreError::Invalid("stderr offset overflow"))?;
            let keep = (data.len() as u64).min(limits.max_stderr_bytes) as usize;
            if keep != 0 {
                tx.execute(
                    "INSERT INTO agent_diagnostics(id,end_offset,body) VALUES(?1,?2,?3)",
                    params![id.as_str(), end, &data[data.len() - keep..]],
                )?;
            }
            tx.execute(
                "UPDATE agent_instances SET stderr_end=?2 WHERE id=?1",
                params![id.as_str(), end],
            )?;
            tx.execute(
                "DELETE FROM agent_diagnostics WHERE id=?1 AND end_offset<=?2",
                params![id.as_str(), end.saturating_sub(limits.max_stderr_bytes)],
            )?;
            Ok(())
        })
        .await
    }

    pub(in crate::agents) async fn read(
        &self,
        request: &ReadAgentParams,
    ) -> Result<ReadAgentResponse, ProtocolError> {
        let request = request.clone();
        self.transaction(move |tx, limits| {
            if request.max_entries == 0 {
                return Err(ProtocolError::invalid_field(
                    "maxEntries",
                    "maxEntries must be positive",
                )
                .into());
            }
            if request.max_entries > limits.max_read_entries {
                return Err(ProtocolError::above_ceiling(
                    "maxEntries",
                    u64::from(request.max_entries),
                    u64::from(limits.max_read_entries),
                )
                .into());
            }
            if request.stderr_tail_bytes > limits.max_stderr_bytes {
                return Err(ProtocolError::above_ceiling(
                    "stderrTailBytes",
                    request.stderr_tail_bytes,
                    limits.max_stderr_bytes,
                )
                .into());
            }
            let id = request.instance_id.as_str();
            let Some((state, head, mut acknowledged, stderr_end, drained)): Option<(
                String,
                u64,
                u64,
                u64,
                bool,
            )> = tx
                .query_row(
                    "SELECT state,head,ack,stderr_end,drained FROM agent_instances WHERE id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?
            else {
                return Err(missing_instance(tx, &request.instance_id));
            };
            if request.after > head {
                return Err(
                    ProtocolError::invalid_field("after", "after exceeds journal end").into(),
                );
            }
            if let Some(ack) = request.ack {
                if ack > request.after {
                    return Err(ProtocolError::invalid_field("ack", "ack exceeds after").into());
                }
                if ack > acknowledged {
                    tx.execute(
                        "UPDATE agent_instances SET ack = ?2, backlog = CASE WHEN ?2 = head THEN 0
                         ELSE backlog - (
                             SELECT COALESCE(SUM(length(body) + 1), 0)
                             FROM agent_messages WHERE id = ?1 AND seq <= ?2
                         ) END WHERE id = ?1",
                        params![id, ack],
                    )?;
                    tx.execute(
                        "DELETE FROM agent_messages WHERE id=?1 AND seq<=?2",
                        params![id, ack],
                    )?;
                    acknowledged = ack;
                }
            }
            let stderr = if request.stderr_tail_bytes > 0 {
                Some(read_stderr(tx, id, stderr_end, request.stderr_tail_bytes)?)
            } else {
                None
            };
            let mut page = ReadAgentResponse {
                state: serde_json::from_str(&state)?,
                entries: Vec::new(),
                next: request.after,
                end: head,
                stderr,
            };
            if page.next < acknowledged {
                push_gap(&mut page, acknowledged, AgentGapReason::Acknowledged);
            }
            fill_page(tx, &request, limits, &mut page)?;
            // A settled journal read through its end may expire after the
            // record retention, even if the final page is never acknowledged.
            if !drained && !is_live(&page.state) && page.next == page.end {
                tx.execute("UPDATE agent_instances SET drained=1 WHERE id=?1", [id])?;
            }
            Ok(page)
        })
        .await
    }
}

fn read_stderr(
    tx: &Transaction<'_>,
    id: &str,
    end: u64,
    wanted: u64,
) -> Result<AgentStderrTail, StoreError> {
    let start = end.saturating_sub(wanted);
    let mut bytes = Vec::new();
    let mut stmt = tx.prepare("SELECT end_offset, body FROM agent_diagnostics WHERE id=?1 AND end_offset>?2 ORDER BY end_offset")?;
    let mut rows = stmt.query(params![id, start])?;
    while let Some(row) = rows.next()? {
        let chunk_end: u64 = row.get(0)?;
        let data = row
            .get_ref(1)?
            .as_blob()
            .map_err(|_| StoreError::Invalid("nonbinary diagnostic chunk"))?;
        let chunk_start = chunk_end
            .checked_sub(data.len() as u64)
            .ok_or(StoreError::Invalid("invalid diagnostic offset"))?;
        let cursor = start + bytes.len() as u64;
        if cursor < chunk_start || cursor > chunk_end {
            return Err(StoreError::Invalid("missing diagnostic chunk"));
        }
        bytes.extend_from_slice(&data[(cursor - chunk_start) as usize..]);
    }
    if bytes.len() as u64 != end - start {
        return Err(StoreError::Invalid("incomplete diagnostic tail"));
    }
    Ok(AgentStderrTail {
        end,
        data: ByteChunk::from(bytes),
    })
}

fn push_gap(page: &mut ReadAgentResponse, through: u64, reason: AgentGapReason) {
    page.entries.push(AgentJournalEntry::Gap {
        from: page.next + 1,
        through,
        reason,
    });
    page.next = through;
}

fn fill_page(
    tx: &Transaction<'_>,
    request: &ReadAgentParams,
    limits: &AgentLimits,
    page: &mut ReadAgentResponse,
) -> Result<(), StoreError> {
    let max_entries = request.max_entries as usize;
    if page.entries.len() == max_entries || page.next == page.end {
        return Ok(());
    }
    let mut stmt = tx.prepare(
        "SELECT seq,body,received_ms FROM agent_messages WHERE id=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
    )?;
    let mut rows = stmt.query(params![
        request.instance_id.as_str(),
        page.next,
        request.max_entries
    ])?;
    let mut bytes_left = limits.max_read_bytes;
    // The handshake guarantees the largest line and diagnostic tail together
    // fit MAX_RESULT_BYTES in base64. Reserve the remaining frame space for
    // the envelope, state and per-entry metadata (at most 128 bytes per entry).
    let tail_bytes = page
        .stderr
        .as_ref()
        .map_or(0, |tail| tail.data.len() as u64);
    let mut encoded_left = MAX_RESULT_BYTES - tail_bytes.div_ceil(3) * 4;
    let max_entries =
        max_entries.min(((MAX_MESSAGE_BYTES - MAX_RESULT_BYTES - 16 * 1024) / 128) as usize);
    while page.entries.len() < max_entries && page.next < page.end {
        let Some(row) = rows.next()? else {
            push_gap(page, page.end, AgentGapReason::Lost);
            break;
        };
        let seq: u64 = row.get(0)?;
        if seq > page.end {
            return Err(StoreError::Invalid("journal row beyond committed head"));
        }
        if seq != page.next + 1 {
            push_gap(page, seq - 1, AgentGapReason::Lost);
            if page.entries.len() == max_entries {
                break;
            }
        }
        let data = row
            .get_ref(1)?
            .as_blob()
            .map_err(|_| StoreError::Invalid("nonbinary journal entry"))?;
        let bytes = data.len() as u64;
        let encoded = bytes.div_ceil(3) * 4;
        if bytes > bytes_left || encoded > encoded_left {
            if page.entries.is_empty() {
                return Err(StoreError::Invalid(
                    "journal entry exceeds readable page limit",
                ));
            }
            break;
        }
        let message = AgentMessage::new(ByteChunk::from(data))
            .map_err(|_| StoreError::Invalid("embedded LF in stored line"))?;
        page.entries.push(AgentJournalEntry::Message {
            seq,
            data: message,
            received_ms: row.get(2)?,
        });
        page.next = seq;
        bytes_left -= bytes;
        encoded_left -= encoded;
    }
    Ok(())
}
