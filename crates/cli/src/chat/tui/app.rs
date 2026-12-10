use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::text::Line;
use tokio::sync::mpsc;

use crate::chat::driver::ChatSessionDriver;
use crate::chat::protocol::{
    ChatCommand, ChatDelta, ChatErrorView, ChatEvent, ChatMessageView, ChatProgressStatus,
    GATEWAY_WORLD_ID, ModelPickerPurpose,
};
use crate::chat::tui::app_event::UiEvent;
use crate::chat::tui::app_event_sender::AppEventSender;
use crate::chat::tui::bottom_pane::list_selection::PickerSelection;
use crate::chat::tui::bottom_pane::{BottomPaneAction, BottomPaneState};
use crate::chat::tui::custom_terminal::TuiFrame;
use crate::chat::tui::frame::FrameRequester;
use crate::chat::tui::slash::{SlashCommand, SlashEffort, SlashMaxTokens, parse_slash_command};
use crate::chat::tui::terminal::Tui;
use crate::chat::tui::transcript::{TranscriptOptions, TranscriptState};

pub(crate) async fn run_shell(
    driver: ChatSessionDriver,
    initial_events: Vec<ChatEvent>,
    show_tool_details: bool,
    show_stats: bool,
) -> Result<()> {
    let view_options = ChatTuiViewOptions {
        world_id: GATEWAY_WORLD_ID.into(),
        session_id: driver.session_id().to_string(),
        show_tool_details,
        show_stats,
    };
    let connection_display = super::connection_display::ConnectionDisplay::load().await?;
    let mut header = vec![("Session".into(), driver.session_id().to_owned())];
    header.extend(connection_display.header_context);
    let mut tui = Tui::init().context("initialize chat TUI")?;
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let app_event_tx = AppEventSender::new(event_tx);
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    spawn_driver_task(driver, command_rx, app_event_tx.clone());
    let mut app = ChatTuiApp::new(view_options, app_event_tx.clone(), command_tx);
    app.bottom_pane
        .set_connection_label(connection_display.footer);
    app.connection_details = connection_display.details;
    app.transcript.set_startup_header(header);
    let mut terminal_events = EventStream::new();
    let mut draw_rx = tui.draw_receiver();
    let frame_requester = tui.frame_requester();
    let mut ctrl_c = Box::pin(tokio::signal::ctrl_c());
    let mut animation = tokio::time::interval(Duration::from_millis(100));
    animation.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    for event in initial_events {
        app_event_tx.chat(event);
    }
    frame_requester.schedule_frame();

    loop {
        tokio::select! {
            _ = animation.tick(), if app.transcript.is_animating() => {
                app.transcript.tick_animation();
                frame_requester.schedule_frame();
            }
            Some(event) = event_rx.recv() => {
                if app.handle_ui_event(event, &frame_requester) {
                    break;
                }
            }
            draw = draw_rx.recv() => {
                if draw.is_ok() {
                    if app.take_terminal_clear_requested() {
                        tui.clear_viewport()?;
                    }
                    let width = tui.terminal.size()?.width;
                    let viewport_height = app.desired_viewport_height(width);
                    if app.take_resize_reflow_requested(width) {
                        let history_lines = app.reflow_history_lines(width);
                        tui.draw_with_resize_reflow(viewport_height, history_lines, |frame| {
                            app.render_tui_frame(frame)
                        })?;
                    } else {
                        tui.insert_history_lines(app.drain_pending_history_lines(width));
                        tui.draw(viewport_height, |frame| app.render_tui_frame(frame))?;
                    }
                }
            }
            event = terminal_events.next() => {
                let Some(event) = event else {
                    break;
                };
                app.handle_terminal_event(event?, &frame_requester);
            }
            signal = &mut ctrl_c => {
                signal.context("listen for Ctrl-C")?;
                break;
            }
        }
    }

    Ok(())
}

pub(crate) fn spawn_driver_task(
    mut driver: ChatSessionDriver,
    mut command_rx: mpsc::UnboundedReceiver<ChatCommand>,
    app_event_tx: AppEventSender,
) {
    tokio::spawn(async move {
        let mut following = !driver.is_quiescent();
        let mut live = crate::chat::driver::InteractiveFollow::default();
        let mut last_activity = Instant::now();
        loop {
            let command = match command_rx.try_recv() {
                Ok(command) => Some(command),
                Err(mpsc::error::TryRecvError::Empty) => None,
                Err(mpsc::error::TryRecvError::Disconnected) => break,
            };
            if let Some(command) = command {
                let should_follow = should_follow_after(&command);
                if matches!(command, ChatCommand::SubmitUserMessage { .. }) {
                    app_event_tx.chat(driver.status_event("working"));
                }
                match driver.handle_command(command).await {
                    Ok(events) => {
                        for event in events {
                            app_event_tx.chat(event);
                        }
                        following |= should_follow || !driver.is_quiescent();
                    }
                    Err(error) => app_event_tx.chat(driver_error(error)),
                }
                last_activity = Instant::now();
            }
            match live
                .step(&mut driver, following, &mut |event| {
                    app_event_tx.chat(event)
                })
                .await
            {
                Ok(progress) => {
                    following = !progress.quiescent;
                    if progress.activity {
                        last_activity = Instant::now();
                    } else if following
                        && !driver.pending_run_in_flight()
                        && last_activity.elapsed() >= Duration::from_secs(300)
                    {
                        following = false;
                        app_event_tx.chat(driver_error(anyhow::anyhow!(
                            "timed out waiting for session activity; use /refresh to retry"
                        )));
                    }
                }
                Err(error) => {
                    following = false;
                    app_event_tx.chat(driver_error(error));
                }
            }
        }
    });
}

