//! Supervise a configured server over line-framed stdio. One `instanceId`
//! identifies one process tree and one journal, including after daemon restart.
//! The environment supplies the executable and arguments. The runtime can
//! supply bound credentials and interprets messages using the advertised driver.
//!
//! envd appends complete stdout lines to the durable journal before publishing
//! them. At its unacknowledged byte ceiling it applies backpressure. It must
//! still serve reads, acknowledgements and stop requests while stdout is
//! blocked. Oversized lines and an unterminated final line fail the instance,
//! leaving earlier entries readable. Stderr is drained separately into a
//! bounded tail.
//!
//! A running instance is held by a read lease: `server/read` and `server/send`
//! renew it, and an in-flight read holds it for its whole wait. After
//! `limits.server.readLeaseMs` without either, envd stops the instance as
//! `server/stop` would, so an abandoned harness cannot keep the environment
//! awake. A consumer that pauses longer must keep reading, for example with a
//! long-polling read. Every daemon exit, including an automatic upgrade,
//! stops running instances the same way before the daemon exits, so a daemon
//! restart ends live server processes. Instances that were still live when a
//! daemon died are `interrupted` at its next start.
//!
//! Start and send receipts live as long as the instance record, independently
//! of journal acknowledgements. A terminal instance whose journal has been
//! acknowledged through its end, or read through its end after it ended, is
//! retained for `limits.server.recordRetentionMs` from the end of the instance.
//! A journal never consumed to its end is retained for
//! `limits.server.unreadRetentionMs` from the end of the instance instead.
//! Then its journal, receipts and diagnostics are released together and a
//! tombstone remains for a while: requests for that ID return `notFound`
//! (`expired`), including attempts to start that ID again.
//!
//! A start either names its instance or asks for the instance of a key. A
//! keyed start is for callers that share one process without coordinating:
//! envd keeps at most one live instance per server and key, counts its
//! generations, and stops it after the start's idle window without a read or
//! send. Operation ids of keyed instances are scoped to the key across
//! generations, so a send repeated after the process was replaced is never
//! written to the new process.
//!
//! A journal is released by acknowledgement or by time. A consumer that
//! imports the stream durably acknowledges what it committed. Callers that
//! only pick their own responses out of a shared journal use timed release:
//! envd releases each entry `limits.server.timedRetentionMs` after it was
//! written and accepts no acknowledgement.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use thiserror::Error;

use crate::{
    bytes::ByteChunk,
    data::secret::SecretVariable,
    data::{
        exec::ExitStatus,
        platform::{ProcessTree, TerminationMode},
    },
    error::ProtocolError,
    ids::{ServerDriverId, ServerInstanceId, ServerKey, ServerName, ServerOperationId},
    metadata::DisplayName,
    paths::EnvironmentPath,
    serde_util::{is_false, is_zero_u64},
};

/// Configured servers on the environment. Each pair of `driver` and `name`
/// occurs at most once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
    pub servers: Vec<ServerDescriptor>,
    pub tree: ProcessTree,
    pub termination: TerminationMode,
}

/// Public identity of a server launch definition local to this environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ServerDescriptor {
    /// Driver the runtime uses to interpret messages: `acp` for an agent
    /// server, `mcp` for an MCP server.
    pub driver: ServerDriverId,
    /// Unique among the servers of one driver.
    pub name: ServerName,
    pub display_name: DisplayName,
}

/// Ceilings of `server/*`. Journal occupancy counts only unacknowledged
/// message bytes plus one LF per message. Acknowledging frees capacity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ServerLimits {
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
    /// A running instance with neither `server/read` nor `server/send` for this
    /// long is stopped. An in-flight read holds the lease while it waits.
    pub read_lease_ms: u64,
    /// How long a terminal, fully consumed instance remains readable before
    /// its record expires.
    pub record_retention_ms: u64,
    /// How long a terminal instance whose journal was never consumed to its
    /// end remains readable before its record expires. At least
    /// `recordRetentionMs`.
    pub unread_retention_ms: u64,
    /// Largest `idleStopMs` a keyed start accepts. Positive.
    pub max_idle_stop_ms: u64,
    /// How long an entry of a timed-release journal stays readable after it
    /// was written. Positive.
    pub timed_retention_ms: u64,
}

