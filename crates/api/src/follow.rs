//! A session's durable transcript cursor and its replaceable live drafts.

use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionFollowParams {
    pub session_id: SessionId,
    /// Last durable sequence applied. Omission starts at the beginning of history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionDraftKind {
    Assistant,
    Reasoning,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionDraftKey {
    pub run_id: RunId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub item_id: String,
    /// Provider attempt or environment agent instance owning the item.
    pub generation: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionDraftItemView {
    #[serde(flatten)]
    pub key: SessionDraftKey,
    pub kind: SessionDraftKind,
    pub text: String,
    /// Half-open UTF-8 byte range represented by text.
    pub start_offset: u64,
    pub end_offset: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SessionDraftChange {
    Put {
        item: SessionDraftItemView,
    },
    Append {
        #[serde(flatten)]
        key: SessionDraftKey,
        /// Append text at this byte offset and discard bytes before startOffset.
        from_offset: u64,
        text: String,
        start_offset: u64,
        end_offset: u64,
    },
    Remove {
        #[serde(flatten)]
        key: SessionDraftKey,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionFollowSnapshot {
    /// Every durable event through this head precedes this frame.
    pub head: EventCursor,
    pub revision: u64,
    /// Complete ordered replacement for previously observed live items. Each text starts at
    /// byte zero. Long items continue in bounded append deltas at the same revision.
    pub items: Vec<SessionDraftItemView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "method", content = "params", rename_all_fields = "camelCase")]
pub enum SessionFollowNotification {
    #[serde(rename = "session/follow/events")]
    Events {
        /// Consecutive durable events, immediately applicable in order.
        events: Vec<SessionEventView>,
        through: EventCursor,
    },
    /// A single durable event exceeds the frame limit. Apply it using session/events/read
    /// with this after cursor and limit 1 before processing the following frames.
    #[serde(rename = "session/follow/read")]
    Read {
        after: EventCursor,
        through: EventCursor,
    },
    #[serde(rename = "session/follow/snapshot")]
    Snapshot(SessionFollowSnapshot),
    #[serde(rename = "session/follow/delta")]
    Delta {
        head: EventCursor,
        /// Reconnect from the last applied durable cursor if this revision is missing.
        from_revision: u64,
        revision: u64,
        changes: Vec<SessionDraftChange>,
    },
}

pub const SESSION_FOLLOW_NOTIFICATIONS: &[&str] = &[
    "session/follow/events",
    "session/follow/read",
    "session/follow/snapshot",
    "session/follow/delta",
];
