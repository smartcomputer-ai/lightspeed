pub(crate) mod composer;
pub(crate) mod list_selection;

use crossterm::cursor::SetCursorStyle;
use crossterm::event::KeyEvent;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use crate::chat::protocol::{
    ChatEvent, ChatProgressStatus, ChatSettingsView, ChatStatus, reasoning_effort_label,
};
use crate::chat::tui::bottom_pane::composer::{ComposerState, composer_band_paragraph};
use crate::chat::tui::bottom_pane::list_selection::{
    ListSelectionAction, ListSelectionView, PickerSelection,
};
use crate::chat::tui::slash::{SlashCommandKind, slash_query};
use crate::chat::tui::theme::composer_band_style;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BottomPaneState {
    composer: ComposerState,
    status: String,
    connection_label: Option<String>,
    sticky_error: Option<String>,
    run_control_active: bool,
    current_session_id: Option<String>,
    settings: Option<ChatSettingsView>,
    active_view: Option<BottomPaneView>,
    slash_popup: Option<ListSelectionView>,
    /// Last `models/list` result; empty until discovered or when it failed.
    models: Vec<api::ModelView>,
    model_providers: Vec<api::ModelProviderDiscoveryView>,
    /// Effort vocabulary per API kind from the same `models/list` result.
    model_api_kinds: Vec<api::ModelApiKindView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BottomPaneView {
    Picker(ListSelectionView),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BottomPaneAction {
    None,
    Changed,
    Submit(String),
    ExitRequested,
    PickerSelected(PickerSelection),
    PickerRejected(String),
    SlashCommandSelected(SlashCommandKind),
}

impl Default for BottomPaneState {
    fn default() -> Self {
        Self {
            composer: ComposerState::default(),
            status: "ready".into(),
            connection_label: None,
            sticky_error: None,
            run_control_active: false,
            current_session_id: None,
            settings: None,
            active_view: None,
            slash_popup: None,
            models: Vec::new(),
            model_providers: Vec::new(),
            model_api_kinds: Vec::new(),
        }
    }
}

impl BottomPaneState {
    pub(crate) fn set_connection_label(&mut self, label: Option<String>) {
        self.connection_label = label;
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> BottomPaneAction {
        if let Some(view) = self.active_view.as_mut() {
            return match view.handle_key(key) {
                BottomPaneViewAction::None => BottomPaneAction::None,
                BottomPaneViewAction::Changed => BottomPaneAction::Changed,
                BottomPaneViewAction::Close => {
                    self.active_view = None;
                    BottomPaneAction::Changed
                }
                BottomPaneViewAction::PickerSelected(selection) => {
                    self.active_view = None;
                    BottomPaneAction::PickerSelected(selection)
                }
                BottomPaneViewAction::PickerRejected(reason) => {
                    self.active_view = None;
                    BottomPaneAction::PickerRejected(reason)
                }
            };
        }
        if self.slash_popup.is_some() && slash_popup_owns_key(&key) {
            return self.handle_slash_popup_key(key);
        }
        match self.composer.handle_key(key) {
            crate::chat::tui::bottom_pane::composer::ComposerAction::None => BottomPaneAction::None,
            crate::chat::tui::bottom_pane::composer::ComposerAction::Changed => {
                self.sync_slash_popup();
                BottomPaneAction::Changed
            }
            crate::chat::tui::bottom_pane::composer::ComposerAction::Submit(text) => {
                self.slash_popup = None;
                BottomPaneAction::Submit(text)
            }
            crate::chat::tui::bottom_pane::composer::ComposerAction::ExitRequested => {
                BottomPaneAction::ExitRequested
            }
        }
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        if self.active_view.is_none() {
            self.composer.insert_str(text);
            self.sync_slash_popup();
        }
    }

    pub(crate) fn set_model_catalog(
        &mut self,
        models: Vec<api::ModelView>,
        providers: Vec<api::ModelProviderDiscoveryView>,
        api_kinds: Vec<api::ModelApiKindView>,
    ) {
        self.models = models;
        self.model_providers = providers;
        self.model_api_kinds = api_kinds;
    }

    /// The draft's model in the last `models/list` result, if listed.
    fn current_model(&self) -> Option<&api::ModelView> {
        let settings = self.settings.as_ref()?;
        self.models.iter().find(|model| {
            model.provider_id == settings.provider
                && model.api_kind == settings.api_kind
                && model.model == settings.model
        })
    }

    fn session_api_kind(&self) -> Option<&str> {
        self.settings
            .as_ref()
            .and_then(|settings| settings.session_api_kind.as_deref())
    }

    /// Model picker for the session's provider.
    pub(crate) fn open_model_picker(&mut self) {
        let provider = self
            .settings
            .as_ref()
            .map(|settings| settings.provider.clone())
            .unwrap_or_default();
        self.open_model_picker_for(&provider);
    }

    /// Model picker for `provider`; the current model is marked only when
    /// it is the session's provider.
    pub(crate) fn open_model_picker_for(&mut self, provider: &str) {
        let (current, editable) = match self.settings.as_ref() {
            Some(settings) => (
                (settings.provider == provider)
                    .then_some((settings.api_kind.as_str(), settings.model.as_str())),
                settings.model_editable,
            ),
            None => (None, true),
        };
        self.active_view = Some(BottomPaneView::Picker(
            ListSelectionView::discovered_models(
                provider,
                current,
                editable,
                self.session_api_kind(),
                &self.models,
            ),
        ));
        self.slash_popup = None;
    }

    pub(crate) fn open_provider_picker(&mut self) {
        let (current, editable) = self
            .settings
            .as_ref()
            .map(|settings| (settings.provider.as_str(), settings.model_editable))
            .unwrap_or(("", true));
        self.active_view = Some(BottomPaneView::Picker(
            ListSelectionView::discovered_providers(
                current,
                editable,
                self.session_api_kind(),
                &self.model_providers,
                &self.models,
                self.settings
                    .as_ref()
                    .and_then(|settings| settings.session_provider.as_deref()),
            ),
        ));
        self.slash_popup = None;
    }

    /// Effort choices from the last `models/list` result: the current
    /// model's efforts, else its API kind's vocabulary, with the model's
    /// default named on the "default" row.
    pub(crate) fn open_effort_picker(&mut self) {
        let (current, editable) = self
            .settings
            .as_ref()
            .map(|settings| {
                (
                    settings.reasoning_effort.as_deref(),
                    settings.effort_editable,
                )
            })
            .unwrap_or((None, true));
        let model = self.current_model();
        let supported = model.and_then(|model| model.capabilities.reasoning_efforts.as_deref());
        let model_default = model.and_then(|model| model.defaults.reasoning_effort.as_deref());
        let api_kind = self
            .settings
            .as_ref()
            .map(|settings| settings.api_kind.as_str())
            .unwrap_or_default();
        let vocabulary = self
            .model_api_kinds
            .iter()
            .find(|kind| kind.api_kind == api_kind)
            .map(|kind| kind.reasoning_efforts.as_slice())
            .unwrap_or_default();
        let picker =
            ListSelectionView::effort(current, editable, supported, vocabulary, model_default);
        self.active_view = Some(BottomPaneView::Picker(picker));
        self.slash_popup = None;
    }

    /// Token choices within the current model's output limit, from the last
    /// `models/list` result.
    pub(crate) fn open_max_tokens_picker(&mut self) {
        let (current, editable) = self
            .settings
            .as_ref()
            .map(|settings| (settings.max_tokens, settings.max_tokens_editable))
            .unwrap_or((None, true));
        let picker = ListSelectionView::max_tokens(current, editable, self.current_model());
        self.active_view = Some(BottomPaneView::Picker(picker));
        self.slash_popup = None;
    }

    pub(crate) fn open_session_picker(
        &mut self,
        sessions: &[crate::chat::protocol::ChatSessionSummary],
    ) {
        self.active_view = Some(BottomPaneView::Picker(ListSelectionView::sessions(
            sessions,
            self.current_session_id.as_deref(),
        )));
        self.slash_popup = None;
    }

    pub(crate) fn open_skill_picker(&mut self, catalogs: &[api::SkillCatalogView]) {
        self.active_view = Some(BottomPaneView::Picker(ListSelectionView::skills(catalogs)));
        self.slash_popup = None;
    }

    pub(crate) fn desired_height(&self) -> u16 {
        self.content_height() + self.footer_height()
    }

    pub(crate) fn apply_chat_event(&mut self, event: &ChatEvent) {
        match event {
            ChatEvent::Connected(info) => {
                self.status = "connected".into();
                self.sticky_error = None;
                self.current_session_id = Some(info.session_id.clone());
                self.settings = Some((*info.settings).clone());
            }
            ChatEvent::SessionSelected(summary) => {
                self.current_session_id = Some(summary.session_id.clone());
            }
            ChatEvent::HistoryReset { session_id } => {
                self.current_session_id = Some(session_id.clone());
                self.run_control_active = false;
                self.sticky_error = None;
            }
            ChatEvent::RunChanged(run) => {
                self.run_control_active = matches!(
                    run.status,
                    ChatProgressStatus::Queued | ChatProgressStatus::Running
                );
                if self.run_control_active {
                    self.sticky_error = None;
                    self.status = "working".into();
                }
            }
            ChatEvent::ApprovalsPending { approvals, .. } => {
                self.run_control_active = true;
                self.sticky_error = None;
                self.status = format!("{} approval(s) pending", approvals.len());
            }
            ChatEvent::StatusChanged(ChatStatus {
                session_id,
                status,
                settings,
                ..
            }) => {
                if status != "idle" {
                    self.sticky_error = None;
                }
                self.status = self
                    .sticky_error
                    .as_ref()
                    .filter(|_| status == "idle")
                    .cloned()
                    .unwrap_or_else(|| status.clone());
                self.run_control_active = status_allows_run_control(status);
                self.current_session_id = Some(session_id.clone());
                self.settings = Some((**settings).clone());
            }
            ChatEvent::Reconnecting { from, .. } => {
                self.status = format!("reconnecting journal #{from}");
            }
            ChatEvent::Error(error) => {
                let status = compact_error_status(&error.message);
                self.status = status.clone();
                self.sticky_error = Some(status);
            }
            _ => {}
        }
    }

    pub(crate) fn render(&self, area: Rect, buf: &mut Buffer) {
        let chunks = if let Some(view) = self.active_view.as_ref() {
            Layout::vertical([Constraint::Length(view.desired_height())]).split(area)
        } else if let Some(slash_popup) = self.slash_popup.as_ref() {
            Layout::vertical([
                Constraint::Length(self.composer_band_height()),
                Constraint::Length(slash_popup.desired_height()),
            ])
            .split(area)
        } else {
            Layout::vertical([
                Constraint::Length(self.composer_band_height()),
                Constraint::Length(1),
            ])
            .split(area)
        };

        if let Some(view) = self.active_view.as_ref() {
            view.render(chunks[0], buf);
        } else if let Some(slash_popup) = self.slash_popup.as_ref() {
            self.render_composer_band(chunks[0], buf);
            slash_popup.render(chunks[1], buf);
        } else {
            self.render_composer_band(chunks[0], buf);
            Paragraph::new(self.status_line()).render(chunks[1], buf);
        }
    }

    pub(crate) fn cursor_position(&self, area: Rect) -> Option<Position> {
        if self.active_view.is_some() {
            return None;
        }
        if let Some(slash_popup) = self.slash_popup.as_ref() {
            let chunks = Layout::vertical([
                Constraint::Length(self.composer_band_height()),
                Constraint::Length(slash_popup.desired_height()),
            ])
            .split(area);
            return self
                .composer
                .cursor_position(self.composer_text_area(chunks[0]));
        }
        let chunks = Layout::vertical([
            Constraint::Length(self.composer_band_height()),
            Constraint::Length(1),
        ])
        .split(area);
        self.composer
            .cursor_position(self.composer_text_area(chunks[0]))
    }

    pub(crate) fn cursor_style(&self) -> SetCursorStyle {
        if self.active_view.is_some() {
            SetCursorStyle::DefaultUserShape
        } else {
            SetCursorStyle::SteadyBar
        }
    }

    fn content_height(&self) -> u16 {
        if let Some(view) = self.active_view.as_ref() {
            return view.desired_height();
        }
        let popup_height = self
            .slash_popup
            .as_ref()
            .map(ListSelectionView::desired_height)
            .unwrap_or(0);
        popup_height + self.composer_band_height()
    }

    fn footer_height(&self) -> u16 {
        u16::from(self.active_view.is_none() && self.slash_popup.is_none())
    }

    fn composer_band_height(&self) -> u16 {
        self.composer.desired_height().saturating_add(2).min(7)
    }

    fn render_composer_band(&self, area: Rect, buf: &mut Buffer) {
        Paragraph::new("")
            .style(composer_band_style())
            .render(area, buf);
        composer_band_paragraph(&self.composer).render(self.composer_text_area(area), buf);
    }

    fn composer_text_area(&self, area: Rect) -> Rect {
        if area.height >= 3 {
            Rect {
                y: area.y.saturating_add(1),
                height: area.height.saturating_sub(2),
                ..area
            }
        } else {
            area
        }
    }

    fn handle_slash_popup_key(&mut self, key: KeyEvent) -> BottomPaneAction {
        let Some(slash_popup) = self.slash_popup.as_mut() else {
            return BottomPaneAction::None;
        };
        match slash_popup.handle_key(key) {
            ListSelectionAction::None => BottomPaneAction::None,
            ListSelectionAction::Changed => BottomPaneAction::Changed,
            ListSelectionAction::Close => {
                self.slash_popup = None;
                BottomPaneAction::Changed
            }
            ListSelectionAction::Rejected(reason) => {
                self.slash_popup = None;
                BottomPaneAction::PickerRejected(reason)
            }
            ListSelectionAction::Selected(PickerSelection::SlashCommand(command)) => {
                self.slash_popup = None;
                self.composer.clear();
                BottomPaneAction::SlashCommandSelected(command)
            }
            ListSelectionAction::Selected(selection) => {
                self.slash_popup = None;
                BottomPaneAction::PickerSelected(selection)
            }
        }
    }

    fn sync_slash_popup(&mut self) {
        self.slash_popup = slash_query(self.composer.text()).map(ListSelectionView::slash_commands);
    }

    fn status_line(&self) -> Line<'static> {
        let mut spans = vec![Span::raw(self.status.clone())];
        if let Some(label) = &self.connection_label {
            spans.push(Span::raw(format!(" · {label}")));
        }
        if let Some(id) = &self.current_session_id {
            let label = if uuid::Uuid::parse_str(id).is_ok() {
                format!("{}…", &id[..8])
            } else {
                id.clone()
            };
            spans.push(Span::raw(format!(" · {label}")));
        }
        if let Some(settings) = &self.settings {
            spans.push(Span::raw(" · "));
            spans.push(Span::raw(settings.model.clone()));
            spans.push(Span::raw(" · effort "));
            spans.push(Span::raw(
                reasoning_effort_label(settings.reasoning_effort.as_deref()).to_owned(),
            ));
        }
        if self.run_control_active {
            spans.push(Span::raw(" · "));
            spans.push(Span::raw("Ctrl-C interrupt"));
        }
        Line::from(spans).style(Style::default().fg(Color::DarkGray))
    }
}

fn status_allows_run_control(status: &str) -> bool {
    matches!(
        status,
        "active"
            | "working"
            | "running"
            | "thinking"
            | "planning"
            | "queued"
            | "running tools"
            | "tools complete"
            | "tool result received"
            | "waiting for approval"
            | "approval resolved"
            | "steering accepted"
            | "cancelling"
            | "paused"
    )
}

fn compact_error_status(message: &str) -> String {
    let detail = message
        .lines()
        .rev()
        .find_map(|line| {
            let line = line.trim();
            (!line.is_empty()).then_some(line)
        })
        .unwrap_or(message.trim());
    let detail = detail.strip_prefix("error=").unwrap_or(detail);
    let max_chars = 120usize;
    let mut compact = detail.chars().take(max_chars).collect::<String>();
    if detail.chars().count() > max_chars {
        compact.push_str("...");
    }
    format!("error: {compact}")
}

enum BottomPaneViewAction {
    None,
    Changed,
    Close,
    PickerSelected(PickerSelection),
    PickerRejected(String),
}

impl BottomPaneView {
    fn handle_key(&mut self, key: KeyEvent) -> BottomPaneViewAction {
        match self {
            BottomPaneView::Picker(view) => match view.handle_key(key) {
                ListSelectionAction::None => BottomPaneViewAction::None,
                ListSelectionAction::Changed => BottomPaneViewAction::Changed,
                ListSelectionAction::Close => BottomPaneViewAction::Close,
                ListSelectionAction::Selected(selection) => {
                    BottomPaneViewAction::PickerSelected(selection)
                }
                ListSelectionAction::Rejected(reason) => {
                    BottomPaneViewAction::PickerRejected(reason)
                }
            },
        }
    }

    fn desired_height(&self) -> u16 {
        match self {
            BottomPaneView::Picker(view) => view.desired_height(),
        }
    }

    fn render(&self, area: Rect, buf: &mut Buffer) {
        match self {
            BottomPaneView::Picker(view) => view.render(area, buf),
        }
    }
}

fn slash_popup_owns_key(key: &KeyEvent) -> bool {
    matches!(
        key.code,
        crossterm::event::KeyCode::Esc
            | crossterm::event::KeyCode::Up
            | crossterm::event::KeyCode::Down
            | crossterm::event::KeyCode::Home
            | crossterm::event::KeyCode::End
            | crossterm::event::KeyCode::Enter
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::protocol::{ChatErrorView, ChatRunView, run_status};
    use api::RunStatus;
    use crossterm::event::{KeyCode, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn slash_popup_keeps_cursor_in_composer_band_above_results() {
        let mut pane = BottomPaneState::default();
        for ch in ['/', 'p'] {
            assert_eq!(
                pane.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
                BottomPaneAction::Changed
            );
        }

        let cursor = pane
            .cursor_position(Rect::new(0, 0, 80, 8))
            .expect("composer cursor");

        assert_eq!(cursor.y, 1);
    }

    #[test]
    fn empty_composer_cursor_is_on_prompt_row() {
        let pane = BottomPaneState::default();
        let cursor = pane
            .cursor_position(Rect::new(0, 0, 80, pane.desired_height()))
            .expect("composer cursor");

        assert_eq!(pane.desired_height(), 4);
        assert_eq!(cursor, Position::new(2, 1));
    }

    #[test]
    fn multiline_composer_renders_text_after_newline() {
        let mut pane = BottomPaneState::default();
        for ch in ['s', 'u', 'p', 'e', 'r'] {
            assert_eq!(
                pane.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
                BottomPaneAction::Changed
            );
        }
        assert_eq!(
            pane.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
            BottomPaneAction::Changed
        );
        for ch in ['v', 'i', 's', 'i', 'b', 'l', 'e'] {
            assert_eq!(
                pane.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
                BottomPaneAction::Changed
            );
        }

        let backend = TestBackend::new(40, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame.area(), frame.buffer_mut()))
            .unwrap();

        assert!(format!("{}", terminal.backend()).contains("visible"));
    }

    #[test]
    fn reconnect_and_gap_events_update_status_line() {
        let mut pane = BottomPaneState::default();

        pane.apply_chat_event(&ChatEvent::Reconnecting {
            from: 42,
            reason: "stream closed".into(),
        });
        assert!(
            pane.status_line()
                .to_string()
                .contains("reconnecting journal #42")
        );
    }

    #[test]
    fn footer_session_tracks_switches_and_shortens_only_uuid_ids() {
        let mut pane = BottomPaneState::default();
        for (id, expected) in [
            ("test1", "test1"),
            ("session_1790600000000_1", "session_1790600000000_1"),
            ("018f2a66-31cc-7b25-a4f7-37e3310fdc6b", "018f2a66…"),
        ] {
            pane.apply_chat_event(&ChatEvent::HistoryReset {
                session_id: id.into(),
            });
            let line = pane.status_line().to_string();
            assert_eq!(line, format!("ready · {expected}"));
        }
        assert!(!pane.status_line().to_string().contains("test1"));
    }

    #[test]
    fn connection_label_remains_visible_while_idle_and_running() {
        let mut pane = BottomPaneState::default();
        pane.set_connection_label(Some("production / customer-a".into()));
        for status in ["idle", "running"] {
            pane.status = status.into();
            assert!(
                pane.status_line()
                    .to_string()
                    .contains("production / customer-a")
            );
        }
        pane.set_connection_label(None);
        assert!(!pane.status_line().to_string().contains(" / "));
    }

    #[test]
    fn active_run_status_shows_interrupt_hint() {
        let mut pane = BottomPaneState::default();
        pane.apply_chat_event(&ChatEvent::RunChanged(ChatRunView {
            id: "run-1".into(),
            run_seq: 7,
            lifecycle: RunStatus::Running,
            status: run_status(RunStatus::Running),
            provider: "openai-responses".into(),
            model: "gpt-6.2-sol".into(),
            reasoning_effort: None,
            input_refs: Vec::new(),
            output_ref: None,
            started_at_ns: 0,
            updated_at_ns: 0,
            stats: Default::default(),
        }));

        let rendered = pane.status_line().to_string();
        assert!(rendered.contains("working"));
        assert!(rendered.contains("Ctrl-C interrupt"));
    }

    #[test]
    fn error_status_survives_following_idle_status() {
        let mut pane = BottomPaneState::default();

        pane.apply_chat_event(&ChatEvent::Error(ChatErrorView {
            message: "core agent LLM generation failed\nrun_id=1\nturn_id=1\nerror=provider call failed: transport timeout\n".into(),
            action: None,
        }));
        pane.apply_chat_event(&ChatEvent::StatusChanged(ChatStatus {
            session_id: "session-1".into(),
            status: "idle".into(),
            detail: None,
            settings: Box::new(test_settings()),
        }));

        let rendered = pane.status_line().to_string();
        assert!(rendered.contains("error: provider call failed: transport timeout"));
        assert!(!rendered.contains("idle"));
    }

    #[test]
    fn new_work_clears_sticky_error_status() {
        let mut pane = BottomPaneState::default();

        pane.apply_chat_event(&ChatEvent::Error(ChatErrorView {
            message: "error=provider call failed".into(),
            action: None,
        }));
        pane.apply_chat_event(&ChatEvent::StatusChanged(ChatStatus {
            session_id: "session-1".into(),
            status: "working".into(),
            detail: None,
            settings: Box::new(test_settings()),
        }));

        let rendered = pane.status_line().to_string();
        assert!(rendered.contains("working"));
        assert!(!rendered.contains("provider call failed"));
    }

    fn test_settings() -> ChatSettingsView {
        ChatSettingsView {
            provider: "openai".into(),
            api_kind: "openai:responses".into(),
            model: "gpt-6.2-sol".into(),
            session_api_kind: None,
            session_provider: None,
            reasoning_effort: None,
            max_tokens: None,
            provider_editable: true,
            model_editable: true,
            effort_editable: true,
            max_tokens_editable: true,
        }
    }
}
