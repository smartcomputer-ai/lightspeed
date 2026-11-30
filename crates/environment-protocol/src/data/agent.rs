//! Supervise a configured agent over line-framed stdio. One `instanceId`
//! identifies one process tree and one journal, including after daemon restart.
//! The environment supplies the executable, arguments and credentials. The
//! runtime interprets the messages using the advertised driver.
//!
//! envd appends complete stdout lines to the durable journal before publishing
//! them. At its unacknowledged byte ceiling it applies backpressure. It must
//! still serve reads, acknowledgements and stop requests while stdout is
//! blocked. Oversized lines and an unterminated final line fail the instance,
//! leaving earlier entries readable. Stderr is drained separately into a
//! bounded tail.
//!
//! A running instance is held by a read lease: `agent/read` and `agent/send`
//! renew it, and an in-flight read holds it for its whole wait. After
//! `limits.agent.readLeaseMs` without either, envd stops the instance as
//! `agent/stop` would, so an abandoned harness cannot keep the environment
//! awake. A consumer that pauses longer must keep reading, for example with a
//! long-polling read. Every daemon exit, including an automatic upgrade,
//! stops running instances the same way before the daemon exits, so a daemon
//! restart ends live agent processes. Instances that were still live when a
//! daemon died are `interrupted` at its next start.
//!
//! Start and send receipts live as long as the instance record, independently
//! of journal acknowledgements. A terminal instance whose journal has been
//! acknowledged through its end, or read through its end after it ended, is
//! retained for `limits.agent.recordRetentionMs` from the end of the instance.
//! A journal never consumed to its end is retained for
//! `limits.agent.unreadRetentionMs` from the end of the instance instead.
//! Then its journal, receipts and diagnostics are released together and a
//! tombstone remains for a while: requests for that ID return `notFound`
//! (`expired`), including attempts to start that ID again.

use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use thiserror::Error;

use crate::{
    bytes::ByteChunk,
    data::{
        exec::ExitStatus,
        platform::{ProcessTree, TerminationMode},
    },
    error::ProtocolError,
    ids::{AgentDriverId, AgentId, AgentInstanceId, AgentOperationId},
    metadata::DisplayName,
    paths::EnvironmentPath,
    serde_util::is_zero_u64,
};

/// Configured agents on the environment. Each `agentId` occurs at most once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentCapabilities {
    pub agents: Vec<AgentDescriptor>,
    pub tree: ProcessTree,
    pub termination: TerminationMode,
}

/// Public identity of an agent launch definition local to this environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentDescriptor {
    pub agent_id: AgentId,
    pub display_name: DisplayName,
    /// Driver the runtime uses to interpret messages (for example, `acp`).
    pub driver: AgentDriverId,
}

/// Ceilings of `agent/*`. Journal occupancy counts only unacknowledged
/// message bytes plus one LF per message. Acknowledging frees capacity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentLimits {
    /// Largest message body on stdin or stdout, excluding LF.
    pub max_message_bytes: u64,
    /// Largest `maxEntries` a read accepts.
    pub max_read_entries: u32,
    /// Maximum sum of message body bytes in a page. At least `maxMessageBytes`.
    /// A page may end early to fit a transport frame with its encoded entries.
    pub max_read_bytes: u64,
    /// Unacknowledged journal bytes per instance. Must fit a maximum-size
    /// message plus its LF.
    pub max_unacknowledged_bytes: u64,
    /// Largest retained stderr tail per instance, in bytes. Zero disables
    /// diagnostic content. The sum of the padded base64 lengths of this tail
    /// and a maximum-size message must fit the 12 MiB result budget.
    pub max_stderr_bytes: u64,
    /// Grace before forced tree termination; zero for `immediateKill`.
    pub stop_grace_ms: u64,
    /// A running instance with neither `agent/read` nor `agent/send` for this
    /// long is stopped. An in-flight read holds the lease while it waits.
    pub read_lease_ms: u64,
    /// How long a terminal, fully consumed instance remains readable before
    /// its record expires.
    pub record_retention_ms: u64,
    /// How long a terminal instance whose journal was never consumed to its
    /// end remains readable before its record expires. At least
    /// `recordRetentionMs`.
    pub unread_retention_ms: u64,
}

