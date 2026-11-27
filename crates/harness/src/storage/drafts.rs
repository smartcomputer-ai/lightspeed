//! Live session display state. Committed session entries remain authoritative.
use super::SessionStoreError;
use crate::session::{SessionId, SessionPosition, UncommittedStoredEvent};
use async_trait::async_trait;

/// Maximum simultaneously visible items per session. Private staging has a separate quota.
pub const SESSION_DRAFT_MAX_ITEMS: usize = 32;
/// Maximum UTF-8 bytes per item in a snapshot or a follow catch-up chunk.
pub const SESSION_DRAFT_SNAPSHOT_BYTES: usize = 64 * 1024;
pub const SESSION_DRAFT_MAX_ITEM_ID_BYTES: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DraftSource {
    Native {
        run_id: u64,
        turn_id: u64,
        attempt: u32,
    },
    External {
        run_id: u64,
        instance_id: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftItemKind {
    Assistant,
    Reasoning,
    Tool,
    /// Private native material used only to assemble a committed item.
    Native,
}

/// One append at a UTF-8 byte offset within an item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftBlock {
    pub item_id: String,
    pub kind: DraftItemKind,
    pub offset: u64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftItemSnapshot {
    pub run_id: u64,
    pub turn_id: Option<u64>,
    /// Provider attempt for a core turn, or process instance for an external run.
    pub generation: String,
    pub item_id: String,
    pub kind: DraftItemKind,
    pub text: String,
    /// Inclusive byte offset of the retained snapshot text.
    pub start_offset: u64,
    pub end_offset: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftSnapshot {
    pub head: Option<SessionPosition>,
    pub revision: u64,
    pub items: Vec<DraftItemSnapshot>,
}

#[derive(Clone, Debug)]
pub enum DraftMutation {
    Append(DraftBlock),
    Retire { item_id: String },
}

#[derive(Clone, Debug)]
pub struct ExternalDraftPage {
    pub run_id: Option<u64>,
    pub instance_id: String,
    /// Exclusive lower journal position already acknowledged by the producer.
    pub expected_cursor: u64,
    pub through: u64,
    /// Flush outstanding items even when the journal cursor has not advanced.
    pub finalized: bool,
    pub expected_head: Option<SessionPosition>,
    pub mutations: Vec<DraftMutation>,
    pub checkpoint: serde_json::Value,
    pub events: Vec<UncommittedStoredEvent>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalDraftReceipt {
    /// Exclusive lower bound of the committed page.
    pub from: u64,
    pub through: u64,
    pub finalized: bool,
    pub head: Option<SessionPosition>,
}

#[derive(Clone, Debug, Default)]
pub struct ExternalDraftCheckpoint {
    pub cursor: u64,
    pub state: serde_json::Value,
    pub receipt: Option<ExternalDraftReceipt>,
}

#[async_trait]
pub trait SessionDraftStore: Send + Sync {
    async fn begin_draft_attempt(
        &self,
        session: &SessionId,
        source: &DraftSource,
    ) -> Result<(), SessionStoreError>;

    async fn append_draft(
        &self,
        session: &SessionId,
        source: &DraftSource,
        block: DraftBlock,
    ) -> Result<(), SessionStoreError>;

    async fn draft_snapshot(&self, session: &SessionId)
    -> Result<DraftSnapshot, SessionStoreError>;

    async fn external_draft_checkpoint(
        &self,
        session: &SessionId,
        instance_id: &str,
    ) -> Result<ExternalDraftCheckpoint, SessionStoreError>;

    async fn apply_external_draft_page(
        &self,
        session: &SessionId,
        page: ExternalDraftPage,
    ) -> Result<Option<SessionPosition>, SessionStoreError>;

    async fn read_external_draft(
        &self,
        session: &SessionId,
        instance_id: &str,
        item_id: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<u8>, SessionStoreError>;
}
