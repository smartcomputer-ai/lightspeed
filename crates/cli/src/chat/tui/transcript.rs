use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget, Wrap};

use crate::chat::protocol::{ChatDelta, ChatEvent, ChatProgressStatus, run_stats_summary};
use crate::chat::protocol::{ChatToolChainView, ChatTurn};
use crate::chat::tui::cell::{
    CellRenderState, ChatCell, ChatCellKind, ErrorCell, MessageCell, NoticeCell, ReasoningCell,
    RunCell, StartupHeaderCell, ToolChainCell,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TranscriptOptions {
    pub(crate) show_tool_details: bool,
    pub(crate) show_stats: bool,
}

#[derive(Debug)]
pub(crate) struct TranscriptState {
    options: TranscriptOptions,
    live_drafts: Vec<api::SessionDraftItemView>,
    cells: Vec<Box<dyn ChatCell>>,
    pending_history_cell_indices: Vec<usize>,
    emitted_history_cells: Vec<(String, String)>,
    active_cell: Option<Box<dyn ChatCell>>,
    activity: Option<RunCell>,
    active_cell_revision: u64,
    active_tool_chains: Option<Vec<ChatToolChainView>>,
    pending_user_messages: Vec<PendingUserMessage>,
    startup_header: Option<StartupHeaderCell>,
    startup_header_emitted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingUserMessage {
    id: String,
    content: String,
}

impl TranscriptState {
    pub(crate) fn set_startup_header(&mut self, fields: Vec<(String, String)>) {
        self.startup_header = Some(StartupHeaderCell::new(fields));
        self.startup_header_emitted = false;
    }

    pub(crate) fn new(options: TranscriptOptions) -> Self {
        Self {
            options,
            live_drafts: Vec::new(),
            cells: Vec::new(),
            pending_history_cell_indices: Vec::new(),
            emitted_history_cells: Vec::new(),
            active_cell: None,
            activity: None,
            active_cell_revision: 0,
            active_tool_chains: None,
            pending_user_messages: Vec::new(),
            startup_header: None,
            startup_header_emitted: false,
        }
    }

    pub(crate) fn apply_chat_event(&mut self, event: ChatEvent) {
        match event {
            ChatEvent::LiveDrafts { items: drafts } => self.live_drafts = drafts,
            ChatEvent::LiveDraftChanges { changes } => {
                for change in changes {
                    match change {
                        api::SessionDraftChange::Put { item } => {
                            if let Some(old) =
                                self.live_drafts.iter_mut().find(|d| d.key == item.key)
                            {
                                *old = item;
                            } else {
                                self.live_drafts.push(item);
                            }
                        }
                        api::SessionDraftChange::Remove { key } => {
                            self.live_drafts.retain(|d| d.key != key)
                        }
                        api::SessionDraftChange::Append {
                            key,
                            text,
                            start_offset,
                            end_offset,
                            ..
                        } => {
                            if let Some(item) = self.live_drafts.iter_mut().find(|d| d.key == key) {
                                item.text.push_str(&text);
                                let skip = start_offset.saturating_sub(item.start_offset) as usize;
                                if skip > 0 && item.text.is_char_boundary(skip) {
                                    item.text.drain(..skip);
                                }
                                item.start_offset = start_offset;
                                item.end_offset = end_offset;
                            }
                        }
                    }
                }
            }
            ChatEvent::Connected(_) => {}
            ChatEvent::SessionsListed { .. }
            | ChatEvent::SkillsListed { .. }
            | ChatEvent::ModelsListed { .. }
            | ChatEvent::SessionSelected(_) => {}
            ChatEvent::HistoryReset { session_id } => {
                self.startup_header = None;
                self.activity = None;
                self.cells.clear();
                self.live_drafts.clear();
                self.pending_history_cell_indices.clear();
                self.emitted_history_cells.clear();
                self.pending_user_messages.clear();
                self.active_cell = None;
                self.active_tool_chains = None;
                self.active_cell_revision = self.active_cell_revision.wrapping_add(1);
                self.push_committed_cell(Box::new(NoticeCell::new(
                    "history-reset",
                    format!("switched to session {}", short(&session_id)),
                )));
            }
            ChatEvent::TranscriptDelta(delta) => self.apply_delta(delta),
            ChatEvent::RunChanged(run) => match run.status {
                ChatProgressStatus::Queued | ChatProgressStatus::Running => {
                    if self.activity.is_none() {
                        self.activity = Some(RunCell::new(
                            "activity",
                            if run.status == ChatProgressStatus::Queued {
                                "queued"
                            } else {
                                "thinking"
                            },
                        ));
                    }
                }
                _ => self.activity = None,
            },
            ChatEvent::ApprovalsPending {
                run_id, approvals, ..
            } => {
                for approval in approvals {
                    self.push_committed_cell(Box::new(NoticeCell::new(
                        format!("approval:{}", approval.approval_id),
                        format!(
                            "approval required: {}\n/approve {}  or  /reject {} [note]",
                            crate::chat::protocol::approval_subject_text(&approval.subject),
                            approval.approval_id,
                            approval.approval_id
                        ),
                    )));
                }
                self.activity = Some(RunCell::new(
                    format!("active-run:{run_id}"),
                    "waiting for approval",
                ));
            }
            ChatEvent::ToolChainsChanged { chains, .. } => {
                if chains.is_empty() {
                    self.flush_terminal_active_tool_chains();
                    self.active_tool_chains = None;
                    if self
                        .active_cell
                        .as_ref()
                        .is_some_and(|cell| cell.kind() == ChatCellKind::ToolChain)
                    {
                        self.active_cell = None;
                        self.active_cell_revision = self.active_cell_revision.wrapping_add(1);
                    }
                } else {
                    let id = chains
                        .first()
                        .map(|chain| format!("active-tools:{}", chain.id))
                        .unwrap_or_else(|| "active-tools".to_string());
                    if self.active_tool_chains.as_ref().is_some_and(|previous| {
                        tool_chain_identity(previous) != tool_chain_identity(&chains)
                    }) {
                        self.flush_terminal_active_tool_chains();
                    }
                    self.active_tool_chains = Some(chains.clone());
                    self.active_cell = Some(Box::new(self.tool_cell(id, chains)));
                    self.active_cell_revision = self.active_cell_revision.wrapping_add(1);
                }
            }
            ChatEvent::CompactionsChanged { compactions, .. } => {
                if let Some(compaction) = compactions.last() {
                    self.replace_or_push_committed(Box::new(NoticeCell::new(
                        format!("compaction:{}", compaction.id),
                        format!("context compaction {:?}", compaction.status),
                    )));
                }
            }
            ChatEvent::StatusChanged(status) => {
                let label = match status.status.as_str() {
                    "thinking" | "planning" => Some("thinking"),
                    "working" | "running tools" | "finishing" => Some("working"),
                    "tool result received" | "tools complete" => Some(
                        if self
                            .active_tool_chains
                            .as_ref()
                            .is_some_and(|chains| !tool_chains_terminal(chains))
                        {
                            "working"
                        } else {
                            "thinking"
                        },
                    ),
                    "active" | "running" if self.activity.is_some() => return,
                    "active" | "running" => Some("thinking"),
                    "queued" => Some("queued"),
                    "waiting for approval" => Some("waiting for approval"),
                    "paused" => Some("paused"),
                    "cancelling" => Some("stopping"),
                    "idle" | "closed" | "cancelled" | "error" | "not loaded" => None,
                    _ => return,
                };
                self.activity = label.map(|label| RunCell::new("activity", label));
            }
            ChatEvent::Reconnecting { from, reason } => {
                self.replace_or_push_committed(Box::new(NoticeCell::new(
                    "journal-reconnecting",
                    format!("journal reconnecting from #{from}: {reason}"),
                )));
            }
            ChatEvent::Error(error) => {
                self.activity = None;
                let message = match error.action {
                    Some(action) => format!("{}\n{action}", error.message),
                    None => error.message,
                };
                self.replace_or_push_committed(Box::new(ErrorCell::new(
                    format!("error:{}", self.cells.len()),
                    message,
                )));
            }
        }
    }

    pub(crate) fn is_animating(&self) -> bool {
        self.activity.as_ref().is_some_and(RunCell::is_animating)
    }

    pub(crate) fn tick_animation(&mut self) {
        if let Some(activity) = self.activity.as_mut() {
            activity.tick();
        }
    }

    pub(crate) fn set_show_stats(&mut self, enabled: bool) {
        self.options.show_stats = enabled;
    }

    pub(crate) fn drain_pending_history_lines(&mut self, width: u16) -> Vec<Line<'static>> {
        let render_state = CellRenderState;
        let mut lines = Vec::new();
        if !self.startup_header_emitted
            && let Some(header) = &self.startup_header
        {
            lines.extend(header.display_lines(width, &render_state));
            self.startup_header_emitted = true;
        }
        let pending_indices = std::mem::take(&mut self.pending_history_cell_indices);
        for index in pending_indices {
            let Some(cell) = self.cells.get(index) else {
                continue;
            };
            if cell.kind() == ChatCellKind::RunStats && !self.options.show_stats {
                continue;
            }
            let fingerprint = (cell.id().to_string(), cell_fingerprint(cell.as_ref()));
            if self.is_emitted_history_cell(&fingerprint) {
                continue;
            }
            let cell_lines = cell.display_lines(width, &render_state);
            if cell_lines.is_empty() {
                continue;
            }
            lines.extend(cell_lines);
            self.emitted_history_cells.push(fingerprint);
        }
        lines
    }

    pub(crate) fn reflow_history_lines(&mut self, width: u16) -> Vec<Line<'static>> {
        let render_state = CellRenderState;
        let mut lines = Vec::new();
        if let Some(header) = &self.startup_header {
            lines.extend(header.display_lines(width, &render_state));
            self.startup_header_emitted = true;
        }
        self.pending_history_cell_indices.clear();
        self.emitted_history_cells.clear();
        for cell in &self.cells {
            if cell.kind() == ChatCellKind::RunStats && !self.options.show_stats {
                continue;
            }
            let cell_lines = cell.display_lines(width, &render_state);
            if cell_lines.is_empty() {
                continue;
            }
            self.emitted_history_cells
                .push((cell.id().to_string(), cell_fingerprint(cell.as_ref())));
            lines.extend(cell_lines);
        }
        lines
    }

    pub(crate) fn render(&self, area: Rect, buf: &mut Buffer) {
        let mut lines = Vec::new();
        let render_state = CellRenderState;
        for pending in &self.pending_user_messages {
            let cell = MessageCell::new(&pending.id, "user_pending", &pending.content);
            lines.extend(cell.display_lines(area.width, &render_state));
            lines.push(Line::default());
        }
        if let Some(active_cell) = self.active_cell.as_ref() {
            let _ = (
                active_cell.kind(),
                active_cell.desired_height(area.width, &render_state),
                active_cell.is_stream_continuation(),
            );
            lines.extend(active_cell.display_lines(area.width, &render_state));
        }
        for item in &self.live_drafts {
            lines.extend(draft_lines(item, area.width));
        }
        if let Some(activity) = &self.activity {
            lines.extend(activity.display_lines(area.width, &render_state));
        }
        let visible = visible_tail(lines, area.height);
        Paragraph::new(visible)
            .wrap(Wrap { trim: false })
            .render(area, buf);
    }

    pub(crate) fn desired_height(&self, width: u16) -> u16 {
        let render_state = CellRenderState;
        let mut height = u16::from(self.activity.is_some());
        for item in &self.live_drafts {
            height = height
                .saturating_add(u16::try_from(draft_lines(item, width).len()).unwrap_or(u16::MAX));
        }
        for pending in &self.pending_user_messages {
            let cell = MessageCell::new(&pending.id, "user_pending", &pending.content);
            height = height.saturating_add(cell.desired_height(width, &render_state));
            height = height.saturating_add(1);
        }
        if let Some(active_cell) = self.active_cell.as_ref() {
            height = height.saturating_add(active_cell.desired_height(width, &render_state));
        }
        height
    }

    fn apply_delta(&mut self, delta: ChatDelta) {
        match delta {
            ChatDelta::ReplaceTurns { turns, .. } => {
                let reconstructed = reconstructed_items(turns);
                self.cells.clear();
                self.pending_history_cell_indices.clear();
                self.pending_user_messages.clear();

                for (index, item) in reconstructed.iter().enumerate() {
                    match item {
                        ReconstructedItem::Message { id, role, content } => {
                            self.push_committed_cell_if_changed(Box::new(MessageCell::new(
                                id.clone(),
                                role.clone(),
                                content.clone(),
                            )));
                        }
                        ReconstructedItem::Usage { id, text } => {
                            self.push_committed_cell_if_changed(Box::new(NoticeCell::run_stats(
                                id.clone(),
                                text.clone(),
                            )));
                        }
                        ReconstructedItem::Reasoning { id, content } => {
                            self.push_committed_cell_if_changed(Box::new(ReasoningCell::new(
                                id.clone(),
                                content.clone(),
                            )));
                        }
                        ReconstructedItem::ToolChain { chain } => {
                            if self.reconcile_active_tool_chain(chain) {
                                if index + 1 < reconstructed.len()
                                    && self.flush_terminal_active_tool_chains()
                                {
                                    self.clear_tool_active_cell();
                                }
                            } else {
                                self.push_committed_cell_if_changed(Box::new(
                                    self.tool_cell(
                                        tool_history_cell_id(chain),
                                        vec![chain.clone()],
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
            ChatDelta::AppendMessage { message, .. } => {
                if message.role == "user_pending" {
                    self.pending_user_messages.push(PendingUserMessage {
                        id: message.id.clone(),
                        content: message.content.clone(),
                    });
                    return;
                } else if message.role == "user"
                    && let Some(index) = self
                        .pending_user_messages
                        .iter()
                        .position(|pending| pending.content == message.content)
                {
                    self.pending_user_messages.remove(index);
                }
                self.push_committed_cell(Box::new(MessageCell::new(
                    message.id,
                    message.role,
                    message.content,
                )));
            }
        }
    }

    fn push_committed_cell(&mut self, cell: Box<dyn ChatCell>) {
        self.push_tool_block_spacer_before(cell.as_ref());
        self.cells.push(cell);
        self.pending_history_cell_indices
            .push(self.cells.len().saturating_sub(1));
    }

    fn push_committed_cell_if_changed(&mut self, cell: Box<dyn ChatCell>) {
        let id = cell.id().to_string();
        let fingerprint = cell_fingerprint(cell.as_ref());
        let already_committed = self.is_emitted_history_cell(&(id, fingerprint));
        self.push_tool_block_spacer_before(cell.as_ref());
        self.cells.push(cell);
        if !already_committed {
            self.pending_history_cell_indices
                .push(self.cells.len().saturating_sub(1));
        }
    }

    fn push_tool_block_spacer_before(&mut self, next: &dyn ChatCell) {
        if next.kind() == ChatCellKind::ToolChain
            || !self
                .cells
                .last()
                .is_some_and(|cell| cell.kind() == ChatCellKind::ToolChain)
        {
            return;
        }

        let spacer = Box::new(NoticeCell::blank(format!(
            "tool-block-spacer-before:{}",
            next.id()
        )));
        let id = spacer.id().to_string();
        let fingerprint = cell_fingerprint(spacer.as_ref());
        let already_committed = self.is_emitted_history_cell(&(id, fingerprint));
        self.cells.push(spacer);
        if !already_committed {
            self.pending_history_cell_indices
                .push(self.cells.len().saturating_sub(1));
        }
    }

    fn replace_or_push_committed(&mut self, cell: Box<dyn ChatCell>) {
        if let Some(existing) = self
            .cells
            .iter_mut()
            .find(|existing| existing.id() == cell.id())
        {
            *existing = cell;
        } else {
            self.push_committed_cell(cell);
        }
    }

    fn is_emitted_history_cell(&self, fingerprint: &(String, String)) -> bool {
        self.emitted_history_cells
            .iter()
            .any(|emitted| emitted == fingerprint)
    }

    fn flush_terminal_active_tool_chains(&mut self) -> bool {
        let Some(chains) = self.active_tool_chains.take() else {
            return false;
        };
        if !tool_chains_terminal(&chains) {
            self.active_tool_chains = Some(chains);
            return false;
        }
        let id = chains
            .first()
            .map(tool_history_cell_id)
            .unwrap_or_else(|| "tools".to_string());
        self.push_committed_cell_if_changed(Box::new(self.tool_cell(id, chains)));
        true
    }

    fn reconcile_active_tool_chain(&mut self, chain: &ChatToolChainView) -> bool {
        let Some(active) = self.active_tool_chains.as_mut() else {
            return false;
        };
        let Some(slot) = active.iter_mut().find(|active| active.id == chain.id) else {
            return false;
        };
        *slot = chain.clone();
        let chains = active.clone();
        let id = chains
            .first()
            .map(|chain| format!("active-tools:{}", chain.id))
            .unwrap_or_else(|| "active-tools".to_string());
        self.active_cell = Some(Box::new(self.tool_cell(id, chains)));
        self.active_cell_revision = self.active_cell_revision.wrapping_add(1);
        true
    }

    fn clear_tool_active_cell(&mut self) {
        if self
            .active_cell
            .as_ref()
            .is_some_and(|cell| cell.kind() == ChatCellKind::ToolChain)
        {
            self.active_cell = None;
            self.active_cell_revision = self.active_cell_revision.wrapping_add(1);
        }
    }

    fn tool_cell(&self, id: impl Into<String>, chains: Vec<ChatToolChainView>) -> ToolChainCell {
        if self.options.show_tool_details {
            ToolChainCell::expanded(id, chains)
        } else {
            ToolChainCell::collapsed(id, chains)
        }
    }
}

impl Default for TranscriptState {
    fn default() -> Self {
        Self::new(TranscriptOptions::default())
    }
}

#[derive(Debug, Clone)]
enum ReconstructedItem {
    Message {
        id: String,
        role: String,
        content: String,
    },
    ToolChain {
        chain: ChatToolChainView,
    },
    Reasoning {
        id: String,
        content: String,
    },
    Usage {
        id: String,
        text: String,
    },
}

fn draft_lines(item: &api::SessionDraftItemView, width: u16) -> Vec<Line<'static>> {
    use crate::chat::tui::cell::{assistant_message_lines, reasoning_lines};
    // The terminal owns only its visible tail; earlier live bytes are retained
    // for reconciliation and the complete committed item goes into history.
    let text = &item.text[item
        .text
        .ceil_char_boundary(item.text.len().saturating_sub(8192))..];
    match item.kind {
        api::SessionDraftKind::Reasoning => reasoning_lines(text, width, true),
        api::SessionDraftKind::Assistant => assistant_message_lines(text, width),
        api::SessionDraftKind::Tool => {
            NoticeCell::new(&item.key.item_id, text).display_lines(width, &CellRenderState)
        }
    }
}

fn reconstructed_items(turns: Vec<ChatTurn>) -> Vec<ReconstructedItem> {
    let mut items = Vec::new();
    for turn in turns {
        let turn_id = turn.turn_id.clone();
        if let Some(user) = turn.user {
            items.push(ReconstructedItem::Message {
                id: format!("{turn_id}:user:{}", user.id),
                role: user.role,
                content: user.content,
            });
        }
        items.extend(
            turn.tool_chains
                .into_iter()
                .map(|chain| ReconstructedItem::ToolChain { chain }),
        );
        if let Some(reasoning) = turn.assistant_reasoning {
            items.push(ReconstructedItem::Reasoning {
                id: format!("{turn_id}:reasoning:{}", reasoning.id),
                content: reasoning.content,
            });
        }
        if turn.external_items.is_empty() {
            if let Some(assistant) = turn.assistant {
                items.push(ReconstructedItem::Message {
                    id: format!("{turn_id}:assistant:{}", assistant.id),
                    role: assistant.role,
                    content: assistant.content,
                });
            }
        } else {
            for item in turn.external_items {
                let id = format!("{turn_id}:external:{}", item.item_id);
                let mut content = item.text.unwrap_or_default();
                if item.text_truncated {
                    content.push('…');
                }
                use api::ExternalTranscriptItemKindView as Kind;
                match item.kind {
                    Kind::Reasoning => items.push(ReconstructedItem::Reasoning { id, content }),
                    Kind::Assistant => items.push(ReconstructedItem::Message {
                        id,
                        role: "assistant".into(),
                        content,
                    }),
                    Kind::ToolCall | Kind::ToolResult => {
                        let label = [item.title, item.status]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join(" · ");
                        let content = [label, content]
                            .into_iter()
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n");
                        items.push(ReconstructedItem::Message {
                            id,
                            role: "tool".into(),
                            content,
                        });
                    }
                }
            }
        }
        // Only finished runs: a running total would change and re-emit
        // into scrollback on every refresh.
        if let Some(text) = turn
            .run
            .as_ref()
            .filter(|run| {
                matches!(
                    run.status,
                    ChatProgressStatus::Succeeded
                        | ChatProgressStatus::Failed
                        | ChatProgressStatus::Cancelled
                )
            })
            .and_then(|run| run_stats_summary(&run.stats))
        {
            items.push(ReconstructedItem::Usage {
                id: format!("{turn_id}:stats"),
                text,
            });
        }
    }
    items
}

fn tool_chain_identity(chains: &[ChatToolChainView]) -> Option<&str> {
    chains.first().map(|chain| chain.id.as_str())
}

fn tool_history_cell_id(chain: &ChatToolChainView) -> String {
    format!("tools:{}", chain.id)
}

fn tool_chains_terminal(chains: &[ChatToolChainView]) -> bool {
    !chains.is_empty()
        && chains.iter().all(|chain| {
            matches!(
                chain.status,
                ChatProgressStatus::Succeeded
                    | ChatProgressStatus::Failed
                    | ChatProgressStatus::Cancelled
                    | ChatProgressStatus::Stale
            )
        })
}

fn cell_fingerprint(cell: &dyn ChatCell) -> String {
    cell.display_lines(u16::MAX, &CellRenderState)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

fn visible_tail(mut lines: Vec<Line<'static>>, height: u16) -> Vec<Line<'static>> {
    let height = usize::from(height);
    if lines.len() > height {
        lines.drain(..lines.len() - height);
    }
    lines
}

fn short(value: &str) -> String {
    value.get(..8).unwrap_or(value).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::protocol::{
        ChatMessageView, ChatReasoningView, ChatSessionSummary, ChatToolCallView,
        ChatToolChainView, ChatTurn,
    };

    #[test]
    fn sealed_external_reply_replaces_its_draft_and_enters_history_once() {
        let mut transcript = TranscriptState::new(Default::default());
        let mut item = api::ExternalTranscriptItemView {
            display: None,
            duration_ms: None,
            item_id: "reply".into(),
            kind: api::ExternalTranscriptItemKindView::Assistant,
            text: Some("complete reply".into()),
            text_ref: None,
            native_ref: None,
            native_id: None,
            title: None,
            status: None,
            text_truncated: false,
        };
        transcript.apply_chat_event(ChatEvent::LiveDrafts {
            items: vec![api::SessionDraftItemView {
                key: api::SessionDraftKey {
                    run_id: "run_1".into(),
                    turn_id: None,
                    item_id: item.item_id.clone(),
                    generation: "env".into(),
                },
                kind: api::SessionDraftKind::Assistant,
                text: "partial".into(),
                start_offset: 0,
                end_offset: 7,
            }],
        });
        assert!(transcript.drain_pending_history_lines(80).is_empty());
        assert!(transcript.desired_height(80) > 0);
        transcript.apply_chat_event(ChatEvent::LiveDrafts { items: vec![] });
        let mut turn = ChatTurn {
            turn_id: "run_1".into(),
            user: None,
            assistant_reasoning: None,
            run: None,
            tool_chains: vec![],
            assistant: Some(ChatMessageView {
                id: "fallback".into(),
                role: "assistant".into(),
                content: "complete reply".into(),
                ref_: None,
            }),
            external_items: vec![item.clone()],
        };
        item.kind = api::ExternalTranscriptItemKindView::Reasoning;
        item.item_id = "thought".into();
        item.text = Some("thinking".into());
        turn.external_items.insert(0, item);
        let history = ChatEvent::TranscriptDelta(ChatDelta::ReplaceTurns {
            session_id: "s".into(),
            turns: vec![turn],
        });
        transcript.apply_chat_event(history.clone());
        let committed = transcript
            .drain_pending_history_lines(80)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(committed.matches("complete reply").count(), 1);
        assert!(committed.contains("thinking"));
        assert!(!committed.contains("partial"));
        transcript.apply_chat_event(history);
        assert!(transcript.drain_pending_history_lines(80).is_empty());
    }

    fn test_tool_chain(id: &str, status: ChatProgressStatus) -> ChatToolChainView {
        ChatToolChainView {
            id: id.into(),
            title: "tools 1 calls".into(),
            status,
            reasoning: None,
            calls: vec![ChatToolCallView {
                id: format!("{id}:call"),
                tool_id: None,
                tool_name: "list_dir".into(),
                status,
                group_index: Some(1),
                parallel_safe: Some(true),
                resource_key: None,
                arguments_preview: Some(r#"{"path":"spec"}"#.into()),
                result_preview: (status == ChatProgressStatus::Succeeded)
                    .then(|| r#"{"ok":true}"#.into()),
                error: (status == ChatProgressStatus::Failed).then(|| "failed".into()),
                display: None,
            }],
            summary: Some("1 execution groups".into()),
        }
    }

    #[test]
    fn error_cells_show_recovery_actions() {
        let mut state = TranscriptState::default();
        state.apply_chat_event(ChatEvent::Error(crate::chat::protocol::ChatErrorView {
            message: "could not load transcript".into(),
            action: Some("use /refresh to retry".into()),
        }));
        let lines = state
            .drain_pending_history_lines(80)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(lines.contains("could not load transcript"));
        assert!(lines.contains("/refresh"));
    }

    #[test]
    fn confirmed_user_message_replaces_matching_pending_echo() {
        let mut state = TranscriptState::default();
        state.apply_chat_event(ChatEvent::TranscriptDelta(ChatDelta::AppendMessage {
            session_id: "s-1".into(),
            message: ChatMessageView {
                id: "local-user:1".into(),
                role: "user_pending".into(),
                content: "hello".into(),
                ref_: None,
            },
        }));
        state.apply_chat_event(ChatEvent::TranscriptDelta(ChatDelta::AppendMessage {
            session_id: "s-1".into(),
            message: ChatMessageView {
                id: "sha256:abc".into(),
                role: "user".into(),
                content: "hello".into(),
                ref_: Some("sha256:abc".into()),
            },
        }));

        assert!(state.pending_user_messages.is_empty());
        assert_eq!(state.cells.len(), 1);
        assert_eq!(state.cells[0].id(), "sha256:abc");
    }

    #[test]
    fn tool_progress_survives_run_refresh_and_activity_animates_without_events() {
        let mut state = TranscriptState::default();
        let run: crate::chat::protocol::ChatRunView = serde_json::from_value(serde_json::json!({
            "id":"run_7","run_seq":7,"lifecycle":"running","status":"running","provider":"fixture","model":"model-that-must-not-appear","input_refs":[],"started_at_ns":0,"updated_at_ns":0,"stats":{}
        })).unwrap();
        state.apply_chat_event(ChatEvent::RunChanged(run.clone()));
        assert!(state.is_animating());
        let before = state
            .activity
            .as_ref()
            .unwrap()
            .display_lines(80, &CellRenderState);
        state.tick_animation();
        let after = state
            .activity
            .as_ref()
            .unwrap()
            .display_lines(80, &CellRenderState);
        assert_ne!(before, after);
        assert!(after[0].to_string().contains("thinking"));
        assert!(!after[0].to_string().contains("run"));
        assert!(!after[0].to_string().contains("model"));

        for status in [ChatProgressStatus::Running, ChatProgressStatus::Succeeded] {
            state.apply_chat_event(ChatEvent::ToolChainsChanged {
                session_id: "s1".into(),
                chains: vec![test_tool_chain("run_7:batch_1", status)],
            });
            // Periodic snapshots repeat RunChanged while the model keeps working.
            state.apply_chat_event(ChatEvent::RunChanged(run.clone()));
            let cell = state.active_cell.as_ref().unwrap();
            assert_eq!(cell.kind(), ChatCellKind::ToolChain);
            let lines = cell
                .display_lines(80, &CellRenderState)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(lines.contains("list_dir"));
            assert!(!lines.contains("group"));
            assert!(!lines.contains("args"));
            let area = Rect::new(0, 0, 80, state.desired_height(80));
            let mut buffer = Buffer::empty(area);
            state.render(area, &mut buffer);
            let rows = (0..area.height)
                .map(|y| {
                    (0..area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>();
            let tool_row = rows
                .iter()
                .position(|row| row.contains("list_dir"))
                .unwrap();
            let thinking_row = rows
                .iter()
                .position(|row| row.contains("thinking"))
                .unwrap();
            assert!(tool_row < thinking_row, "{rows:?}");
            let clipped_area = Rect::new(0, 0, 80, 1);
            let mut clipped = Buffer::empty(clipped_area);
            state.render(clipped_area, &mut clipped);
            assert!(
                (0..80)
                    .map(|x| clipped[(x, 0)].symbol())
                    .collect::<String>()
                    .contains("thinking")
            );
            assert!(
                lines.contains(if status == ChatProgressStatus::Running {
                    "running"
                } else {
                    "done"
                }),
                "{lines}"
            );
        }
        let mut terminal = run;
        terminal.status = ChatProgressStatus::Succeeded;
        terminal.lifecycle = api::RunStatus::Completed;
        state.apply_chat_event(ChatEvent::RunChanged(terminal));
        assert!(!state.is_animating());
        assert!(state.activity.is_none());
    }

    #[test]
    fn startup_header_survives_history_projection_and_reflows_without_repeating() {
        let mut state = TranscriptState::default();
        state.set_startup_header(vec![
            ("Session".into(), "session_1790603263314_1".into()),
            ("Universe".into(), "development · deployment key".into()),
            (
                "Runtime".into(),
                "local development · http://localhost:18080/api/v1".into(),
            ),
        ]);
        state.apply_chat_event(ChatEvent::TranscriptDelta(ChatDelta::ReplaceTurns {
            session_id: "session_1790603263314_1".into(),
            turns: vec![],
        }));
        let lines = state.drain_pending_history_lines(100);
        assert_eq!(lines[0].to_string(), "");
        assert_eq!(lines[1].to_string(), ">> Lightspeed");
        let text = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for expected in [
            ">> Lightspeed",
            "session_1790603263314_1",
            "local development",
            "development · deployment key",
            "/help",
            "/status",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(!text.contains("world gateway"));
        assert!(!text.contains("Model"));
        assert!(!text.contains("Lightspeed v"));
        assert!(text.find("Session").unwrap() < text.find("Universe").unwrap());
        assert!(text.find("Universe").unwrap() < text.find("Runtime").unwrap());
        assert!(state.drain_pending_history_lines(100).is_empty());
        let narrow = state.reflow_history_lines(32);
        assert!(narrow.iter().all(|line| line.width() <= 32));
        assert_eq!(narrow[0].to_string(), "");
        assert_eq!(narrow[1].to_string(), ">> Lightspeed");
        assert!(state.drain_pending_history_lines(32).is_empty());
        state.apply_chat_event(ChatEvent::HistoryReset {
            session_id: "another-session".into(),
        });
        assert!(
            !state
                .reflow_history_lines(100)
                .iter()
                .any(|line| line.to_string().contains("session_1790603263314_1"))
        );
    }

    #[test]
    fn session_selected_does_not_emit_transcript_notice() {
        let mut state = TranscriptState::default();
        state.apply_chat_event(ChatEvent::SessionSelected(ChatSessionSummary {
            session_id: "c4c49a6a-9426-4153-b817-856f7248aaa2".into(),
            lifecycle: None,
            updated_at_ns: None,
            run_count: 11,
            provider: None,
            model: None,
            active_run: None,
        }));

        assert!(state.drain_pending_history_lines(80).is_empty());
        assert!(state.cells.is_empty());
    }

    #[test]
    fn reconnect_notice_uses_a_stable_cell() {
        let mut state = TranscriptState::default();
        state.apply_chat_event(ChatEvent::Reconnecting {
            from: 12,
            reason: "stream closed".into(),
        });
        state.apply_chat_event(ChatEvent::Reconnecting {
            from: 13,
            reason: "stream closed again".into(),
        });

        assert_eq!(state.cells.len(), 1);
        assert_eq!(state.cells[0].id(), "journal-reconnecting");
        let history = state
            .reflow_history_lines(80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(history.contains("journal reconnecting from #13: stream closed again"));
        assert!(!history.contains("from #12"));
    }

    #[test]
    fn tool_chain_updates_render_as_active_tool_cell() {
        let mut state = TranscriptState::default();
        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: vec![ChatToolChainView {
                id: "run-1:1".into(),
                title: "tools 1 calls".into(),
                status: ChatProgressStatus::Running,
                reasoning: None,
                calls: vec![ChatToolCallView {
                    id: "call-1".into(),
                    tool_id: None,
                    tool_name: "read".into(),
                    status: ChatProgressStatus::Running,
                    group_index: Some(1),
                    parallel_safe: Some(true),
                    resource_key: Some("src/main.rs".into()),
                    arguments_preview: None,
                    result_preview: None,
                    error: None,
                    display: None,
                }],
                summary: Some("1 execution groups".into()),
            }],
        });

        let active = state.active_cell.as_ref().expect("active cell");
        assert_eq!(active.kind(), ChatCellKind::ToolChain);
        assert!(
            active
                .display_lines(80, &CellRenderState)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                .contains("read src/main.rs")
        );
    }

    #[test]
    fn tool_chain_running_updates_do_not_enter_history_until_terminal() {
        let mut state = TranscriptState::default();
        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: vec![ChatToolChainView {
                id: "run-1:1".into(),
                title: "tools 1 calls".into(),
                status: ChatProgressStatus::Running,
                reasoning: None,
                calls: vec![ChatToolCallView {
                    id: "call-1".into(),
                    tool_id: None,
                    tool_name: "list_dir".into(),
                    status: ChatProgressStatus::Running,
                    group_index: Some(1),
                    parallel_safe: Some(true),
                    resource_key: None,
                    arguments_preview: Some(r#"{"path":"spec"}"#.into()),
                    result_preview: None,
                    error: None,
                    display: None,
                }],
                summary: Some("1 execution groups".into()),
            }],
        });
        assert!(state.drain_pending_history_lines(80).is_empty());

        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: vec![ChatToolChainView {
                id: "run-1:1".into(),
                title: "tools 1 calls".into(),
                status: ChatProgressStatus::Succeeded,
                reasoning: None,
                calls: vec![ChatToolCallView {
                    id: "call-1".into(),
                    tool_id: None,
                    tool_name: "list_dir".into(),
                    status: ChatProgressStatus::Succeeded,
                    group_index: Some(1),
                    parallel_safe: Some(true),
                    resource_key: None,
                    arguments_preview: Some(r#"{"path":"spec"}"#.into()),
                    result_preview: Some(r#"{"ok":true}"#.into()),
                    error: None,
                    display: None,
                }],
                summary: Some("1 execution groups".into()),
            }],
        });
        assert!(state.drain_pending_history_lines(80).is_empty());

        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: Vec::new(),
        });
        let history = state
            .drain_pending_history_lines(80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(history.contains("tools 1 calls  done"));
        assert!(!history.contains("result"));
        assert!(!history.contains("args"));
        assert!(!history.contains("running"));
    }

    #[test]
    fn replace_turns_updates_matching_active_tool_chain_in_place() {
        let mut state = TranscriptState::default();
        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: vec![test_tool_chain("run-1:1", ChatProgressStatus::Running)],
        });
        assert!(state.drain_pending_history_lines(80).is_empty());

        state.apply_chat_event(ChatEvent::TranscriptDelta(ChatDelta::ReplaceTurns {
            session_id: "s-1".into(),
            turns: vec![ChatTurn {
                external_items: vec![],
                turn_id: "turn-1".into(),
                user: None,
                assistant_reasoning: None,
                assistant: None,
                run: None,
                tool_chains: vec![test_tool_chain("run-1:1", ChatProgressStatus::Succeeded)],
            }],
        }));

        assert!(state.drain_pending_history_lines(80).is_empty());
        let active = state
            .active_cell
            .as_ref()
            .expect("active tool cell after snapshot");
        let active_text = active
            .display_lines(80, &CellRenderState)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(active_text.contains("tools 1 calls  done"));
        assert!(!active_text.contains("running"));

        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: Vec::new(),
        });
        let history = state
            .drain_pending_history_lines(80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(history.contains("tools 1 calls  done"));
        assert!(!history.contains("running"));
    }

    #[test]
    fn replace_turns_flushes_active_tool_chain_before_later_snapshot_content() {
        let mut state = TranscriptState::default();
        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: vec![test_tool_chain("run-1:1", ChatProgressStatus::Running)],
        });

        state.apply_chat_event(ChatEvent::TranscriptDelta(ChatDelta::ReplaceTurns {
            session_id: "s-1".into(),
            turns: vec![ChatTurn {
                external_items: vec![],
                turn_id: "turn-1".into(),
                user: None,
                assistant_reasoning: None,
                assistant: Some(ChatMessageView {
                    id: "assistant-1".into(),
                    role: "assistant".into(),
                    content: "All files reviewed.".into(),
                    ref_: None,
                }),
                run: None,
                tool_chains: vec![test_tool_chain("run-1:1", ChatProgressStatus::Succeeded)],
            }],
        }));

        let history = state
            .drain_pending_history_lines(80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();
        let tool = history
            .iter()
            .position(|line| line.contains("tools 1 calls  done"))
            .expect("tool history");
        let assistant = history
            .iter()
            .position(|line| line.contains("All files reviewed."))
            .expect("assistant history");
        assert!(tool < assistant);
        assert!(state.active_cell.is_none());
    }

    #[test]
    fn tool_detail_preference_applies_while_tools_are_running() {
        for show_tool_details in [false, true] {
            let mut state = TranscriptState::new(TranscriptOptions {
                show_tool_details,
                ..Default::default()
            });
            state.apply_chat_event(ChatEvent::ToolChainsChanged {
                session_id: "s-1".into(),
                chains: vec![test_tool_chain("run-1:1", ChatProgressStatus::Running)],
            });
            let lines = state
                .active_cell
                .as_ref()
                .unwrap()
                .display_lines(80, &CellRenderState)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(lines.contains("args"), show_tool_details);
            assert!(!lines.contains("group"));
            assert_eq!(lines.matches("list_dir").count(), 1);
        }
    }

    #[test]
    fn show_tool_details_keeps_completed_tool_args_and_results() {
        let mut state = TranscriptState::new(TranscriptOptions {
            show_tool_details: true,
            ..Default::default()
        });
        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: vec![ChatToolChainView {
                id: "run-1:1".into(),
                title: "tools 1 calls".into(),
                status: ChatProgressStatus::Running,
                reasoning: None,
                calls: vec![ChatToolCallView {
                    id: "call-1".into(),
                    tool_id: None,
                    tool_name: "list_dir".into(),
                    status: ChatProgressStatus::Running,
                    group_index: Some(1),
                    parallel_safe: Some(true),
                    resource_key: None,
                    arguments_preview: Some(r#"{"path":"spec"}"#.into()),
                    result_preview: None,
                    error: None,
                    display: None,
                }],
                summary: Some("1 execution groups".into()),
            }],
        });
        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: vec![ChatToolChainView {
                id: "run-1:1".into(),
                title: "tools 1 calls".into(),
                status: ChatProgressStatus::Succeeded,
                reasoning: None,
                calls: vec![ChatToolCallView {
                    id: "call-1".into(),
                    tool_id: None,
                    tool_name: "list_dir".into(),
                    status: ChatProgressStatus::Succeeded,
                    group_index: Some(1),
                    parallel_safe: Some(true),
                    resource_key: None,
                    arguments_preview: Some(r#"{"path":"spec"}"#.into()),
                    result_preview: Some(r#"{"ok":true}"#.into()),
                    error: None,
                    display: None,
                }],
                summary: Some("1 execution groups".into()),
            }],
        });
        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: Vec::new(),
        });

        let history = state
            .drain_pending_history_lines(80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(history.contains("tools 1 calls  done"));
        assert!(history.contains(r#"args {"path":"spec"}"#));
        assert!(history.contains(r#"result {"ok":true}"#));
    }

    #[test]
    fn show_tool_details_expands_reconstructed_history_tool_cells() {
        let mut state = TranscriptState::new(TranscriptOptions {
            show_tool_details: true,
            ..Default::default()
        });
        state.apply_chat_event(ChatEvent::TranscriptDelta(ChatDelta::ReplaceTurns {
            session_id: "s-1".into(),
            turns: vec![ChatTurn {
                external_items: vec![],
                turn_id: "turn-1".into(),
                user: None,
                assistant_reasoning: None,
                assistant: Some(ChatMessageView {
                    id: "assistant-1".into(),
                    role: "assistant".into(),
                    content: "done".into(),
                    ref_: None,
                }),
                run: None,
                tool_chains: vec![ChatToolChainView {
                    id: "run-1:1".into(),
                    title: "tools 1 calls".into(),
                    status: ChatProgressStatus::Succeeded,
                    reasoning: None,
                    calls: vec![ChatToolCallView {
                        id: "call-1".into(),
                        tool_id: None,
                        tool_name: "read_file".into(),
                        status: ChatProgressStatus::Succeeded,
                        group_index: Some(1),
                        parallel_safe: Some(false),
                        resource_key: Some("README.md".into()),
                        arguments_preview: Some(r#"{"path":"README.md"}"#.into()),
                        result_preview: Some(r#"{"ok":true}"#.into()),
                        error: None,
                        display: None,
                    }],
                    summary: Some("1 execution groups".into()),
                }],
            }],
        }));

        let history = state
            .drain_pending_history_lines(80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(history.contains("read_file README.md  done"));
        assert!(history.contains(r#"args {"path":"README.md"}"#));
        assert!(history.contains(r#"result {"ok":true}"#));
        assert!(history.contains("done"));
    }

    #[test]
    fn active_tool_chain_renders_reasoning_before_tools() {
        let mut state = TranscriptState::default();
        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: vec![ChatToolChainView {
                id: "run-1:1".into(),
                title: "tools 1 calls".into(),
                status: ChatProgressStatus::Running,
                reasoning: Some(ChatReasoningView {
                    id: "reasoning-1".into(),
                    content: "I need to inspect the file tree first.".into(),
                    ref_: None,
                    output_ref: Some("sha256:output".into()),
                }),
                calls: vec![ChatToolCallView {
                    id: "call-1".into(),
                    tool_id: None,
                    tool_name: "list_dir".into(),
                    status: ChatProgressStatus::Running,
                    group_index: Some(1),
                    parallel_safe: Some(true),
                    resource_key: None,
                    arguments_preview: None,
                    result_preview: None,
                    error: None,
                    display: None,
                }],
                summary: Some("1 execution groups".into()),
            }],
        });

        let active = state.active_cell.as_ref().expect("active cell");
        let lines = active
            .display_lines(80, &CellRenderState)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();

        assert!(lines[0].contains("I need to inspect the file tree first."));
        assert!(lines[1].contains("tools 1 calls"));
    }

    #[test]
    fn reconstructed_history_renders_final_reasoning_before_assistant() {
        let mut state = TranscriptState::default();
        state.apply_chat_event(ChatEvent::TranscriptDelta(ChatDelta::ReplaceTurns {
            session_id: "s-1".into(),
            turns: vec![ChatTurn {
                external_items: vec![],
                turn_id: "turn-1".into(),
                user: None,
                assistant_reasoning: Some(ChatReasoningView {
                    id: "reasoning-1".into(),
                    content: "I have enough context to answer.".into(),
                    ref_: None,
                    output_ref: Some("sha256:output".into()),
                }),
                assistant: Some(ChatMessageView {
                    id: "assistant-1".into(),
                    role: "assistant".into(),
                    content: "done".into(),
                    ref_: None,
                }),
                run: None,
                tool_chains: Vec::new(),
            }],
        }));

        let lines = state
            .drain_pending_history_lines(80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();

        let reasoning = lines
            .iter()
            .position(|line| line.contains("I have enough context to answer."))
            .expect("reasoning line");
        let assistant = lines
            .iter()
            .position(|line| line.contains("done"))
            .expect("assistant line");
        assert!(reasoning < assistant);
    }

    #[test]
    fn replace_turns_emits_only_new_tool_batch_cells() {
        fn chain(id: &str, title: &str) -> ChatToolChainView {
            ChatToolChainView {
                id: id.into(),
                title: title.into(),
                status: ChatProgressStatus::Succeeded,
                reasoning: None,
                calls: vec![ChatToolCallView {
                    id: format!("{id}:call"),
                    tool_id: None,
                    tool_name: "glob".into(),
                    status: ChatProgressStatus::Succeeded,
                    group_index: Some(1),
                    parallel_safe: Some(true),
                    resource_key: None,
                    arguments_preview: None,
                    result_preview: None,
                    error: None,
                    display: None,
                }],
                summary: Some("1 execution groups".into()),
            }
        }

        let mut state = TranscriptState::default();
        let first = chain("run-1:1", "tools 1 calls");
        state.apply_chat_event(ChatEvent::TranscriptDelta(ChatDelta::ReplaceTurns {
            session_id: "s-1".into(),
            turns: vec![ChatTurn {
                external_items: vec![],
                turn_id: "turn-1".into(),
                user: None,
                assistant_reasoning: None,
                assistant: None,
                run: None,
                tool_chains: vec![first.clone()],
            }],
        }));
        let first_lines = state
            .drain_pending_history_lines(80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();
        assert_eq!(first_lines.len(), 2);
        assert!(first_lines[0].contains("tools 1 calls"));
        assert!(first_lines[1].contains("glob"));

        state.apply_chat_event(ChatEvent::TranscriptDelta(ChatDelta::ReplaceTurns {
            session_id: "s-1".into(),
            turns: vec![ChatTurn {
                external_items: vec![],
                turn_id: "turn-1".into(),
                user: None,
                assistant_reasoning: None,
                assistant: None,
                run: None,
                tool_chains: vec![first, chain("run-1:2", "tools 5 calls")],
            }],
        }));
        let next_lines = state
            .drain_pending_history_lines(80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();
        assert_eq!(next_lines.len(), 2);
        assert!(next_lines[0].contains("tools 5 calls"));
        assert!(next_lines[1].contains("glob"));
    }

    #[test]
    fn consecutive_terminal_tool_batches_share_one_block_until_next_non_tool_cell() {
        fn chain(id: &str, title: &str, status: ChatProgressStatus) -> ChatToolChainView {
            ChatToolChainView {
                id: id.into(),
                title: title.into(),
                status,
                reasoning: None,
                calls: vec![ChatToolCallView {
                    id: format!("{id}:call"),
                    tool_id: None,
                    tool_name: "glob".into(),
                    status,
                    group_index: Some(1),
                    parallel_safe: Some(true),
                    resource_key: None,
                    arguments_preview: None,
                    result_preview: None,
                    error: None,
                    display: None,
                }],
                summary: Some("1 execution groups".into()),
            }
        }

        let mut state = TranscriptState::default();
        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: vec![chain(
                "run-1:1",
                "tools 1 calls",
                ChatProgressStatus::Running,
            )],
        });
        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: vec![chain(
                "run-1:1",
                "tools 1 calls",
                ChatProgressStatus::Succeeded,
            )],
        });
        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: vec![chain(
                "run-1:2",
                "tools 4 calls",
                ChatProgressStatus::Running,
            )],
        });
        let first_batch = state
            .drain_pending_history_lines(80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();
        assert_eq!(first_batch.len(), 2);
        assert!(first_batch[0].contains("tools 1 calls"));
        assert!(first_batch[1].contains("glob"));

        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: vec![chain(
                "run-1:2",
                "tools 4 calls",
                ChatProgressStatus::Succeeded,
            )],
        });
        state.apply_chat_event(ChatEvent::ToolChainsChanged {
            session_id: "s-1".into(),
            chains: Vec::new(),
        });
        let second_batch = state
            .drain_pending_history_lines(80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();
        assert_eq!(second_batch.len(), 2);
        assert!(second_batch[0].contains("tools 4 calls"));
        assert!(second_batch[1].contains("glob"));

        state.apply_chat_event(ChatEvent::TranscriptDelta(ChatDelta::AppendMessage {
            session_id: "s-1".into(),
            message: ChatMessageView {
                id: "assistant-1".into(),
                role: "assistant".into(),
                content: "done".into(),
                ref_: None,
            },
        }));
        let assistant_batch = state
            .drain_pending_history_lines(80)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();
        assert_eq!(assistant_batch[0], "");
        assert!(assistant_batch[1].contains("done"));
    }

    #[test]
    fn stats_line_follows_finished_turn_only() {
        fn turn(status: api::RunStatus) -> ChatTurn {
            ChatTurn {
                external_items: vec![],
                turn_id: "run-1".into(),
                user: None,
                assistant_reasoning: None,
                assistant: Some(ChatMessageView {
                    id: "a-1".into(),
                    role: "assistant".into(),
                    content: "done".into(),
                    ref_: None,
                }),
                run: Some(crate::chat::protocol::ChatRunView {
                    id: "run-1".into(),
                    run_seq: 1,
                    lifecycle: status,
                    status: crate::chat::protocol::run_status(status),
                    provider: "anthropic".into(),
                    model: "claude-opus-5-5".into(),
                    reasoning_effort: None,
                    input_refs: Vec::new(),
                    output_ref: None,
                    started_at_ns: 0,
                    updated_at_ns: 0,
                    stats: Box::new(crate::chat::protocol::ChatRunStats {
                        usage: Some(api::LlmUsageView {
                            input_tokens: Some(2_000),
                            output_tokens: Some(100),
                            cached_input_tokens: Some(1_500),
                            ..Default::default()
                        }),
                        duration_ms: Some(4_200),
                        ..Default::default()
                    }),
                }),
                tool_chains: Vec::new(),
            }
        }
        let lines = |state: &mut TranscriptState| {
            state
                .drain_pending_history_lines(80)
                .into_iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
        };

        let mut state = TranscriptState::new(TranscriptOptions {
            show_stats: true,
            ..Default::default()
        });
        state.apply_chat_event(ChatEvent::TranscriptDelta(ChatDelta::ReplaceTurns {
            session_id: "s-1".into(),
            turns: vec![turn(api::RunStatus::Running)],
        }));
        assert!(
            !lines(&mut state)
                .iter()
                .any(|line| line.contains("in 2.0k"))
        );

        state.apply_chat_event(ChatEvent::TranscriptDelta(ChatDelta::ReplaceTurns {
            session_id: "s-1".into(),
            turns: vec![turn(api::RunStatus::Completed)],
        }));
        let finished = lines(&mut state);
        assert_eq!(
            finished,
            vec!["4.2s · in 2.0k (cache 75%: 1.5k read) · out 100".to_owned()]
        );
        state.set_show_stats(false);
        let hidden = state.reflow_history_lines(80);
        assert!(hidden.iter().any(|line| line.to_string().contains("done")));
        assert!(
            !hidden
                .iter()
                .any(|line| line.to_string().contains("in 2.0k"))
        );
        state.set_show_stats(true);
        let visible = state.reflow_history_lines(80);
        assert!(
            visible
                .iter()
                .any(|line| line.to_string().contains("in 2.0k"))
        );

        let mut default_state = TranscriptState::default();
        default_state.apply_chat_event(ChatEvent::TranscriptDelta(ChatDelta::ReplaceTurns {
            session_id: "s-1".into(),
            turns: vec![turn(api::RunStatus::Completed)],
        }));
        assert!(
            !lines(&mut default_state)
                .iter()
                .any(|line| line.contains("in 2.0k"))
        );
        default_state.set_show_stats(true);
        assert!(
            default_state
                .reflow_history_lines(80)
                .iter()
                .any(|line| line.to_string().contains("in 2.0k"))
        );
    }
}
