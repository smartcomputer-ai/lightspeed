//! A session's durable transcript cursor and its replaceable live drafts.
//!
//! One follow connection is one ordered stream. Each connection starts with no drafts, and
//! every frame describes the session at its `through` cursor: apply the frame's events, then
//! its draft changes, before rendering. A draft whose item the frame's events commit is
//! removed in the same frame, so a committed item and its draft are never both live.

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

/// Identity of one live item within a follow connection.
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

/// A live item: text a run is still producing, shown until a committed event replaces it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionDraftItemView {
    #[serde(flatten)]
    pub key: SessionDraftKey,
    pub kind: SessionDraftKind,
    /// For a tool draft, the `callId` of the committed tool call whose output it shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// The item's text from its first byte. Appends may still extend it.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SessionDraftChange {
    /// Add an item at the end of the live list, or replace an existing item's text in place.
    Put { item: SessionDraftItemView },
    /// Extend an existing item's text.
    Append {
        #[serde(flatten)]
        key: SessionDraftKey,
        text: String,
    },
    Remove {
        #[serde(flatten)]
        key: SessionDraftKey,
    },
}

/// One applicable follow frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionFollowUpdate {
    /// Consecutive durable events after the previous frame, possibly none.
    pub events: Vec<SessionEventView>,
    /// Durable cursor after this frame.
    pub through: EventCursor,
    /// Applied after the events, in order.
    pub drafts: Vec<SessionDraftChange>,
}

/// An update whose single durable event, the one after `after`, exceeds the frame limit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionFollowRead {
    pub after: EventCursor,
    /// Applied after the event, in order.
    pub drafts: Vec<SessionDraftChange>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "method", content = "params")]
pub enum SessionFollowNotification {
    #[serde(rename = "session/follow/update")]
    Update(SessionFollowUpdate),
    /// Read the event using session/events/read with this after cursor and limit 1, then
    /// apply it and the draft changes as one update through `after + 1`.
    #[serde(rename = "session/follow/read")]
    Read(SessionFollowRead),
}

pub const SESSION_FOLLOW_NOTIFICATIONS: &[&str] = &["session/follow/update", "session/follow/read"];