fn should_follow_after(command: &ChatCommand) -> bool {
    matches!(
        command,
        ChatCommand::SubmitUserMessage { .. }
            | ChatCommand::SteerRun { .. }
            | ChatCommand::InterruptRun { .. }
            | ChatCommand::RespondInteraction { .. }
            | ChatCommand::ResumeSession
    )
}

fn driver_error(error: anyhow::Error) -> ChatEvent {
    ChatEvent::Error(ChatErrorView {
        message: error.to_string(),
        action: None,
    })
}

#[derive(Debug, Clone)]
pub(crate) struct ChatTuiViewOptions {
    #[allow(dead_code)]
    pub(crate) world_id: String,
    pub(crate) session_id: String,
    pub(crate) show_tool_details: bool,
    pub(crate) show_stats: bool,
}

pub(crate) struct ChatTuiApp {
    options: ChatTuiViewOptions,
    transcript: TranscriptState,
    bottom_pane: BottomPaneState,
    connection_details: String,
    app_event_tx: AppEventSender,
    command_tx: mpsc::UnboundedSender<ChatCommand>,
    next_local_message: u64,
    run_control_active: bool,
    terminal_clear_requested: bool,
    resize_reflow_requested: bool,
    last_render_width: Option<u16>,
}

impl ChatTuiApp {
    pub(crate) fn new(
        options: ChatTuiViewOptions,
        app_event_tx: AppEventSender,
        command_tx: mpsc::UnboundedSender<ChatCommand>,
    ) -> Self {
        let transcript = TranscriptState::new(TranscriptOptions {
            show_tool_details: options.show_tool_details,
            show_stats: options.show_stats,
        });
        Self {
            options,
            transcript,
            bottom_pane: BottomPaneState::default(),
            connection_details: "Connection details unavailable.".into(),
            app_event_tx,
            command_tx,
            next_local_message: 0,
            run_control_active: false,
            terminal_clear_requested: false,
            resize_reflow_requested: false,
            last_render_width: None,
        }
    }

    fn handle_ui_event(&mut self, event: UiEvent, frame_requester: &FrameRequester) -> bool {
        match event {
            UiEvent::ExitRequested => return true,
            UiEvent::Chat(event) => {
                match &event {
                    ChatEvent::SessionsListed { sessions, .. } => {
                        self.bottom_pane.open_session_picker(sessions);
                    }
                    ChatEvent::SkillsListed { catalogs, .. } => {
                        self.bottom_pane.open_skill_picker(catalogs);
                    }
                    ChatEvent::ModelsListed {
                        purpose,
                        models,
                        providers,
                        api_kinds,
                    } => {
                        self.bottom_pane.set_model_catalog(
                            models.clone(),
                            providers.clone(),
                            api_kinds.clone(),
                        );
                        match purpose {
                            ModelPickerPurpose::Model => self.bottom_pane.open_model_picker(),
                            ModelPickerPurpose::Provider => self.bottom_pane.open_provider_picker(),
                            ModelPickerPurpose::Effort => self.bottom_pane.open_effort_picker(),
                            ModelPickerPurpose::MaxTokens => {
                                self.bottom_pane.open_max_tokens_picker()
                            }
                        }
                    }
                    ChatEvent::HistoryReset { session_id } => {
                        self.options.session_id = session_id.clone();
                        self.terminal_clear_requested = true;
                    }
                    ChatEvent::SessionSelected(summary) => {
                        self.options.session_id = summary.session_id.clone();
                    }
                    ChatEvent::RunChanged(run) => {
                        self.run_control_active = matches!(
                            run.status,
                            ChatProgressStatus::Queued | ChatProgressStatus::Running
                        );
                    }
                    ChatEvent::StatusChanged(status) => {
                        self.run_control_active = status_allows_run_control(&status.status);
                    }
                    _ => {}
                }
                self.bottom_pane.apply_chat_event(&event);
                self.transcript.apply_chat_event(event);
                frame_requester.schedule_frame();
            }
            UiEvent::ComposerChanged => {
                frame_requester.schedule_frame();
            }
            UiEvent::Resize { cols, rows } => {
                let _ = (cols, rows);
                self.resize_reflow_requested = true;
                frame_requester.schedule_frame();
            }
        }
        false
    }