/// `agent/start` reserves the instance ID durably before spawning. Repeating
/// the same request returns the retained instance's current state, even after
/// exit or daemon restart. A change to the local definition does not affect an
/// existing reservation. Different input under the same ID is
/// `failedPrecondition` (`agentInstanceIdInUse`). A new launch uses a fresh ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartAgentParams {
    /// Unconfigured IDs are `notFound` (`unknownAgent`).
    pub agent_id: AgentId,
    pub instance_id: AgentInstanceId,
    /// Absolute working directory. Absent uses the daemon's `defaultCwd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<EnvironmentPath>,
}

/// `agent/start` response. Instances still starting may report `starting`
/// when a concurrent retry observes their reservation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartAgentResponse {
    pub state: AgentInstanceState,
}

/// State of the supervised process tree. Terminal states have a settled
/// journal end, so readers can drain the tail after any termination.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum AgentInstanceState {
    Starting {},
    Running {},
    Stopping {},
    /// Natural exit, after the owned tree and output have settled.
    Exited {
        exit: ExitStatus,
    },
    /// A stop has completed: `agent/stop`, an expired read lease or a
    /// deliberate daemon shutdown.
    Stopped {},
    /// Supervision was lost, e.g. by a daemon restart with a live instance.
    Interrupted {},
    /// Launch or capture failed. The error identifies the failure.
    Failed {
        error: ProtocolError,
    },
}

/// A complete line's bytes, transported as padded base64. Excludes the
/// framing LF (0x0a); every other byte is preserved, including CR.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct AgentMessage(ByteChunk);

impl AgentMessage {
    pub fn new(data: ByteChunk) -> Result<Self, AgentMessageError> {
        if data.as_slice().contains(&b'\n') {
            return Err(AgentMessageError::EmbeddedLineFeed);
        }
        Ok(Self(data))
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum AgentMessageError {
    #[error("agent message contains a line feed")]
    EmbeddedLineFeed,
}

impl<'de> Deserialize<'de> for AgentMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(ByteChunk::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

/// `agent/send` writes one complete line, including a final LF added by envd.
/// envd records the operation ID and message identity durably before touching
/// stdin. Concurrent sends with the same ID and data wait on that one write.
/// The same operation and data return the recorded outcome even if the
/// instance ended. Writes for distinct operations serialize whole lines.
/// Different bytes for a reserved operation are
/// `failedPrecondition` (`operationIdInUse`). A new send with closed stdin is
/// `failedPrecondition` (`inputClosed`). No replay writes to stdin again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SendAgentParams {
    pub instance_id: AgentInstanceId,
    pub operation_id: AgentOperationId,
    pub data: AgentMessage,
}

/// `agent/send` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SendAgentResponse {
    pub outcome: AgentSendOutcome,
}

/// What envd can establish about a single write to stdin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum AgentSendOutcome {
    /// The complete line reached the pipe. Execution is established by the
    /// harness protocol.
    Written,
    /// Complete delivery could not be established. If a partial frame may
    /// remain in the pipe, envd closes stdin before admitting another write.
    Unknown,
}

/// `agent/read` returns journal entries after an explicit sequence. Only a
/// supplied acknowledgement releases entries. envd validates the request,
/// durably applies the acknowledgement, then waits. Cancelling the wait or
/// losing the response leaves a committed acknowledgement in effect. It is
/// safe to repeat the same acknowledgement. Re-reading a retained position
/// returns the same entries, up to the requested page limits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadAgentParams {
    pub instance_id: AgentInstanceId,
    /// Last consumed sequence. Zero starts at the beginning. A cursor beyond
    /// the journal end is `invalidParams`.
    pub after: u64,
    /// Release every sequence through this position (inclusive) before
    /// reading. At most `after`. Repeated or older acknowledgements are no-ops.
    /// Acknowledge only after the consumer's durable import has committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ack: Option<u64>,
    /// 1 to `limits.agent.maxReadEntries`, counting messages and gaps.
    pub max_entries: u32,
    /// Return once an entry is available, the instance is terminal or this
    /// wait expires; at most `limits.maxWaitMs`. Zero polls.
    pub wait_ms: u64,
    /// Include the last N diagnostic bytes, up to `limits.agent.maxStderrBytes`.
    /// Zero omits diagnostics. This tail has its own position outside the journal.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub stderr_tail_bytes: u64,
}

