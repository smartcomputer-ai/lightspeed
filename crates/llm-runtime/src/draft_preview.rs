//! Display-only previews of a native generation while its provider streams.
//!
//! Each adapter's stream loop hands visible text and reasoning deltas to a
//! [`DraftPreview`], which only buffers them in memory. A background writer
//! per generation publishes the buffer to the session draft store, merging
//! the text each item gained since its last write into one block.
//!
//! Nothing here can stall reading the provider stream, fail the generation or
//! cause a retry: the provider is already generating a paid response. A
//! preview whose writes fail, time out or fall behind is disabled with a
//! warning and the generation carries on without it. The committed context
//! entries still come from the provider's final result, and committing them
//! retires the drafts in the same transaction, so text still buffered when the
//! generation ends is dropped rather than written.
//!
//! Every generation streams from its provider, and the preview is the only
//! consumer of the deltas. When a stream breaks off before the provider's
//! terminal event, the attempt fails with a retryable error, the same
//! disposition as a non-streamed request whose connection drops: the attempt
//! is retried as a whole, nothing partial is committed, and there is no
//! non-streaming fallback.
//!
//! The draft store fences every write by attempt: a new attempt of the same
//! turn replaces the drafts of the previous one, and a write that arrives after
//! its turn committed, or after a newer attempt began, is ignored. A writer
//! that outlives its generation therefore never resurrects a preview.

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use harness::{
    LlmGenerationRequest,
    session::SessionId,
    storage::{
        DraftBlock, DraftItemKind, DraftSource, SESSION_DRAFT_MAX_ITEM_ID_BYTES,
        SESSION_DRAFT_MAX_ITEMS, SessionDraftStore, SessionStoreError,
    },
};
use thiserror::Error;
use tokio::sync::Notify;

/// Longest buffered text waits before the writer publishes it.
const FLUSH_INTERVAL: Duration = Duration::from_millis(250);
/// Buffered text that is published without waiting for the interval.
const FLUSH_BYTES: usize = 64 * 1024;
/// Text buffered while the writer is still busy with earlier writes, at which
/// the preview counts as fallen behind and is disabled.
const MAX_BACKLOG_BYTES: usize = 1024 * 1024;
/// Longest one draft store call may take before the preview is disabled.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// The preview of one provider attempt of one turn. Dropping it ends the
/// preview; the writer stops after the write it is doing.
pub struct DraftPreview {
    shared: Option<Arc<Shared>>,
}

impl DraftPreview {
    /// A preview that publishes nothing, for a generation nobody follows.
    pub fn disabled() -> Self {
        Self { shared: None }
    }

    /// Start previewing this attempt. Without a draft store the preview is
    /// inert and every push is a no-op.
    pub(crate) fn start(
        store: Option<&Arc<dyn SessionDraftStore>>,
        request: &LlmGenerationRequest,
        attempt: u32,
    ) -> Self {
        let Some(store) = store else {
            return Self::disabled();
        };
        let source = DraftSource::Native {
            run_id: request.run_id.as_u64(),
            turn_id: request.turn_id.as_u64(),
            attempt,
        };
        Self::publishing(store.clone(), request.session_id.clone(), source)
    }

    fn publishing(
        store: Arc<dyn SessionDraftStore>,
        session: SessionId,
        source: DraftSource,
    ) -> Self {
        let shared = Arc::new(Shared::default());
        tokio::spawn(publish(store, shared.clone(), session, source));
        Self {
            shared: Some(shared),
        }
    }

    /// Buffer a delta of the item `item_id`. An item keeps the kind of its
    /// first delta. Never waits for the draft store.
    pub(crate) fn push(&mut self, item_id: &str, kind: DraftItemKind, delta: &str) {
        let Some(shared) = &self.shared else {
            return;
        };
        let pushed = shared.buffer().push(item_id, kind, delta);
        match pushed {
            Pushed::Buffered => {}
            Pushed::Wake => shared.wake.notify_one(),
            Pushed::Inactive => self.shared = None,
            Pushed::FellBehind => {
                tracing::warn!(
                    backlog_bytes = MAX_BACKLOG_BYTES,
                    "generation draft writes fell behind the provider stream; preview disabled"
                );
                shared.wake.notify_one();
                self.shared = None;
            }
        }
    }
}

impl Drop for DraftPreview {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.take() {
            shared.buffer().close();
            shared.wake.notify_one();
        }
    }
}

#[derive(Default)]
struct Shared {
    buffer: Mutex<Buffer>,
    wake: Notify,
}

impl Shared {
    fn buffer(&self) -> std::sync::MutexGuard<'_, Buffer> {
        // The buffer holds only display text; a panic elsewhere must not
        // take the generation down with it.
        self.buffer.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Open,
    /// The generation ended; buffered text is dropped.
    Closed,
    Disabled,
}