/// `server/start` reserves its instance durably before spawning. A change
/// to the local definition does not affect an existing reservation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartServerParams {
    /// With `name`, selects the launch definition. An unconfigured pair is
    /// `notFound` (`unknownServer`).
    pub driver: ServerDriverId,
    pub name: ServerName,
    pub instance: ServerInstanceSelection,
    /// How the instance's journal is released. A keyed start that finds a
    /// live instance must name that instance's mode.
    #[serde(default, skip_serializing_if = "JournalRelease::is_acknowledged")]
    pub release: JournalRelease,
    /// Absolute working directory. Absent uses the daemon's `defaultCwd`.
    /// A keyed start that finds a live instance does not change its directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<EnvironmentPath>,
    /// Variables supplied only to a newly launched process, over those of its
    /// launch definition. Existing instances keep their environment, so a
    /// repeated request may carry other variables than the first one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Secrets and plain files, supplied like `env`. No name is in both.
    /// Values are omitted from start receipts. Literal nonempty secrets are
    /// masked in stderr. A stdout frame containing one fails the instance
    /// before journaling. Plain file contents may appear in either stream.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_env: BTreeMap<String, SecretVariable>,
    /// The names of all variables this environment delivers as files, as in a
    /// command's `secretFiles`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_files: Option<Vec<String>>,
}

impl StartServerParams {
    /// A start that names its instance, with acknowledged release.
    pub fn named(
        driver: ServerDriverId,
        name: ServerName,
        instance_id: ServerInstanceId,
        cwd: Option<EnvironmentPath>,
    ) -> Self {
        Self {
            driver,
            name,
            instance: ServerInstanceSelection::Id { instance_id },
            release: JournalRelease::Acknowledged,
            cwd,
            env: BTreeMap::new(),
            secret_env: BTreeMap::new(),
            secret_files: None,
        }
    }
}

/// The environment variable in which envd gives a keyed instance its key.
/// The launch definition is the same for every key, so this is how a server
/// or its launch script tells the callers it serves apart, for example to
/// keep a directory of its own per key. It is absent from an instance started
/// by id, and a launch definition cannot set it.
pub const SERVER_KEY_ENV: &str = "LIGHTSPEED_SERVER_KEY";

/// Which instance a start addresses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "by", rename_all = "camelCase", deny_unknown_fields)]
pub enum ServerInstanceSelection {
    /// The caller names the instance. Repeating the same request returns the
    /// retained instance's current state, even after exit or daemon restart.
    /// Different input under the same ID is `failedPrecondition`
    /// (`serverInstanceIdInUse`). A new launch uses a fresh ID.
    #[serde(rename_all = "camelCase")]
    Id { instance_id: ServerInstanceId },
    /// envd keeps at most one live instance per server and key. The start
    /// returns it, or starts the next generation when none is live. A
    /// stopping instance is awaited first, so two generations never overlap.
    /// The process finds its key in the `LIGHTSPEED_SERVER_KEY` environment
    /// variable.
    #[serde(rename_all = "camelCase")]
    Key {
        key: ServerKey,
        /// Identifies this request. The response reports the `startId` that
        /// created the returned generation, so a caller can tell on any
        /// retry whether its own request started the process.
        start_id: ServerOperationId,
        /// The instance is stopped after this long without `server/read` or
        /// `server/send`, in place of `limits.server.readLeaseMs`. From 1 to
        /// `limits.server.maxIdleStopMs`. Fixed by the start that creates
        /// the generation.
        idle_stop_ms: u64,
        /// Return the live instance without starting a new generation. A
        /// configured server with no live instance returns `notFound` without
        /// a reason, distinct from an unconfigured server (`unknownServer`).
        #[serde(default, skip_serializing_if = "is_false")]
        reuse_only: bool,
    },
}

/// What releases journal entries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum JournalRelease {
    /// Only an acknowledgement on `server/read`.
    #[default]
    Acknowledged,
    /// Time: each entry `limits.server.timedRetentionMs` after it was
    /// written. A read with `ack` is `invalidParams`.
    Timed,
}

