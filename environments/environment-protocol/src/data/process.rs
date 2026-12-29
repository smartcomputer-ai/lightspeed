//! `process/*`: interactive processes read through byte-offset pages.
//!
//! A process runs in the ownership model advertised by `capabilities.process.tree`.
//! Its root's natural exit never sweeps that tree: what it left running is
//! reported in `leftovers` and keeps the environment's lifetime. Each
//! process has a daemon-owned cursor; a read without `after` starts there,
//! and the cursor advances to `next` only after the response frame was
//! written to the connection.
//!
//! A handle lives as long as the daemon does. The next daemon instance ends
//! the processes that were still running and answers their ids with
//! `notFound {daemonRestarted}`.

use serde::{Deserialize, Serialize};

#[cfg(feature = "schema")]
use crate::ids::GENERAL_ID_PATTERN;
use crate::{
    bytes::ByteChunk,
    data::exec::{
        CommandSpec, ExecState, ExitStatus, LeftoverReport, OutputPage, PtySize, ReturnOn,
        StoppedBy,
    },
    error::ProtocolError,
    ids::ProcessId,
    serde_util::is_false,
};

/// What to start: the `process/start` params without `read`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartProcessParams {
    pub process_id: ProcessId,
    pub command: CommandSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pty: Option<PtySize>,
}

impl StartProcessParams {
    /// The start that also answers the first read.
    pub fn and_read(self, read: FirstRead) -> StartAndReadProcessParams {
        StartAndReadProcessParams {
            read: Some(read),
            ..self.into()
        }
    }
}

impl From<StartProcessParams> for StartAndReadProcessParams {
    fn from(start: StartProcessParams) -> Self {
        let StartProcessParams {
            process_id,
            command,
            pty,
        } = start;
        Self {
            process_id,
            command,
            pty,
            read: None,
        }
    }
}

/// `process/start` params.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartAndReadProcessParams {
    /// Caller-chosen handle, reserved before any side effect: whatever a
    /// start answers, an id that is already in use (running, retained,
    /// remembered by a tombstone or from an earlier daemon instance) runs
    /// nothing. Without `read` that is `alreadyExists`.
    pub process_id: ProcessId,
    pub command: CommandSpec,
    /// Run under a PTY of this size. The PTY master is the input: `input`
    /// must then be `none` or `bytes`, and `process/write` is always
    /// accepted while the process runs. Requires
    /// `capabilities.process.pty`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pty: Option<PtySize>,
    /// Wait for the process and answer its first page with the start.
    ///
    /// It makes the start repeatable. A caller that lost the answer sends the
    /// same request again and gets the process that its first attempt
    /// started, with the output from the beginning. The command must be the
    /// same, apart from its variables; another one under the id is
    /// `alreadyExists`. An id whose process can no longer be read is
    /// `notFound` with reason `expired` or `daemonRestarted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<FirstRead>,
}

/// The first read of a process, made by its `process/start`. It starts at
/// offset 0 and otherwise works like a `process/read` with the same members,
/// with one difference: a settled exit that only a start answered still
/// counts as unread, because the caller may repeat the start.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FirstRead {
    /// Most `data` bytes to return, at most `limits.process.maxReadBytes`.
    pub max_bytes: u64,
    /// How long to wait after the start, at most `limits.maxWaitMs`.
    /// `$/cancelRequest` ends the wait early; the start is answered all the
    /// same.
    pub wait_ms: u64,
    pub return_on: ReturnOn,
}

/// `process/start` response, sent once the process runs, or once the wait of
/// `read` is over.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct StartProcessResponse {
    /// OS pid of the root process; a process group id only on POSIX. Never
    /// a durable identity or a Windows Job Object handle.
    pub pid: u32,
    /// The first page and the state. Present exactly when the request had
    /// `read`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<Box<ReadProcessResponse>>,
}

/// `process/read` params.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadProcessParams {
    pub process_id: ProcessId,
    /// Start offset. Absent: the daemon cursor, which this read advances to
    /// `next` once its response is written. Present: a non-consuming read
    /// that leaves the cursor alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    /// Start at `end - tailBytes` instead (clamped at 0). Non-consuming;
    /// excludes `after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail_bytes: Option<u64>,
    /// Acknowledge every byte before this offset first: the cursor moves to
    /// it (never backwards) whether or not this read's response arrives. A
    /// caller that tracks positions reads with `after` and acknowledges
    /// with `ack` for exactly-once delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ack: Option<u64>,
    /// Name the series of cursor reads that this one begins, such as those of
    /// one tool call. The cursor also moves for a response that was written to
    /// a connection that had already broken. So if the last series of this
    /// process has the same name, its responses were lost and it begins again:
    /// the cursor goes back to where it began. Reads that belong to the series
    /// leave the member out and go on from the cursor. Excludes `after`,
    /// `tailBytes` and `ack`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(
        feature = "schema",
        schemars(length(min = 1, max = 128), pattern(GENERAL_ID_PATTERN))
    )]
    pub series_id: Option<String>,
    /// Most `data` bytes to return, at most `limits.process.maxReadBytes`.
    /// 0 reads only the state.
    pub max_bytes: u64,
    /// How long to wait, at most `limits.maxWaitMs`. 0 polls.
    pub wait_ms: u64,
    pub return_on: ReturnOn,
}