#[derive(Debug, PartialEq, Eq)]
enum Pushed {
    Buffered,
    /// The writer should look at the buffer now.
    Wake,
    /// The preview has ended; stop pushing.
    Inactive,
    FellBehind,
}

#[derive(Debug, Default)]
struct Buffer {
    items: Vec<PendingItem>,
    positions: HashMap<String, usize>,
    /// Bytes buffered since the writer last took the buffer.
    pending: usize,
    state: State,
}

#[derive(Debug)]
struct PendingItem {
    id: String,
    kind: DraftItemKind,
    /// Byte offset at which `text` starts in the item.
    offset: u64,
    text: String,
}

impl Buffer {
    fn push(&mut self, item_id: &str, kind: DraftItemKind, delta: &str) -> Pushed {
        if self.state != State::Open {
            return Pushed::Inactive;
        }
        if delta.is_empty() {
            return Pushed::Buffered;
        }
        let position = match self.positions.get(item_id) {
            Some(position) => *position,
            // The draft store refuses items past these bounds; skipping the
            // item keeps the preview of the others.
            None if self.items.len() >= SESSION_DRAFT_MAX_ITEMS
                || item_id.is_empty()
                || item_id.len() > SESSION_DRAFT_MAX_ITEM_ID_BYTES =>
            {
                return Pushed::Buffered;
            }
            None => {
                self.positions.insert(item_id.to_owned(), self.items.len());
                self.items.push(PendingItem {
                    id: item_id.to_owned(),
                    kind,
                    offset: 0,
                    text: String::new(),
                });
                self.items.len() - 1
            }
        };
        self.items[position].text.push_str(delta);
        let before = self.pending;
        self.pending += delta.len();
        if self.pending > MAX_BACKLOG_BYTES {
            self.disable();
            return Pushed::FellBehind;
        }
        if before == 0 || (before < FLUSH_BYTES && self.pending >= FLUSH_BYTES) {
            Pushed::Wake
        } else {
            Pushed::Buffered
        }
    }

    /// Whether the writer should publish without waiting for the interval.
    fn ready(&self) -> bool {
        self.state != State::Open || self.pending >= FLUSH_BYTES
    }

    /// One block per item that gained text, in the order items first
    /// appeared. `None` once the preview has ended.
    fn take(&mut self) -> Option<Vec<DraftBlock>> {
        if self.state != State::Open {
            return None;
        }
        self.pending = 0;
        let blocks = self
            .items
            .iter_mut()
            .filter(|item| !item.text.is_empty())
            .map(|item| {
                let text = std::mem::take(&mut item.text);
                let offset = item.offset;
                item.offset += text.len() as u64;
                DraftBlock {
                    item_id: item.id.clone(),
                    kind: item.kind,
                    offset,
                    text,
                }
            })
            .collect();
        Some(blocks)
    }

    fn close(&mut self) {
        if self.state == State::Open {
            self.state = State::Closed;
        }
        self.items.clear();
    }

    fn disable(&mut self) {
        self.state = State::Disabled;
        self.items.clear();
    }

    fn is_open(&self) -> bool {
        self.state == State::Open
    }
}