impl JournalRelease {
    pub fn is_acknowledged(&self) -> bool {
        *self == Self::Acknowledged
    }
}

/// `server/start` response. Instances still starting may report `starting`
/// when a concurrent retry observes their reservation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct StartServerResponse {
    pub state: ServerInstanceState,
    /// Present exactly for a keyed start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyed: Option<KeyedServerInstance>,
}

/// The instance a keyed start resolved to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct KeyedServerInstance {
    pub instance_id: ServerInstanceId,
    /// Counts the instances started for this server and key, from one.
    pub generation: u64,
    /// `startId` of the request that created this generation.
    pub started_by: ServerOperationId,
}

/// State of the supervised process tree. Terminal states have a settled
/// journal end, so readers can drain the tail after any termination.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ServerInstanceState {
    Starting {},
    Running {},
    Stopping {},
    /// Natural exit, after the owned tree and output have settled.
    Exited {
        exit: ExitStatus,
    },
    /// A stop has completed: `server/stop`, an expired read lease or a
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
pub struct ServerMessage(ByteChunk);

impl ServerMessage {
    pub fn new(data: ByteChunk) -> Result<Self, ServerMessageError> {
        if data.as_slice().contains(&b'\n') {
            return Err(ServerMessageError::EmbeddedLineFeed);
        }
        Ok(Self(data))
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ServerMessageError {
    #[error("server message contains a line feed")]
    EmbeddedLineFeed,
}

impl<'de> Deserialize<'de> for ServerMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(ByteChunk::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

/// `server/send` writes one complete line, including a final LF added by envd.
/// envd records the operation ID and message identity durably before touching
/// stdin. Concurrent sends with the same ID and data wait on that one write.
/// The same operation and data return the recorded outcome even if the
/// instance ended. Writes for distinct operations serialize whole lines.
/// Different bytes for a reserved operation are
/// `failedPrecondition` (`operationIdInUse`). A new send with closed stdin is
/// `failedPrecondition` (`inputClosed`). No replay writes to stdin again.
///
/// Operation IDs of a keyed instance are scoped to its server and key across
/// generations. A send whose operation is recorded on another generation
/// writes nothing and answers with that generation's receipt in `recordedOn`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SendServerParams {
    pub instance_id: ServerInstanceId,
    pub operation_id: ServerOperationId,
    pub data: ServerMessage,
}

/// `server/send` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SendServerResponse {
    pub outcome: ServerSendOutcome,
    /// The journal end of the receipt's instance when the operation was
    /// reserved, before its line was written. Output caused by the line has a
    /// later sequence, so a reader looking for a reply starts here.
    pub written_after: u64,
    /// Present when the operation is recorded on another generation of the
    /// addressed instance's key. `outcome` and `writtenAfter` then describe
    /// that instance, and nothing was written to the addressed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_on: Option<ServerInstanceId>,
    /// True when the operation was already recorded: this request wrote
    /// nothing and reports the earlier receipt. Exactly one request of an
    /// operation sees false, so callers can use an operation as a claim.
    #[serde(default, skip_serializing_if = "is_false")]
    pub replayed: bool,
}

/// What envd can establish about a single write to stdin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum ServerSendOutcome {
    /// The complete line reached the pipe. Execution is established by the
    /// harness protocol.
    Written,
    /// Complete delivery could not be established. If a partial frame may
    /// remain in the pipe, envd closes stdin before admitting another write.
    Unknown,
}

/// `server/read` returns journal entries after an explicit sequence. Under
/// acknowledged release only a supplied acknowledgement releases entries;
/// under timed release an acknowledgement is `invalidParams`. envd validates the request,
/// durably applies the acknowledgement, then waits. Cancelling the wait or
/// losing the response leaves a committed acknowledgement in effect. It is
/// safe to repeat the same acknowledgement. Re-reading a retained position
/// returns the same entries, up to the requested page limits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadServerParams {
    pub instance_id: ServerInstanceId,
    /// Last consumed sequence. Zero starts at the beginning. A cursor beyond
    /// the journal end is `invalidParams`.
    pub after: u64,
    /// Release every sequence through this position (inclusive) before
    /// reading. At most `after`. Repeated or older acknowledgements are no-ops.
    /// Acknowledge only after the consumer's durable import has committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ack: Option<u64>,
    /// 1 to `limits.server.maxReadEntries`, counting messages and gaps.
    pub max_entries: u32,
    /// Return once an entry is available, the instance is terminal or this
    /// wait expires; at most `limits.maxWaitMs`. Zero polls.
    pub wait_ms: u64,
    /// Include the last N diagnostic bytes, up to `limits.server.maxStderrBytes`.
    /// Zero omits diagnostics. This tail has its own position outside the journal.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub stderr_tail_bytes: u64,
}