    fn handle_terminal_event(&mut self, event: Event, frame_requester: &FrameRequester) {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                if is_ctrl_c(key) && self.run_control_active {
                    self.interrupt_active_run(None);
                    frame_requester.schedule_frame();
                    return;
                }
                match self.bottom_pane.handle_key(key) {
                    BottomPaneAction::None => {}
                    BottomPaneAction::Changed => {
                        self.app_event_tx.send(UiEvent::ComposerChanged);
                    }
                    BottomPaneAction::Submit(text) => self.submit_local_text(text),
                    BottomPaneAction::ExitRequested => self.app_event_tx.exit(),
                    BottomPaneAction::PickerSelected(selection) => {
                        self.apply_picker_selection(selection);
                    }
                    BottomPaneAction::PickerRejected(reason) => {
                        self.local_error(reason);
                    }
                    BottomPaneAction::SlashCommandSelected(command) => {
                        self.apply_slash_command(command.command_without_args());
                    }
                }
            }
            Event::Paste(text) => {
                self.bottom_pane.insert_paste(&text);
                self.app_event_tx.send(UiEvent::ComposerChanged);
            }
            Event::Resize(cols, rows) => {
                self.app_event_tx.send(UiEvent::Resize { cols, rows });
            }
            _ => {}
        }
        frame_requester.schedule_frame();
    }

    #[allow(dead_code)]
    pub(crate) fn render(&self, frame: &mut Frame<'_>) {
        if let Some(position) = self.render_area(frame.area(), frame.buffer_mut()) {
            frame.set_cursor_position(position);
        }
    }

    pub(crate) fn render_tui_frame(&self, frame: &mut TuiFrame<'_>) {
        if let Some(position) = self.render_area(frame.area(), frame.buffer_mut()) {
            frame.set_cursor_style(self.bottom_pane.cursor_style());
            frame.set_cursor_position(position);
        }
    }

    fn render_area(&self, area: Rect, buf: &mut Buffer) -> Option<Position> {
        let bottom_height = self.bottom_pane.desired_height().min(area.height);
        let spacer_height = u16::from(area.height > bottom_height);
        let transcript_height = area.height.saturating_sub(bottom_height + spacer_height);
        let transcript_area = Rect {
            height: transcript_height,
            ..area
        };
        let bottom_area = Rect {
            y: area
                .y
                .saturating_add(transcript_height)
                .saturating_add(spacer_height),
            height: bottom_height,
            ..area
        };

        if transcript_area.height > 0 {
            self.transcript.render(transcript_area, buf);
        }
        self.bottom_pane.render(bottom_area, buf);
        self.bottom_pane.cursor_position(bottom_area)
    }

    fn drain_pending_history_lines(&mut self, width: u16) -> Vec<Line<'static>> {
        self.transcript.drain_pending_history_lines(width)
    }

    fn reflow_history_lines(&mut self, width: u16) -> Vec<Line<'static>> {
        self.transcript.reflow_history_lines(width)
    }

    fn desired_viewport_height(&self, width: u16) -> u16 {
        self.transcript
            .desired_height(width)
            .saturating_add(self.bottom_pane.desired_height())
            .saturating_add(1)
            .max(1)
    }

    fn take_terminal_clear_requested(&mut self) -> bool {
        let requested = self.terminal_clear_requested;
        self.terminal_clear_requested = false;
        requested
    }

    fn take_resize_reflow_requested(&mut self, width: u16) -> bool {
        let width_changed = self.last_render_width.is_some_and(|last| last != width);
        self.last_render_width = Some(width);
        let requested = self.resize_reflow_requested || width_changed;
        self.resize_reflow_requested = false;
        requested
    }

    fn submit_local_text(&mut self, text: String) {
        let trimmed = text.trim();
        match parse_slash_command(trimmed) {
            Ok(Some(command)) => {
                self.apply_slash_command(command);
                return;
            }
            Ok(None) => {}
            Err(error) => {
                self.local_error(format!("{error}"));
                return;
            }
        }
        self.local_user_message(text.clone());
        self.send_chat_command(ChatCommand::SubmitUserMessage { text });
    }

    fn apply_slash_command(&mut self, command: SlashCommand) {
        match command {
            SlashCommand::Refresh => self.send_chat_command(ChatCommand::Refresh),
            SlashCommand::Stats(value) => {
                let enabled = value.unwrap_or(!self.options.show_stats);
                self.options.show_stats = enabled;
                self.transcript.set_show_stats(enabled);
                self.resize_reflow_requested = true;
                self.local_notice(if enabled {
                    "Run statistics on."
                } else {
                    "Run statistics off."
                });
            }
            SlashCommand::Help => self.local_notice(command_help()),
            SlashCommand::Status => self.local_notice(format!(
                "{}\n\nSession: {}",
                self.connection_details, self.options.session_id
            )),
            SlashCommand::NewSession => self.send_chat_command(ChatCommand::NewSession),
            SlashCommand::Sessions(Some(session_id)) => {
                self.send_chat_command(ChatCommand::SwitchSession { session_id });
            }
            SlashCommand::Sessions(None) => self.send_chat_command(ChatCommand::ListSessions),
            SlashCommand::Quit => self.app_event_tx.exit(),
            SlashCommand::Model(Some(model)) => {
                self.send_chat_command(ChatCommand::SetDraftModel { model });
            }
            SlashCommand::Model(None) => {
                self.send_chat_command(ChatCommand::ListModels {
                    purpose: ModelPickerPurpose::Model,
                });
            }
            SlashCommand::Provider(Some(provider)) => {
                self.send_chat_command(ChatCommand::SetDraftProvider { provider });
            }
            SlashCommand::Provider(None) => {
                self.send_chat_command(ChatCommand::ListModels {
                    purpose: ModelPickerPurpose::Provider,
                });
            }
            // Effort and token pickers list models first, so their choices
            // follow the current model's efforts, limits and defaults.
            SlashCommand::Effort(SlashEffort::Pick) => {
                self.send_chat_command(ChatCommand::ListModels {
                    purpose: ModelPickerPurpose::Effort,
                });
            }
            SlashCommand::Effort(SlashEffort::Set(effort)) => {
                self.send_chat_command(ChatCommand::SetDraftReasoningEffort { effort });
            }
            SlashCommand::MaxTokens(SlashMaxTokens::Pick) => {
                self.send_chat_command(ChatCommand::ListModels {
                    purpose: ModelPickerPurpose::MaxTokens,
                });
            }
            SlashCommand::MaxTokens(SlashMaxTokens::Set(max_tokens)) => {
                self.send_chat_command(ChatCommand::SetDraftMaxTokens { max_tokens });
            }
            SlashCommand::SkillsList => {
                self.send_chat_command(ChatCommand::ListSkills);
            }
            SlashCommand::SkillPick => {
                self.send_chat_command(ChatCommand::PickSkill);
            }
            SlashCommand::SkillUse { skill_id } => {
                self.send_chat_command(ChatCommand::UseSkill { skill_id });
            }
            SlashCommand::Interrupt(reason) => {
                self.interrupt_active_run(reason);
            }
            SlashCommand::Steer(text) => {
                if text.trim().is_empty() {
                    self.local_error("/steer requires an instruction");
                } else if self.run_control_active {
                    self.send_chat_command(ChatCommand::SteerRun { text });
                } else {
                    self.local_error("/steer is only available while a run is active");
                }
            }
            SlashCommand::Approve { approval_id } => {
                self.send_chat_command(ChatCommand::RespondInteraction {
                    interaction_id: approval_id,
                    answer: None,
                    action: api::InteractionAction::Accept,
                    note: None,
                });
            }
            SlashCommand::Answer {
                interaction_id,
                answer,
            } => {
                self.send_chat_command(ChatCommand::RespondInteraction {
                    interaction_id,
                    action: api::InteractionAction::Accept,
                    answer: Some(answer),
                    note: None,
                });
            }
            SlashCommand::Reject { approval_id, note } => {
                self.send_chat_command(ChatCommand::RespondInteraction {
                    interaction_id: approval_id,
                    answer: None,
                    action: api::InteractionAction::Decline,
                    note,
                });
            }
        }
    }

    fn apply_picker_selection(&mut self, selection: PickerSelection) {
        match selection {
            PickerSelection::Model(model) => {
                self.send_chat_command(ChatCommand::SetDraftModel { model });
            }
            PickerSelection::Provider(provider) => {
                self.send_chat_command(ChatCommand::SetDraftProvider { provider });
            }
            PickerSelection::Route {
                provider,
                api_kind,
                model,
            } => {
                self.send_chat_command(ChatCommand::SetDraftRoute {
                    provider,
                    api_kind,
                    model,
                });
            }
            PickerSelection::ProviderModels(provider) => {
                self.bottom_pane.open_model_picker_for(&provider);
                self.app_event_tx.send(UiEvent::ComposerChanged);
            }
            PickerSelection::Effort(effort) => {
                self.send_chat_command(ChatCommand::SetDraftReasoningEffort { effort });
            }
            PickerSelection::MaxTokens(max_tokens) => {
                self.send_chat_command(ChatCommand::SetDraftMaxTokens { max_tokens });
            }
            PickerSelection::SlashCommand(command) => {
                self.apply_slash_command(command.command_without_args());
            }
            PickerSelection::Session(session_id) => {
                self.send_chat_command(ChatCommand::SwitchSession { session_id });
            }
            PickerSelection::Skill { skill_id } => {
                self.send_chat_command(ChatCommand::UseSkill { skill_id });
            }
        }
    }

    fn send_chat_command(&mut self, command: ChatCommand) {
        if let Err(error) = self.command_tx.send(command) {
            self.app_event_tx.chat(ChatEvent::Error(ChatErrorView {
                message: format!("chat driver is not available: {error}"),
                action: None,
            }));
        }
    }

    fn interrupt_active_run(&mut self, reason: Option<String>) {
        if self.run_control_active {
            self.send_chat_command(ChatCommand::InterruptRun { reason });
        } else {
            self.local_error("/interrupt is only available while a run is active");
        }
    }

    fn local_error(&mut self, content: impl Into<String>) {
        self.app_event_tx.chat(ChatEvent::Error(ChatErrorView {
            message: content.into(),
            action: None,
        }));
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.next_local_message = self.next_local_message.saturating_add(1);
        format!("{prefix}:{}", self.next_local_message)
    }

    fn local_notice(&mut self, content: impl Into<String>) {
        let id = self.next_id("local-notice");
        self.app_event_tx
            .chat(ChatEvent::TranscriptDelta(ChatDelta::AppendMessage {
                session_id: self.options.session_id.clone(),
                message: ChatMessageView {
                    id,
                    role: "system".into(),
                    content: content.into(),
                    ref_: None,
                },
            }));
    }

    fn local_user_message(&mut self, content: impl Into<String>) {
        let id = self.next_id("local-user");
        self.app_event_tx
            .chat(ChatEvent::TranscriptDelta(ChatDelta::AppendMessage {
                session_id: self.options.session_id.clone(),
                message: ChatMessageView {
                    id,
                    role: "user_pending".into(),
                    content: content.into(),
                    ref_: None,
                },
            }));
    }
}