/// `agent/read` response for a single instance. Entries cover every sequence
/// from `after + 1` through `next` in order. A missing range is explicit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadAgentResponse {
    pub state: AgentInstanceState,
    pub entries: Vec<AgentJournalEntry>,
    /// Last covered sequence. Equals `after` on an empty page.
    pub next: u64,
    /// Highest journal sequence, initially zero. Final in a terminal state.
    pub end: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<AgentStderrTail>,
}

/// A reply that cannot be safely imported or acknowledged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum AgentReadError {
    #[error("successful agent read for an invalid acknowledgement or page limit")]
    RequestBounds,
    #[error("agent journal page has inconsistent sequence positions")]
    SequenceRange,
    #[error("agent journal page made no progress before the journal end")]
    NoProgress,
    #[error("agent journal page exceeds the requested entry count")]
    TooManyEntries,
    #[error("agent journal page exceeds its message or page byte limit")]
    MessageBytes,
    #[error("agent diagnostic tail is inconsistent with its byte position or request")]
    DiagnosticTail,
}

impl ReadAgentResponse {
    /// Check a page against the cursor and ceilings of the connection that
    /// returned it, before importing its records or acknowledging `next`.
    pub fn validate_for(
        &self,
        request: &ReadAgentParams,
        limits: &AgentLimits,
    ) -> Result<(), AgentReadError> {
        if request.ack.is_some_and(|ack| ack > request.after)
            || request.max_entries == 0
            || request.max_entries > limits.max_read_entries
            || request.stderr_tail_bytes > limits.max_stderr_bytes
        {
            return Err(AgentReadError::RequestBounds);
        }
        if self.entries.len() > request.max_entries as usize {
            return Err(AgentReadError::TooManyEntries);
        }
        let mut cursor = request.after;
        let mut remaining_bytes = limits.max_read_bytes;
        for entry in &self.entries {
            let first = cursor.checked_add(1).ok_or(AgentReadError::SequenceRange)?;
            cursor = match entry {
                AgentJournalEntry::Message { seq, data, .. } if *seq == first => {
                    let bytes = data.as_bytes().len() as u64;
                    if bytes > limits.max_message_bytes {
                        return Err(AgentReadError::MessageBytes);
                    }
                    remaining_bytes = remaining_bytes
                        .checked_sub(bytes)
                        .ok_or(AgentReadError::MessageBytes)?;
                    *seq
                }
                AgentJournalEntry::Gap { from, through, .. }
                    if *from == first && from <= through =>
                {
                    *through
                }
                _ => return Err(AgentReadError::SequenceRange),
            };
        }
        if cursor != self.next || self.next > self.end {
            return Err(AgentReadError::SequenceRange);
        }
        if self.entries.is_empty() && self.next < self.end {
            return Err(AgentReadError::NoProgress);
        }
        match (&self.stderr, request.stderr_tail_bytes) {
            (None, 0) => Ok(()),
            (Some(tail), bytes) if bytes > 0 && tail.data.len() as u64 == bytes.min(tail.end) => {
                Ok(())
            }
            _ => Err(AgentReadError::DiagnosticTail),
        }
    }
}

/// One journal item. Message sequences start at one within each instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum AgentJournalEntry {
    Message {
        seq: u64,
        data: AgentMessage,
        /// Monotonic milliseconds since stdout capture began for this instance.
        #[serde(rename = "receivedMs")]
        received_ms: u64,
    },
    /// Unavailable inclusive interval `from..=through`.
    Gap {
        from: u64,
        through: u64,
        reason: AgentGapReason,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum AgentGapReason {
    /// These acknowledged entries have been released.
    Acknowledged,
    /// These journal entries have been lost. Reaching the backlog cap
    /// applies backpressure and never causes this gap.
    Lost,
}

/// Bounded diagnostic bytes, independent of stdout import and acknowledgement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentStderrTail {
    /// Total captured diagnostic bytes. `data` is the last
    /// `min(end, stderrTailBytes)` bytes at this position.
    pub end: u64,
    pub data: ByteChunk,
}

/// `agent/stop` initiates termination of the owned process tree using the
/// advertised termination mode. A retry observes the existing state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StopAgentParams {
    pub instance_id: AgentInstanceId,
}