/// `server/read` response for a single instance. Entries cover every sequence
/// from `after + 1` through `next` in order. A missing range is explicit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ReadServerResponse {
    pub state: ServerInstanceState,
    pub entries: Vec<ServerJournalEntry>,
    /// Last covered sequence. Equals `after` on an empty page.
    pub next: u64,
    /// Highest journal sequence, initially zero. Final in a terminal state.
    pub end: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<ServerStderrTail>,
}

/// A reply that cannot be safely imported or acknowledged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum ServerReadError {
    #[error("successful server read for an invalid acknowledgement or page limit")]
    RequestBounds,
    #[error("server journal page has inconsistent sequence positions")]
    SequenceRange,
    #[error("server journal page made no progress before the journal end")]
    NoProgress,
    #[error("server journal page exceeds the requested entry count")]
    TooManyEntries,
    #[error("server journal page exceeds its message or page byte limit")]
    MessageBytes,
    #[error("server diagnostic tail is inconsistent with its byte position or request")]
    DiagnosticTail,
}

impl ReadServerResponse {
    /// Check a page against the cursor and ceilings of the connection that
    /// returned it, before importing its records or acknowledging `next`.
    pub fn validate_for(
        &self,
        request: &ReadServerParams,
        limits: &ServerLimits,
    ) -> Result<(), ServerReadError> {
        if request.ack.is_some_and(|ack| ack > request.after)
            || request.max_entries == 0
            || request.max_entries > limits.max_read_entries
            || request.stderr_tail_bytes > limits.max_stderr_bytes
        {
            return Err(ServerReadError::RequestBounds);
        }
        if self.entries.len() > request.max_entries as usize {
            return Err(ServerReadError::TooManyEntries);
        }
        let mut cursor = request.after;
        let mut remaining_bytes = limits.max_read_bytes;
        for entry in &self.entries {
            let first = cursor
                .checked_add(1)
                .ok_or(ServerReadError::SequenceRange)?;
            cursor = match entry {
                ServerJournalEntry::Message { seq, data, .. } if *seq == first => {
                    let bytes = data.as_bytes().len() as u64;
                    if bytes > limits.max_message_bytes {
                        return Err(ServerReadError::MessageBytes);
                    }
                    remaining_bytes = remaining_bytes
                        .checked_sub(bytes)
                        .ok_or(ServerReadError::MessageBytes)?;
                    *seq
                }
                ServerJournalEntry::Gap { from, through, .. }
                    if *from == first && from <= through =>
                {
                    *through
                }
                _ => return Err(ServerReadError::SequenceRange),
            };
        }
        if cursor != self.next || self.next > self.end {
            return Err(ServerReadError::SequenceRange);
        }
        if self.entries.is_empty() && self.next < self.end {
            return Err(ServerReadError::NoProgress);
        }
        match (&self.stderr, request.stderr_tail_bytes) {
            (None, 0) => Ok(()),
            (Some(tail), bytes) if bytes > 0 && tail.data.len() as u64 == bytes.min(tail.end) => {
                Ok(())
            }
            _ => Err(ServerReadError::DiagnosticTail),
        }
    }
}

/// One journal item. Message sequences start at one within each instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ServerJournalEntry {
    Message {
        seq: u64,
        data: ServerMessage,
        /// Monotonic milliseconds since stdout capture began for this instance.
        #[serde(rename = "receivedMs")]
        received_ms: u64,
    },
    /// Unavailable inclusive interval `from..=through`.
    Gap {
        from: u64,
        through: u64,
        reason: ServerGapReason,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(extend("x-lightspeed-unknown-value" = "unknown")))]