#[derive(Debug, Error)]
enum PreviewWriteError {
    #[error(transparent)]
    Store(#[from] SessionStoreError),
    #[error("the draft store did not answer within {0:?}")]
    TimedOut(Duration),
}

async fn bounded(
    write: impl Future<Output = Result<(), SessionStoreError>>,
) -> Result<(), PreviewWriteError> {
    tokio::time::timeout(WRITE_TIMEOUT, write)
        .await
        .map_err(|_| PreviewWriteError::TimedOut(WRITE_TIMEOUT))?
        .map_err(PreviewWriteError::from)
}

/// The background writer of one preview. Starting the attempt comes first
/// and always runs, so a retry replaces the previous attempt's drafts even
/// when it streams no text. A start that fails is tried once more after one
/// flush interval: until a newer attempt starts, followers keep seeing the
/// abandoned attempt's text.
async fn publish(
    store: Arc<dyn SessionDraftStore>,
    shared: Arc<Shared>,
    session: SessionId,
    source: DraftSource,
) {
    let disable = |error: PreviewWriteError| {
        shared.buffer().disable();
        tracing::warn!(%error, %session, "could not publish generation draft; preview disabled");
    };
    if bounded(store.begin_draft_attempt(&session, &source))
        .await
        .is_err()
    {
        tokio::time::sleep(FLUSH_INTERVAL).await;
        if let Err(error) = bounded(store.begin_draft_attempt(&session, &source)).await {
            return disable(error);
        }
    }
    let mut first_flush = true;
    loop {
        shared.wake.notified().await;
        if !first_flush && !shared.buffer().ready() {
            // Publish the first text immediately, then batch subsequent deltas.
            let _ = tokio::time::timeout(FLUSH_INTERVAL, shared.wake.notified()).await;
        }
        let Some(blocks) = shared.buffer().take() else {
            return;
        };
        first_flush = false;
        for block in blocks {
            if !shared.buffer().is_open() {
                return;
            }
            if let Err(error) = bounded(store.append_draft(&session, &source, block)).await {
                return disable(error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use harness::{
        session::SessionPosition,
        storage::{DraftSnapshot, ExternalImportCommit, ExternalImportState},
    };

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Call {
        Begin(DraftSource),
        Append(DraftBlock),
    }

    /// Records native draft writes; appends fail when `fail_appends` is set,
    /// and the first `failed_begins` begins fail.
    #[derive(Default)]
    struct RecordingStore {
        calls: Mutex<Vec<Call>>,
        fail_appends: bool,
        failed_begins: Mutex<usize>,
    }

    impl RecordingStore {
        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SessionDraftStore for RecordingStore {
        async fn begin_draft_attempt(
            &self,
            _session: &SessionId,
            source: &DraftSource,
        ) -> Result<(), SessionStoreError> {
            self.calls.lock().unwrap().push(Call::Begin(source.clone()));
            let mut failed = self.failed_begins.lock().unwrap();
            if *failed > 0 {
                *failed -= 1;
                return Err(SessionStoreError::Store {
                    message: "lock timeout".to_owned(),
                });
            }
            Ok(())
        }

        async fn append_draft(
            &self,
            _session: &SessionId,
            _source: &DraftSource,
            block: DraftBlock,
        ) -> Result<(), SessionStoreError> {
            self.calls.lock().unwrap().push(Call::Append(block));
            if self.fail_appends {
                return Err(SessionStoreError::DataRejected {
                    message: "unavailable".to_owned(),
                });
            }
            Ok(())
        }

        async fn draft_snapshot(
            &self,
            _session: &SessionId,
        ) -> Result<DraftSnapshot, SessionStoreError> {
            unreachable!("previews only write")
        }

        async fn external_import_state(
            &self,
            _session: &SessionId,
            _instance_id: &str,
        ) -> Result<ExternalImportState, SessionStoreError> {
            unreachable!("previews only write")
        }

        async fn commit_external_import(
            &self,
            _session: &SessionId,
            _commit: ExternalImportCommit,
        ) -> Result<Option<SessionPosition>, SessionStoreError> {
            unreachable!("previews only write")
        }

        async fn read_external_import_item(
            &self,
            _session: &SessionId,
            _instance_id: &str,
            _item_id: &str,
            _offset: u64,
            _limit: usize,
        ) -> Result<Vec<u8>, SessionStoreError> {
            unreachable!("previews only write")
        }
    }

    fn source() -> DraftSource {
        DraftSource::Native {
            run_id: 1,
            turn_id: 2,
            attempt: 3,
        }
    }

    fn preview(store: &Arc<RecordingStore>) -> DraftPreview {
        DraftPreview::publishing(store.clone(), SessionId::new("session-a"), source())
    }

    /// Waits past one flush interval so the writer has published.
    async fn settle() {
        tokio::time::sleep(FLUSH_INTERVAL * 2).await;
    }

    fn text(item_id: &str, offset: u64, text: &str) -> Call {
        Call::Append(DraftBlock {
            item_id: item_id.to_owned(),
            kind: DraftItemKind::Assistant,
            offset,
            text: text.to_owned(),
        })
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn the_writer_publishes_initial_text_immediately_and_batches_following_deltas() {
        let store = Arc::new(RecordingStore::default());
        let mut preview = preview(&store);
        preview.push("a", DraftItemKind::Assistant, "Hé");
        preview.push("a", DraftItemKind::Assistant, "llo");
        tokio::time::sleep(FLUSH_INTERVAL / 2).await;
        let initial = vec![Call::Begin(source()), text("a", 0, "Héllo")];
        assert_eq!(store.calls(), initial);
        preview.push("a", DraftItemKind::Assistant, "!");
        preview.push("a", DraftItemKind::Assistant, "?");
        tokio::time::sleep(FLUSH_INTERVAL / 2).await;
        assert_eq!(store.calls(), initial);
        settle().await;
        assert_eq!(
            store.calls(),
            vec![
                Call::Begin(source()),
                text("a", 0, "Héllo"),
                text("a", 6, "!?"),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_write_disables_the_preview_and_pushes_stay_harmless() {
        let store = Arc::new(RecordingStore {
            fail_appends: true,
            ..RecordingStore::default()
        });
        let mut preview = preview(&store);
        preview.push("a", DraftItemKind::Assistant, "first");
        settle().await;
        preview.push("a", DraftItemKind::Assistant, "second");
        settle().await;
        assert_eq!(
            store.calls(),
            vec![Call::Begin(source()), text("a", 0, "first")]
        );
        assert!(preview.shared.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_begin_is_tried_once_more_before_the_preview_gives_up() {
        let store = Arc::new(RecordingStore {
            failed_begins: Mutex::new(1),
            ..RecordingStore::default()
        });
        let mut retried = preview(&store);
        retried.push("a", DraftItemKind::Assistant, "late");
        settle().await;
        settle().await;
        assert_eq!(
            store.calls(),
            vec![
                Call::Begin(source()),
                Call::Begin(source()),
                text("a", 0, "late"),
            ]
        );

        let store = Arc::new(RecordingStore {
            failed_begins: Mutex::new(2),
            ..RecordingStore::default()
        });
        let mut preview = preview(&store);
        settle().await;
        preview.push("a", DraftItemKind::Assistant, "never");
        settle().await;
        assert_eq!(
            store.calls(),
            vec![Call::Begin(source()), Call::Begin(source())]
        );
        assert!(preview.shared.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ending_the_generation_drops_unpublished_text() {
        let store = Arc::new(RecordingStore::default());
        let mut preview = preview(&store);
        preview.push("a", DraftItemKind::Assistant, "unsent");
        drop(preview);
        settle().await;
        assert_eq!(store.calls(), vec![Call::Begin(source())]);
    }

    #[test]
    fn buffer_merges_deltas_per_item_and_advances_offsets() {
        let mut buffer = Buffer::default();
        assert_eq!(
            buffer.push("a", DraftItemKind::Assistant, "Hé"),
            Pushed::Wake
        );
        assert_eq!(
            buffer.push("r", DraftItemKind::Reasoning, "why"),
            Pushed::Buffered
        );
        assert_eq!(
            buffer.push("a", DraftItemKind::Assistant, "llo"),
            Pushed::Buffered
        );
        let blocks = buffer.take().unwrap();
        assert_eq!(
            blocks,
            vec![
                DraftBlock {
                    item_id: "a".into(),
                    kind: DraftItemKind::Assistant,
                    offset: 0,
                    text: "Héllo".into(),
                },
                DraftBlock {
                    item_id: "r".into(),
                    kind: DraftItemKind::Reasoning,
                    offset: 0,
                    text: "why".into(),
                },
            ]
        );
        assert_eq!(
            buffer.push("a", DraftItemKind::Assistant, "!"),
            Pushed::Wake
        );
        let blocks = buffer.take().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!((blocks[0].offset, blocks[0].text.as_str()), (6, "!"));
    }

    #[test]
    fn a_full_buffer_wakes_the_writer_before_the_interval() {
        let mut buffer = Buffer::default();
        let half = "x".repeat(FLUSH_BYTES / 2);
        assert_eq!(
            buffer.push("a", DraftItemKind::Assistant, &half),
            Pushed::Wake
        );
        assert!(!buffer.ready());
        assert_eq!(
            buffer.push("a", DraftItemKind::Assistant, &half),
            Pushed::Wake
        );
        assert!(buffer.ready());
    }

    #[test]
    fn a_backlog_the_writer_cannot_drain_disables_the_preview() {
        let mut buffer = Buffer::default();
        let chunk = "x".repeat(FLUSH_BYTES);
        let mut pushed = Pushed::Buffered;
        for _ in 0..=(MAX_BACKLOG_BYTES / FLUSH_BYTES) {
            pushed = buffer.push("a", DraftItemKind::Assistant, &chunk);
        }
        assert_eq!(pushed, Pushed::FellBehind);
        assert_eq!(buffer.take(), None);
        assert_eq!(
            buffer.push("a", DraftItemKind::Assistant, "late"),
            Pushed::Inactive
        );
    }

    #[test]
    fn items_past_the_store_limits_are_skipped() {
        let mut buffer = Buffer::default();
        for index in 0..SESSION_DRAFT_MAX_ITEMS {
            buffer.push(&format!("item-{index}"), DraftItemKind::Assistant, "x");
        }
        buffer.push("one-too-many", DraftItemKind::Assistant, "x");
        buffer.push(
            &"i".repeat(SESSION_DRAFT_MAX_ITEM_ID_BYTES + 1),
            DraftItemKind::Assistant,
            "x",
        );
        let blocks = buffer.take().unwrap();
        assert_eq!(blocks.len(), SESSION_DRAFT_MAX_ITEMS);
        assert!(
            blocks
                .iter()
                .all(|block| block.item_id.starts_with("item-"))
        );
    }

    #[test]
    fn a_closed_preview_drops_buffered_text() {
        let mut buffer = Buffer::default();
        buffer.push("a", DraftItemKind::Assistant, "unsent");
        buffer.close();
        assert!(buffer.ready());
        assert_eq!(buffer.take(), None);
    }
}