/// `agent/stop` response. While `stopping`, use `agent/read` for the final
/// state and journal position. Stopping preserves journal and send receipts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StopAgentResponse {
    pub state: AgentInstanceState,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn message_decode_preserves_every_body_byte_and_rejects_multiline_input() {
        for bytes in [&b""[..], b"\x00\xff\r", br#"{"text":"a\nb"}"#] {
            let raw = ByteChunk::from(bytes);
            let encoded = serde_json::to_value(&raw).unwrap();
            let message: AgentMessage = serde_json::from_value(encoded.clone()).unwrap();
            assert_eq!(message.as_bytes(), bytes);
            assert_eq!(serde_json::to_value(message).unwrap(), encoded);
        }

        let multiline = ByteChunk::from(&b"a\nb"[..]);
        assert_eq!(
            AgentMessage::new(multiline.clone()).unwrap_err(),
            AgentMessageError::EmbeddedLineFeed
        );
        let params = json!({"instanceId":"one","operationId":"send-1","data":multiline});
        assert!(serde_json::from_value::<SendAgentParams>(params).is_err());
    }

    fn read_fixture() -> (ReadAgentParams, AgentLimits, ReadAgentResponse) {
        let request = ReadAgentParams {
            instance_id: AgentInstanceId::new("one").unwrap(),
            after: 9,
            ack: Some(8),
            max_entries: 3,
            wait_ms: 1000,
            stderr_tail_bytes: 0,
        };
        let limits = AgentLimits {
            max_message_bytes: 10,
            max_read_entries: 10,
            max_read_bytes: 12,
            max_unacknowledged_bytes: 1000,
            max_stderr_bytes: 64,
            stop_grace_ms: 100,
            read_lease_ms: 1_800_000,
            record_retention_ms: 604_800_000,
            unread_retention_ms: 2_592_000_000,
        };
        let page = serde_json::from_value(json!({
            "state": {"kind": "interrupted"},
            "entries": [
                {"kind": "gap", "from": 10, "through": 12, "reason": "lost"},
                {"kind": "message", "seq": 13, "receivedMs": 5, "data": "e30="}
            ],
            "next": 13,
            "end": 14
        }))
        .unwrap();
        (request, limits, page)
    }

    #[test]
    fn page_covers_every_position_with_a_message_or_an_explicit_gap() {
        let (request, limits, mut page) = read_fixture();
        assert_eq!(page.validate_for(&request, &limits), Ok(()));
        for (from, through) in [(9, 12), (11, 12), (10, 8), (10, 13), (10, u64::MAX)] {
            page.entries[0] = AgentJournalEntry::Gap {
                from,
                through,
                reason: AgentGapReason::Lost,
            };
            assert_eq!(
                page.validate_for(&request, &limits),
                Err(AgentReadError::SequenceRange)
            );
        }
        page.entries.clear();
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(AgentReadError::SequenceRange)
        );
        page.next = request.after;
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(AgentReadError::NoProgress)
        );
        page.end = request.after;
        assert_eq!(page.validate_for(&request, &limits), Ok(()));
    }

    #[test]
    fn page_respects_count_and_body_byte_limits() {
        let (mut request, mut limits, page) = read_fixture();
        request.max_entries = 1;
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(AgentReadError::TooManyEntries)
        );
        request.max_entries = 2;
        limits.max_message_bytes = 1;
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(AgentReadError::MessageBytes)
        );
        limits.max_message_bytes = 2;
        limits.max_read_bytes = 1;
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(AgentReadError::MessageBytes)
        );
        request.ack = Some(request.after + 1);
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(AgentReadError::RequestBounds)
        );
    }

    #[test]
    fn diagnostic_tail_is_separate_and_bounded_by_request_and_offset() {
        let (mut request, limits, mut page) = read_fixture();
        request.stderr_tail_bytes = 2;
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(AgentReadError::DiagnosticTail)
        );
        for (bytes, end, valid) in [
            (&b"ab"[..], 0, false),
            (b"abc", 5, false),
            (b"a", 5, false),
            (b"a", 1, true),
            (b"ab", 5, true),
        ] {
            page.stderr = Some(AgentStderrTail {
                data: ByteChunk::from(bytes),
                end,
            });
            assert_eq!(page.validate_for(&request, &limits).is_ok(), valid);
        }
        request.stderr_tail_bytes = 0;
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(AgentReadError::DiagnosticTail)
        );
    }
}