#[serde(rename_all = "camelCase")]
pub enum ServerGapReason {
    /// These acknowledged entries have been released.
    Acknowledged,
    /// These entries of a timed-release journal are past their retention.
    Expired,
    /// These journal entries have been lost. Reaching the backlog cap
    /// applies backpressure and never causes this gap.
    Lost,
    /// A reason this side does not know yet. The entries cannot be returned.
    #[serde(other)]
    Unknown,
}

/// Bounded diagnostic bytes, independent of stdout import and acknowledgement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ServerStderrTail {
    /// Total captured diagnostic bytes. `data` is the last
    /// `min(end, stderrTailBytes)` bytes at this position.
    pub end: u64,
    pub data: ByteChunk,
}

/// `server/stop` initiates termination of the owned process tree using the
/// advertised termination mode. A retry observes the existing state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StopServerParams {
    pub instance_id: ServerInstanceId,
}

/// `server/stop` response. While `stopping`, use `server/read` for the final
/// state and journal position. Stopping preserves journal and send receipts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct StopServerResponse {
    pub state: ServerInstanceState,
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
            let message: ServerMessage = serde_json::from_value(encoded.clone()).unwrap();
            assert_eq!(message.as_bytes(), bytes);
            assert_eq!(serde_json::to_value(message).unwrap(), encoded);
        }

        let multiline = ByteChunk::from(&b"a\nb"[..]);
        assert_eq!(
            ServerMessage::new(multiline.clone()).unwrap_err(),
            ServerMessageError::EmbeddedLineFeed
        );
        let params = json!({"instanceId":"one","operationId":"send-1","data":multiline});
        assert!(serde_json::from_value::<SendServerParams>(params).is_err());
    }

    fn read_fixture() -> (ReadServerParams, ServerLimits, ReadServerResponse) {
        let request = ReadServerParams {
            instance_id: ServerInstanceId::new("one").unwrap(),
            after: 9,
            ack: Some(8),
            max_entries: 3,
            wait_ms: 1000,
            stderr_tail_bytes: 0,
        };
        let limits = ServerLimits {
            max_message_bytes: 10,
            max_read_entries: 10,
            max_read_bytes: 12,
            max_unacknowledged_bytes: 1000,
            max_stderr_bytes: 64,
            stop_grace_ms: 100,
            read_lease_ms: 1_800_000,
            record_retention_ms: 604_800_000,
            unread_retention_ms: 2_592_000_000,
            max_idle_stop_ms: 1_800_000,
            timed_retention_ms: 300_000,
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
            page.entries[0] = ServerJournalEntry::Gap {
                from,
                through,
                reason: ServerGapReason::Lost,
            };
            assert_eq!(
                page.validate_for(&request, &limits),
                Err(ServerReadError::SequenceRange)
            );
        }
        page.entries.clear();
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(ServerReadError::SequenceRange)
        );
        page.next = request.after;
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(ServerReadError::NoProgress)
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
            Err(ServerReadError::TooManyEntries)
        );
        request.max_entries = 2;
        limits.max_message_bytes = 1;
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(ServerReadError::MessageBytes)
        );
        limits.max_message_bytes = 2;
        limits.max_read_bytes = 1;
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(ServerReadError::MessageBytes)
        );
        request.ack = Some(request.after + 1);
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(ServerReadError::RequestBounds)
        );
    }

    #[test]
    fn diagnostic_tail_is_separate_and_bounded_by_request_and_offset() {
        let (mut request, limits, mut page) = read_fixture();
        request.stderr_tail_bytes = 2;
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(ServerReadError::DiagnosticTail)
        );
        for (bytes, end, valid) in [
            (&b"ab"[..], 0, false),
            (b"abc", 5, false),
            (b"a", 5, false),
            (b"a", 1, true),
            (b"ab", 5, true),
        ] {
            page.stderr = Some(ServerStderrTail {
                data: ByteChunk::from(bytes),
                end,
            });
            assert_eq!(page.validate_for(&request, &limits).is_ok(), valid);
        }
        request.stderr_tail_bytes = 0;
        assert_eq!(
            page.validate_for(&request, &limits),
            Err(ServerReadError::DiagnosticTail)
        );
    }
}