fn command_help() -> &'static str {
    "commands: /new, /sessions, /skills, /skill, /model, /provider, /effort, /max-tokens, /interrupt, /steer, /approve, /reject, /status, /stats [on|off], /refresh, /help, /quit"
}

fn is_ctrl_c(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('c')) && key.modifiers.contains(KeyModifiers::CONTROL)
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
            | "waiting for a response"
            | "interaction settled"
            | "steering accepted"
            | "cancelling"
            | "paused"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::RunStatus;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use tokio::sync::mpsc;

    use crate::chat::protocol::{
        ChatConnectionInfo, ChatRunView, ChatSessionSummary, ChatSettingsView, ChatStatus,
        ChatTurn, run_status,
    };

    #[test]
    fn stats_toggle_is_local_and_requests_transcript_reflow() {
        let (tx, _events) = mpsc::unbounded_channel();
        let (command_tx, mut commands) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: GATEWAY_WORLD_ID.into(),
                session_id: "s-1".into(),
                show_tool_details: false,
                show_stats: false,
            },
            AppEventSender::new(tx),
            command_tx,
        );
        for (command, enabled) in [
            ("/stats", true),
            ("/stats", false),
            ("/stats on", true),
            ("/stats on", true),
            ("/stats off", false),
        ] {
            app.submit_local_text(command.into());
            assert_eq!(app.options.show_stats, enabled);
            assert!(app.take_resize_reflow_requested(80));
            assert!(commands.try_recv().is_err());
        }
    }

    #[test]
    fn status_shows_current_session_locally_without_submitting_agent_input() {
        let (tx, mut events) = mpsc::unbounded_channel();
        let (command_tx, mut commands) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: GATEWAY_WORLD_ID.into(),
                session_id: "old-session".into(),
                show_tool_details: false,
                show_stats: false,
            },
            AppEventSender::new(tx),
            command_tx,
        );
        app.connection_details = "Connection: production\nUniverse: customer-a".into();
        app.handle_ui_event(
            UiEvent::Chat(ChatEvent::HistoryReset {
                session_id: "current-session".into(),
            }),
            &FrameRequester::test_dummy(),
        );
        app.submit_local_text("/status".into());
        assert!(commands.try_recv().is_err());
        let mut content = None;
        while let Ok(event) = events.try_recv() {
            if let UiEvent::Chat(ChatEvent::TranscriptDelta(ChatDelta::AppendMessage {
                message,
                ..
            })) = event
            {
                content = Some(message.content);
            }
        }
        let content = content.expect("local status notice");
        assert!(content.contains("Connection: production"));
        assert!(content.contains("Universe: customer-a"));
        assert!(content.contains("Session: current-session"));
        assert!(!content.contains("old-session"));
    }

    #[test]
    fn shell_renders_fake_cells() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let app_event_tx = AppEventSender::new(tx);
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6a".into(),
                session_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6b".into(),
                show_tool_details: false,
                show_stats: false,
            },
            app_event_tx,
            command_tx,
        );
        for event in fixture_events(&app.options) {
            app.handle_ui_event(UiEvent::Chat(event), &FrameRequester::test_dummy());
        }
        let history = app.drain_pending_history_lines(80);
        let history_text = history
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(history_text.contains("Hello from Lightspeed Chat."));
        assert!(history_text.contains("Simulated assistant response."));

        let backend = TestBackend::new(80, 16);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let rendered = format!("{}", terminal.backend());
        let expected = snapshot_lines([
            pad(""),
            pad(""),
            pad(""),
            pad(""),
            pad(""),
            pad(""),
            pad(""),
            pad(""),
            pad(""),
            pad(""),
            pad(""),
            pad(""),
            pad(""),
            pad("> "),
            pad(""),
            pad("TUI shell · 018f2a66… · gpt-6.2-sol · effort default"),
        ]);

        assert_eq!(rendered, expected);
    }

    #[test]
    fn submit_local_text_echoes_user_message_immediately() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let app_event_tx = AppEventSender::new(tx);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6a".into(),
                session_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6b".into(),
                show_tool_details: false,
                show_stats: false,
            },
            app_event_tx,
            command_tx,
        );

        app.submit_local_text("hello now".into());

        let event = rx.try_recv().expect("local echo event");
        app.handle_ui_event(event, &FrameRequester::test_dummy());
        let command = command_rx.try_recv().expect("submit command");
        assert_eq!(
            command,
            ChatCommand::SubmitUserMessage {
                text: "hello now".into()
            }
        );

        let backend = TestBackend::new(80, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        assert!(format!("{}", terminal.backend()).contains("hello now"));
    }

    #[test]
    fn slash_effort_with_argument_sends_setting_command() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let app_event_tx = AppEventSender::new(tx);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6a".into(),
                session_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6b".into(),
                show_tool_details: false,
                show_stats: false,
            },
            app_event_tx,
            command_tx,
        );

        app.submit_local_text("/effort high".into());

        assert_eq!(
            command_rx.try_recv().expect("setting command"),
            ChatCommand::SetDraftReasoningEffort {
                effort: Some("high".into())
            }
        );
    }

    #[test]
    fn slash_skill_commands_send_driver_commands() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let app_event_tx = AppEventSender::new(tx);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6a".into(),
                session_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6b".into(),
                show_tool_details: false,
                show_stats: false,
            },
            app_event_tx,
            command_tx,
        );

        app.submit_local_text("/skills".into());
        assert_eq!(
            command_rx.try_recv().expect("list command"),
            ChatCommand::ListSkills
        );

        app.run_control_active = true;
        app.submit_local_text("/skill".into());
        assert_eq!(
            command_rx.try_recv().expect("pick command"),
            ChatCommand::PickSkill
        );

        app.submit_local_text("/skill lightspeed:review".into());
        assert_eq!(
            command_rx.try_recv().expect("use command"),
            ChatCommand::UseSkill {
                skill_id: "lightspeed:review".into(),
            }
        );
    }

    #[test]
    fn model_command_discovers_then_picker_sets_route() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let app_event_tx = AppEventSender::new(tx);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6a".into(),
                session_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6b".into(),
                show_tool_details: false,
                show_stats: false,
            },
            app_event_tx,
            command_tx,
        );
        for event in fixture_events(&app.options) {
            app.handle_ui_event(UiEvent::Chat(event), &FrameRequester::test_dummy());
        }

        app.submit_local_text("/provider".into());
        assert_eq!(
            command_rx.try_recv().expect("list command"),
            ChatCommand::ListModels {
                purpose: ModelPickerPurpose::Provider,
            }
        );

        let models = serde_json::from_value(serde_json::json!([{
            "providerId": "anthropic",
            "apiKind": "anthropic:messages",
            "model": "claude-opus-5-5",
            "displayName": "Claude Opus 5.5",
            "capabilities": {},
            "source": "provider",
            "fetchedAtMs": 0,
        }]))
        .expect("models");
        let providers = serde_json::from_value(serde_json::json!([{
            "providerId": "anthropic",
            "apiKinds": ["anthropic:messages"],
            "credential": "configured",
            "credentialSource": "universe",
        }]))
        .expect("providers");
        app.handle_ui_event(
            UiEvent::Chat(ChatEvent::ModelsListed {
                purpose: ModelPickerPurpose::Provider,
                models,
                providers,
                api_kinds: Vec::new(),
            }),
            &FrameRequester::test_dummy(),
        );
        // Provider row, then the model picker it opens.
        for _ in 0..2 {
            app.handle_terminal_event(
                Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
                &FrameRequester::test_dummy(),
            );
            app.handle_terminal_event(
                Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                &FrameRequester::test_dummy(),
            );
        }

        assert_eq!(
            command_rx.try_recv().expect("route command"),
            ChatCommand::SetDraftRoute {
                provider: "anthropic".into(),
                api_kind: "anthropic:messages".into(),
                model: "claude-opus-5-5".into(),
            }
        );
    }

    #[test]
    fn skills_list_event_opens_picker_and_selection_uses_skill() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let app_event_tx = AppEventSender::new(tx);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6a".into(),
                session_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6b".into(),
                show_tool_details: false,
                show_stats: false,
            },
            app_event_tx,
            command_tx,
        );

        app.handle_ui_event(
            UiEvent::Chat(ChatEvent::SkillsListed {
                session_id: app.options.session_id.clone(),
                catalogs: vec![api::SkillCatalogView {
                    source: api::SkillCatalogSource::Vfs,
                    availability: api::SkillCatalogAvailability::Available,
                    warnings: vec![],
                    catalog_ref: Some("sha256:catalog".into()),
                    skills: vec![api::SkillListItem {
                        skill_id: "lightspeed:review".into(),
                        name: "Review".into(),
                        description: "Review diffs".into(),
                        short_description: Some("review changes".into()),
                        enabled: true,
                        location: api::SkillLocationView {
                            skill_dir_path: "/skills/review".into(),
                            skill_doc_path: "/skills/review/SKILL.md".into(),
                        },
                    }],
                }],
            }),
            &FrameRequester::test_dummy(),
        );

        app.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &FrameRequester::test_dummy(),
        );

        assert_eq!(
            command_rx.try_recv().expect("use command"),
            ChatCommand::UseSkill {
                skill_id: "lightspeed:review".into(),
            }
        );
    }

    #[test]
    fn slash_interrupt_requires_active_run() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let app_event_tx = AppEventSender::new(tx);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6a".into(),
                session_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6b".into(),
                show_tool_details: false,
                show_stats: false,
            },
            app_event_tx,
            command_tx,
        );

        app.submit_local_text("/interrupt wait".into());
        assert!(command_rx.try_recv().is_err());
        let event = rx.try_recv().expect("local error");
        assert!(
            matches!(event, UiEvent::Chat(ChatEvent::Error(error)) if error.message.contains("/interrupt is only available"))
        );

        app.run_control_active = true;
        app.submit_local_text("/interrupt wait".into());
        assert_eq!(
            command_rx.try_recv().expect("interrupt command"),
            ChatCommand::InterruptRun {
                reason: Some("wait".into())
            }
        );
    }

    #[test]
    fn slash_steer_requires_active_run() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let app_event_tx = AppEventSender::new(tx);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6a".into(),
                session_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6b".into(),
                show_tool_details: false,
                show_stats: false,
            },
            app_event_tx,
            command_tx,
        );

        app.submit_local_text("/steer focus on tests".into());
        assert!(command_rx.try_recv().is_err());
        let event = rx.try_recv().expect("local error");
        assert!(
            matches!(event, UiEvent::Chat(ChatEvent::Error(error)) if error.message.contains("/steer is only available"))
        );

        app.run_control_active = true;
        app.submit_local_text("/steer focus on tests".into());
        assert_eq!(
            command_rx.try_recv().expect("steer command"),
            ChatCommand::SteerRun {
                text: "focus on tests".into()
            }
        );
    }

    #[test]
    fn ctrl_c_interrupts_active_run() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let app_event_tx = AppEventSender::new(tx);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6a".into(),
                session_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6b".into(),
                show_tool_details: false,
                show_stats: false,
            },
            app_event_tx,
            command_tx,
        );
        app.run_control_active = true;

        app.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            &FrameRequester::test_dummy(),
        );

        assert_eq!(
            command_rx.try_recv().expect("interrupt command"),
            ChatCommand::InterruptRun { reason: None }
        );
    }

    #[test]
    fn slash_effort_opens_picker_and_enter_confirms_selection() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let app_event_tx = AppEventSender::new(tx);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6a".into(),
                session_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6b".into(),
                show_tool_details: false,
                show_stats: false,
            },
            app_event_tx,
            command_tx,
        );
        for event in fixture_events(&app.options) {
            app.handle_ui_event(UiEvent::Chat(event), &FrameRequester::test_dummy());
        }

        app.submit_local_text("/effort".into());
        assert_eq!(
            command_rx.try_recv().expect("list command"),
            ChatCommand::ListModels {
                purpose: ModelPickerPurpose::Effort,
            }
        );
        let models = serde_json::from_value(serde_json::json!([{
            "providerId": "openai-responses",
            "apiKind": "openai:responses",
            "model": "gpt-6.2-sol",
            "displayName": "gpt-6.2-sol",
            "capabilities": {},
            "defaults": { "reasoningEffort": "medium" },
            "source": "provider",
            "fetchedAtMs": 0,
        }]))
        .expect("models");
        // The model's efforts are unknown, so the API kind's vocabulary applies.
        app.handle_ui_event(
            UiEvent::Chat(ChatEvent::ModelsListed {
                purpose: ModelPickerPurpose::Effort,
                models,
                providers: Vec::new(),
                api_kinds: vec![api::ModelApiKindView {
                    api_kind: "openai:responses".into(),
                    reasoning_efforts: vec!["none".into(), "low".into(), "high".into()],
                }],
            }),
            &FrameRequester::test_dummy(),
        );
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let rendered = format!("{}", terminal.backend());
        assert!(rendered.contains("model default: medium"));
        for _ in 0..2 {
            app.handle_terminal_event(
                Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
                &FrameRequester::test_dummy(),
            );
        }
        app.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &FrameRequester::test_dummy(),
        );

        assert_eq!(
            command_rx.try_recv().expect("picker command"),
            ChatCommand::SetDraftReasoningEffort {
                effort: Some("low".into())
            }
        );
    }

    #[test]
    fn slash_max_tokens_lists_models_and_offers_the_model_limit() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let app_event_tx = AppEventSender::new(tx);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6a".into(),
                session_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6b".into(),
                show_tool_details: false,
                show_stats: false,
            },
            app_event_tx,
            command_tx,
        );
        for event in fixture_events(&app.options) {
            app.handle_ui_event(UiEvent::Chat(event), &FrameRequester::test_dummy());
        }

        app.submit_local_text("/max-tokens".into());
        assert_eq!(
            command_rx.try_recv().expect("list command"),
            ChatCommand::ListModels {
                purpose: ModelPickerPurpose::MaxTokens,
            }
        );
        let models = serde_json::from_value(serde_json::json!([{
            "providerId": "openai-responses",
            "apiKind": "openai:responses",
            "model": "gpt-6.2-sol",
            "displayName": "gpt-6.2-sol",
            "capabilities": { "maxOutputTokens": 4096 },
            "defaults": { "maxOutputTokens": 2048 },
            "source": "provider",
            "fetchedAtMs": 0,
        }]))
        .expect("models");
        app.handle_ui_event(
            UiEvent::Chat(ChatEvent::ModelsListed {
                purpose: ModelPickerPurpose::MaxTokens,
                models,
                providers: Vec::new(),
                api_kinds: Vec::new(),
            }),
            &FrameRequester::test_dummy(),
        );
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let rendered = format!("{}", terminal.backend());
        assert!(rendered.contains("model default: 2048"));
        assert!(!rendered.contains("8192"));
        // default, 1024, 2048, then the model's 4096 limit.
        for _ in 0..3 {
            app.handle_terminal_event(
                Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
                &FrameRequester::test_dummy(),
            );
        }
        app.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &FrameRequester::test_dummy(),
        );

        assert_eq!(
            command_rx.try_recv().expect("picker command"),
            ChatCommand::SetDraftMaxTokens {
                max_tokens: Some(4096)
            }
        );
    }

    #[test]
    fn slash_prefix_filters_commands_and_enter_opens_selected_picker() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let app_event_tx = AppEventSender::new(tx);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6a".into(),
                session_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6b".into(),
                show_tool_details: false,
                show_stats: false,
            },
            app_event_tx,
            command_tx,
        );
        for event in fixture_events(&app.options) {
            app.handle_ui_event(UiEvent::Chat(event), &FrameRequester::test_dummy());
        }

        for ch in ['/', 'm', 'o'] {
            app.handle_terminal_event(
                Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
                &FrameRequester::test_dummy(),
            );
        }

        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let rendered = format!("{}", terminal.backend());
        assert!(rendered.contains("/model"));
        assert!(!rendered.contains("/provider"));

        app.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &FrameRequester::test_dummy(),
        );
        assert_eq!(
            command_rx.try_recv().expect("list command"),
            ChatCommand::ListModels {
                purpose: ModelPickerPurpose::Model,
            }
        );
        // Empty discovery lists only the current model; no built-in choices.
        app.handle_ui_event(
            UiEvent::Chat(ChatEvent::ModelsListed {
                purpose: ModelPickerPurpose::Model,
                models: Vec::new(),
                providers: Vec::new(),
                api_kinds: Vec::new(),
            }),
            &FrameRequester::test_dummy(),
        );

        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let rendered = format!("{}", terminal.backend());
        assert!(rendered.contains("current model (not listed by provider)"));
        assert!(!rendered.contains("gpt-6.1-terra"));
    }

    #[test]
    fn sessions_event_opens_picker_and_selection_switches_session() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let app_event_tx = AppEventSender::new(tx);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let mut app = ChatTuiApp::new(
            ChatTuiViewOptions {
                world_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6a".into(),
                session_id: "018f2a66-31cc-7b25-a4f7-37e3310fdc6b".into(),
                show_tool_details: false,
                show_stats: false,
            },
            app_event_tx,
            command_tx,
        );
        let target_session = "018f2a66-31cc-7b25-a4f7-37e3310fdc6c".to_string();

        app.handle_ui_event(
            UiEvent::Chat(ChatEvent::SessionsListed {
                world_id: app.options.world_id.clone(),
                sessions: vec![
                    ChatSessionSummary {
                        session_id: app.options.session_id.clone(),
                        lifecycle: None,
                        updated_at_ns: Some(2),
                        run_count: 1,
                        provider: Some("openai-responses".into()),
                        model: Some("gpt-6.2-sol".into()),
                        active_run: None,
                    },
                    ChatSessionSummary {
                        session_id: target_session.clone(),
                        lifecycle: None,
                        updated_at_ns: Some(1),
                        run_count: 0,
                        provider: None,
                        model: None,
                        active_run: None,
                    },
                ],
            }),
            &FrameRequester::test_dummy(),
        );

        app.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            &FrameRequester::test_dummy(),
        );
        app.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &FrameRequester::test_dummy(),
        );

        assert_eq!(
            command_rx.try_recv().expect("switch command"),
            ChatCommand::SwitchSession {
                session_id: target_session
            }
        );
    }

    fn pad(line: &str) -> String {
        format!("{line:<80}")
    }

    fn snapshot_lines(lines: impl IntoIterator<Item = String>) -> String {
        lines
            .into_iter()
            .map(|line| format!("\"{line}\"\n"))
            .collect()
    }

    fn fixture_events(options: &ChatTuiViewOptions) -> Vec<ChatEvent> {
        let settings = Box::new(ChatSettingsView {
            provider: "openai-responses".into(),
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
        });
        vec![
            ChatEvent::Connected(ChatConnectionInfo {
                world_id: options.world_id.clone(),
                session_id: options.session_id.clone(),
                journal_next_from: None,
                settings: settings.clone(),
            }),
            ChatEvent::TranscriptDelta(ChatDelta::ReplaceTurns {
                session_id: options.session_id.clone(),
                turns: vec![ChatTurn {
                    steps: vec![],
                    turn_id: "tui-shell".into(),
                    user: Some(ChatMessageView {
                        id: "tui-user".into(),
                        role: "user".into(),
                        content: "Hello from Lightspeed Chat.".into(),
                        ref_: None,
                    }),
                    assistant_reasoning: None,
                    assistant: Some(ChatMessageView {
                        id: "tui-assistant".into(),
                        role: "assistant".into(),
                        content: "Simulated assistant response. Live engine wiring comes next."
                            .into(),
                        ref_: None,
                    }),
                    run: Some(ChatRunView {
                        id: "tui-run".into(),
                        run_seq: 0,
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
                    }),
                    tool_chains: Vec::new(),
                }],
            }),
            ChatEvent::StatusChanged(ChatStatus {
                session_id: options.session_id.clone(),
                status: "TUI shell".into(),
                detail: None,
                settings,
            }),
        ]
    }
}
