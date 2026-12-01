//! Live session display state, and the durable import state of external
//! agents. Committed session entries remain authoritative.
use super::SessionStoreError;
use crate::session::{SessionId, SessionPosition, UncommittedStoredEvent};
use async_trait::async_trait;

/// Maximum simultaneously visible items per session.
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

/// Most open items one external agent instance's import may hold.
pub const EXTERNAL_IMPORT_MAX_ITEMS: usize = 2 * SESSION_DRAFT_MAX_ITEMS;

/// Durable progress of importing one external agent instance's journal. It
/// holds the only copy of transcript items that are still open, so the live
/// preview items above stay disposable: emptying them loses no content.
#[derive(Clone, Debug, Default)]
pub struct ExternalImportState {
    /// Journal position committed through.
    pub cursor: u64,
    /// Session head after the last commit.
    pub head: Option<SessionPosition>,
    /// The importer's own checkpoint, opaque to the store. Null before the
    /// first commit.
    pub state: serde_json::Value,
    pub receipt: Option<ExternalImportReceipt>,
}

/// Identity of the last commit, so a retried commit returns its result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalImportReceipt {
    pub from: u64,
    pub expected_head: Option<SessionPosition>,
    pub sealed: bool,
}

/// One import transaction: open-item content, the checkpoint, the journal
/// cursor and any completed transcript events.
#[derive(Clone, Debug)]
pub struct ExternalImportCommit {
    pub run_id: Option<u64>,
    pub instance_id: String,
    /// Journal position the previous commit ended at.
    pub expected_cursor: u64,
    pub through: u64,
    /// The commit seals the run's open items; it need not advance the cursor.
    pub sealed: bool,
    pub expected_head: Option<SessionPosition>,
    /// Applied to the durable copy of open items, and mirrored best effort to
    /// the live preview for the visible kinds.
    pub mutations: Vec<DraftMutation>,
    pub state: serde_json::Value,
    pub events: Vec<UncommittedStoredEvent>,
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

    async fn external_import_state(
        &self,
        session: &SessionId,
        instance_id: &str,
    ) -> Result<ExternalImportState, SessionStoreError>;

    async fn commit_external_import(
        &self,
        session: &SessionId,
        commit: ExternalImportCommit,
    ) -> Result<Option<SessionPosition>, SessionStoreError>;

    /// Bytes of one open import item.
    async fn read_external_import_item(
        &self,
        session: &SessionId,
        instance_id: &str,
        item_id: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<u8>, SessionStoreError>;
}