/// `process/read` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ReadProcessResponse {
    pub output: OutputPage,
    pub state: ExecState,
    /// How the root ended; present once `state` is `exited`, unless `error`
    /// explains why it could not be observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<ExitStatus>,
    /// Set when the daemon stopped the process; absent on a natural exit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_by: Option<StoppedBy>,
    /// Infrastructure failure after start (output capture or wait failed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ProtocolError>,
    /// OS pid of the root process.
    pub pid: u32,
    /// Group members alive after the root exited, sampled when this
    /// response was built. Absent while running, when none remain, and on platforms without process enumeration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leftovers: Option<LeftoverReport>,
}

/// `process/write` params.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WriteProcessParams {
    pub process_id: ProcessId,
    /// Bytes for the process's input pipe or PTY.
    #[serde(default, skip_serializing_if = "ByteChunk::is_empty")]
    pub data: ByteChunk,
    /// Close the input after `data`: end of file on a pipe, `VEOF` on a
    /// POSIX PTY. A Windows terminal backend must refuse this with
    /// `capabilityUnavailable` if it cannot deliver EOF without killing the
    /// terminal. Applied only when every byte of `data` was accepted.
    #[serde(default, skip_serializing_if = "is_false")]
    pub close_input: bool,
}

/// `process/write` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct WriteProcessResponse {
    /// Leading bytes of `data` queued to the process's writer. Fewer than
    /// sent (possibly 0) means the input queue is full: resend the rest
    /// later.
    pub accepted_bytes: u64,
}

/// Semantic action delivered by `process/terminate`, using advertised mechanisms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum ProcessSignal {
    /// Request interruption; requires `capabilities.process.interrupt.pipe`
    /// or `.pty` for the handle's mode. POSIX delivers `SIGINT` to the foreground
    /// group. Windows requires a verified terminal mechanism; an unsupported
    /// request is `capabilityUnavailable`, not a forced kill. Records nothing.
    Interrupt,
    /// Stop the owned tree using `capabilities.process.termination`. POSIX
    /// sends `SIGTERM`, then `SIGKILL` after `terminateGraceMs`; `immediateKill`
    /// forces termination without a grace period. Records `stoppedBy: terminate`.
    Terminate,
    /// Force the owned tree to terminate. POSIX uses `SIGKILL`; Windows uses
    /// Job Object termination. Records `stoppedBy: kill`.
    Kill,
}

/// `process/terminate` params.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminateProcessParams {
    pub process_id: ProcessId,
    pub signal: ProcessSignal,
}

/// `process/terminate` response, sent once the signal was delivered (any
/// escalation continues in the background).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TerminateProcessResponse {
    /// True when the root process was still running when the signal was
    /// sent.
    #[serde(default, skip_serializing_if = "is_false")]
    pub running: bool,
}

/// `process/wait` params.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WaitProcessesParams {
    /// 1 to [`MAX_WAIT_PROCESSES`](crate::limits::MAX_WAIT_PROCESSES) ids.
    pub process_ids: Vec<ProcessId>,
    /// How long to wait while all of them run, at most `limits.maxWaitMs`. 0
    /// polls.
    pub wait_ms: u64,
}

/// `process/wait` response, sent as soon as one of the processes is no longer
/// running, or once `waitMs` is over: one entry per requested id, in request
/// order. Waiting is not reading: it neither moves a cursor nor starts the
/// retention that follows a complete read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct WaitProcessesResponse {
    /// Never empty.
    pub processes: Vec<ProcessWaitEntry>,
}

/// The state of one process in a `process/wait` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ProcessWaitEntry {
    Running {
        process_id: ProcessId,
    },
    /// The root exited and its output settled. The members mean what they
    /// mean in a `process/read` response.
    Exited {
        process_id: ProcessId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit: Option<ExitStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stopped_by: Option<StoppedBy>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<ProtocolError>,
    },
    /// The daemon has no such process: `notFound`, with reason `expired` or
    /// `daemonRestarted` for one that it knew.
    Error {
        process_id: ProcessId,
        error: ProtocolError,
    },
}

impl ProcessWaitEntry {
    pub fn process_id(&self) -> &ProcessId {
        match self {
            Self::Running { process_id }
            | Self::Exited { process_id, .. }
            | Self::Error { process_id, .. } => process_id,
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }
}
