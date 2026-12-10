use api::{RunStatus, SessionActivity, SessionLifecycleStatus};
use serde::{Deserialize, Serialize};

pub(crate) const GATEWAY_WORLD_ID: &str = "gateway";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatDraftSettings {
    /// Model route: the requested one when `route_requested`, otherwise the
    /// session's resolved universe default (empty until a session is read).
    pub provider: String,
    pub api_kind: String,
    pub model: String,
    /// The route was chosen by a flag or picker and is sent with session
    /// starts and runs; otherwise the universe's default applies.
    #[serde(default)]
    pub route_requested: bool,
    /// Effort sent with session starts and runs, in the model's vocabulary
    /// (`"none"` is a value). `None` sends nothing, so the session's effort,
    /// then the model's default, applies.
    pub reasoning_effort: Option<String>,
    pub max_tokens: Option<u32>,
    pub web_search: Option<bool>,
    pub web_fetch: Option<bool>,
    /// Send no feature grants at all: the true secure default (model +
    /// runs only) instead of the CLI's dev feature set.
    #[serde(default)]
    pub bare: bool,
}

impl Default for ChatDraftSettings {
    fn default() -> Self {
        Self {
            provider: String::new(),
            api_kind: String::new(),
            model: String::new(),
            route_requested: false,
            reasoning_effort: default_reasoning_effort_from_env(),
            max_tokens: std::env::var("LIGHTSPEED_CHAT_MAX_TOKENS")
                .ok()
                .and_then(|value| value.parse::<u32>().ok()),
            web_search: None,
            web_fetch: None,
            bare: false,
        }
    }
}

/// An unparsable value is ignored, leaving the session or model default.
fn default_reasoning_effort_from_env() -> Option<String> {
    std::env::var("LIGHTSPEED_CHAT_REASONING_EFFORT")
        .ok()
        .and_then(|value| parse_reasoning_effort(&value).ok().flatten())
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum ChatCommand {
    SubmitUserMessage {
        text: String,
    },
    SetDraftProvider {
        provider: String,
    },
    SetDraftModel {
        model: String,
    },
    /// Provider, API kind, and model chosen together from discovery.
    SetDraftRoute {
        provider: String,
        api_kind: String,
        model: String,
    },
    /// Discover models through `models/list`, then open the picker for `purpose`.
    ListModels {
        purpose: ModelPickerPurpose,
    },
    /// `None` returns to the session or model default.
    SetDraftReasoningEffort {
        effort: Option<String>,
    },
    SetDraftMaxTokens {
        max_tokens: Option<u32>,
    },
    ListSessions,
    ListSkills,
    PickSkill,
    UseSkill {
        skill_id: String,
    },
    NewSession,
    SteerRun {
        text: String,
    },
    InterruptRun {
        reason: Option<String>,
    },
    /// Approve, reject, answer or dismiss an open interaction. `answer` fills
    /// a question's single field.
    RespondInteraction {
        interaction_id: String,
        action: api::InteractionAction,
        answer: Option<String>,
        note: Option<String>,
    },
    PauseSession,
    ResumeSession,
    SwitchSession {
        session_id: String,
    },
    Refresh,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ChatEvent {
    Connected(ChatConnectionInfo),
    SessionsListed {
        world_id: String,
        sessions: Vec<ChatSessionSummary>,
    },
    SkillsListed {
        session_id: String,
        catalogs: Vec<api::SkillCatalogView>,
    },
    /// `models/list` result that opens the picker for `purpose`.
    ModelsListed {
        purpose: ModelPickerPurpose,
        models: Vec<api::ModelView>,
        providers: Vec<api::ModelProviderDiscoveryView>,
        /// Effort vocabulary per agent API kind, offered for a model whose
        /// own efforts are unknown.
        #[serde(default)]
        api_kinds: Vec<api::ModelApiKindView>,
    },
    SessionSelected(ChatSessionSummary),
    HistoryReset {
        session_id: String,
    },
    TranscriptDelta(ChatDelta),
    /// Every live draft of the followed session, in display order.
    LiveDrafts {
        items: Vec<api::SessionDraftItemView>,
    },
    RunChanged(ChatRunView),
    ApprovalsPending {
        session_id: String,
        run_id: String,
        approvals: Vec<api::InteractionView>,
    },
    ToolChainsChanged {
        session_id: String,
        chains: Vec<ChatToolChainView>,
    },
    CompactionsChanged {
        session_id: String,
        compactions: Vec<ChatCompactionView>,
    },
    StatusChanged(ChatStatus),
    Reconnecting {
        from: u64,
        reason: String,
    },
    Error(ChatErrorView),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatConnectionInfo {
    pub world_id: String,
    pub session_id: String,
    pub journal_next_from: Option<u64>,
    /// Boxed to keep `ChatEvent` small.
    pub settings: Box<ChatSettingsView>,
}

pub(crate) fn approval_subject_text(subject: &api::InteractionSubjectView) -> String {
    match subject {
        api::InteractionSubjectView::McpToolCall {
            server_label,
            tool_name,
            arguments_preview,
            ..
        } => format!("{tool_name} on {server_label}\n{arguments_preview}"),
        api::InteractionSubjectView::ExternalAgent { title, options } => {
            if options.is_empty() {
                title.clone()
            } else {
                format!("{title}\n{}", options.join(" / "))
            }
        }
        api::InteractionSubjectView::Question { message } => message.clone(),
    }
}

/// How to answer an open interaction from the chat: a question lists its
/// options and takes `/answer`; anything else takes `/approve` or `/reject`.
pub(crate) fn interaction_prompt(interaction: &api::InteractionView) -> String {
    let id = &interaction.interaction_id;
    let subject = approval_subject_text(&interaction.subject);
    match interaction.kind {
        api::InteractionKind::Approval => {
            format!("approval required: {subject}\n/approve {id}  or  /reject {id} [note]")
        }
        api::InteractionKind::Input => {
            let options = interaction
                .fields
                .iter()
                .filter_map(|field| match &field.input {
                    api::InteractionFieldInputView::Choice { options, .. } => Some(
                        options
                            .iter()
                            .map(|option| option.label.clone().unwrap_or(option.value.clone()))
                            .collect::<Vec<_>>()
                            .join(" / "),
                    ),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let mut text = format!("question: {subject}");
            for line in options {
                text.push_str(&format!("\noptions: {line}"));
            }
            text.push_str(&format!("\n/answer {id} <answer>  or  /reject {id}"));
            text
        }
    }
}

/// Which picker a `models/list` request feeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ModelPickerPurpose {
    Model,
    Provider,
    /// Effort choices come from the current model's efforts, or its API
    /// kind's vocabulary, and name the model's default.
    Effort,
    /// Token choices stay within the current model's output limit and name
    /// the model's default.
    MaxTokens,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatSettingsView {
    pub provider: String,
    pub api_kind: String,
    pub model: String,
    /// API kind the session is pinned to, from the last `session/read`;
    /// model choices must keep it. `None` until the session is read.
    #[serde(default)]
    pub session_api_kind: Option<String>,
    /// Configured provider identity, fixed for the session lifetime.
    #[serde(default)]
    pub session_provider: Option<Box<str>>,
    /// The draft's effort; `None` leaves the session or model default.
    pub reasoning_effort: Option<String>,
    pub max_tokens: Option<u32>,
    pub provider_editable: bool,
    pub model_editable: bool,
    pub effort_editable: bool,
    pub max_tokens_editable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatSessionSummary {
    pub session_id: String,
    pub lifecycle: Option<ChatSessionLifecycle>,
    pub updated_at_ns: Option<u64>,
    pub run_count: u64,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub active_run: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChatSessionLifecycle {
    Idle,
    Active,
    Closed,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatStatus {
    pub session_id: String,
    pub status: String,
    pub detail: Option<String>,
    /// Boxed to keep `ChatEvent` small.
    pub settings: Box<ChatSettingsView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatErrorView {
    pub message: String,
    pub action: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ChatDelta {
    ReplaceTurns {
        session_id: String,
        turns: Vec<ChatTurn>,
    },
    AppendMessage {
        session_id: String,
        message: ChatMessageView,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatTurn {
    pub turn_id: String,
    /// An external agent's run in commit order: its messages, reasoning and
    /// tool steps. When present they render in place of the reply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<ChatTurnStep>,
    pub user: Option<ChatMessageView>,
    #[serde(default)]
    pub assistant_reasoning: Option<ChatReasoningView>,
    pub assistant: Option<ChatMessageView>,
    pub run: Option<ChatRunView>,
    pub tool_chains: Vec<ChatToolChainView>,
}

/// One step of a turn whose engine reports its conversation as it commits.
/// A tool step holds one call, with its result once that commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ChatTurnStep {
    Message(ChatMessageView),
    Reasoning(ChatReasoningView),
    Tools(ChatToolChainView),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatMessageView {
    pub id: String,
    pub role: String,
    pub content: String,
    pub ref_: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatReasoningView {
    pub id: String,
    pub content: String,
    pub ref_: Option<String>,
    pub output_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatRunView {
    pub id: String,
    pub run_seq: u64,
    pub lifecycle: RunStatus,
    pub status: ChatProgressStatus,
    pub provider: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
    pub input_refs: Vec<String>,
    pub output_ref: Option<String>,
    pub started_at_ns: u64,
    pub updated_at_ns: u64,
    /// Boxed: most run events carry none, and this keeps `ChatEvent` small.
    #[serde(default)]
    pub stats: Box<ChatRunStats>,
}

/// Per-run statistics shown under a finished turn. Every field is optional:
/// usage and duration come from the run summary, tool calls from the run
/// detail, and model calls/context only from generation events this client
/// observed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatRunStats {
    /// Provider token usage summed over the run's generations.
    pub usage: Option<api::LlmUsageView>,
    pub duration_ms: Option<u64>,
    pub tool_calls: Option<usize>,
    pub model_calls: Option<u32>,
    /// Prompt size of the run's last generation: the context window in use.
    pub context_tokens: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatToolChainView {
    pub id: String,
    pub title: String,
    pub status: ChatProgressStatus,
    #[serde(default)]
    pub reasoning: Option<ChatReasoningView>,
    pub calls: Vec<ChatToolCallView>,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatToolCallView {
    pub id: String,
    pub tool_id: Option<String>,
    pub tool_name: String,
    pub status: ChatProgressStatus,
    pub group_index: Option<u64>,
    pub parallel_safe: Option<bool>,
    pub resource_key: Option<String>,
    pub arguments_preview: Option<String>,
    pub result_preview: Option<String>,
    pub error: Option<String>,
    pub display: Option<ChatToolCallDisplayView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatToolCallDisplayView {
    pub group: ChatToolDisplayGroup,
    pub verb: String,
    pub target: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ChatToolDisplayGroup {
    Explore,
    Edit,
    Execute,
    Code,
    Mcp,
    Agent,
    Bot,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatCompactionView {
    pub id: String,
    pub status: ChatProgressStatus,
    pub reason: Option<String>,
    pub before_tokens: Option<u64>,
    pub after_tokens: Option<u64>,
    pub artifact_ref: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChatProgressStatus {
    Queued,
    Running,
    Waiting,
    Succeeded,
    Failed,
    Cancelled,
    Stale,
    Unknown,
}

/// Parses an effort token. `""` and `default` give `None` (the session or
/// model default); `off` is `none` and `med` is `medium`. Any other token is
/// kept as typed: the server checks it against the model's efforts.
pub(crate) fn parse_reasoning_effort(value: &str) -> anyhow::Result<Option<String>> {
    let value = value.trim().to_ascii_lowercase();
    match value.as_str() {
        "" | "default" => Ok(None),
        "off" => Ok(Some("none".to_owned())),
        "med" => Ok(Some("medium".to_owned())),
        token
            if token
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') =>
        {
            Ok(Some(value))
        }
        other => anyhow::bail!(
            "invalid reasoning effort '{other}' (expected an effort such as low, medium, high or none, or default)"
        ),
    }
}

pub(crate) fn reasoning_effort_label(value: Option<&str>) -> &str {
    value.unwrap_or("default")
}

pub(crate) fn run_status(status: RunStatus) -> ChatProgressStatus {
    match status {
        RunStatus::Queued => ChatProgressStatus::Queued,
        RunStatus::Running | RunStatus::Parked | RunStatus::Cancelling => {
            ChatProgressStatus::Running
        }
        RunStatus::Completed => ChatProgressStatus::Succeeded,
        RunStatus::Failed => ChatProgressStatus::Failed,
        RunStatus::Cancelled => ChatProgressStatus::Cancelled,
    }
}

/// One-line run summary, e.g.
/// `12.3s · in 38.1k (cache 81%: 31.0k read, 312 write) · out 850 · 3 model calls · 7 tool calls · context 14.2k`.
/// Cache reads and writes are already included in `inputTokens`.
pub(crate) fn run_stats_summary(stats: &ChatRunStats) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(ms) = stats.duration_ms {
        parts.push(compact_duration(ms));
    }
    if let Some(usage) = stats.usage.as_ref() {
        if let Some(input) = usage.input_tokens {
            let cache = [
                usage
                    .cached_input_tokens
                    .map(|n| format!("{} read", compact_count(n))),
                usage
                    .cache_write_input_tokens
                    .map(|n| format!("{} write", compact_count(n))),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
            if cache.is_empty() {
                parts.push(format!("in {}", compact_count(input)));
            } else {
                let hit = usage
                    .cached_input_tokens
                    .filter(|_| input > 0)
                    .map(|read| format!(" {}%", u64::from(read) * 100 / u64::from(input)))
                    .unwrap_or_default();
                parts.push(format!(
                    "in {} (cache{hit}: {})",
                    compact_count(input),
                    cache.join(", ")
                ));
            }
        }
        if let Some(output) = usage.output_tokens {
            parts.push(format!("out {}", compact_count(output)));
        }
        if let Some(reasoning) = usage.reasoning_tokens.filter(|n| *n > 0) {
            parts.push(format!("reasoning {}", compact_count(reasoning)));
        }
    }
    if let Some(calls) = stats.model_calls {
        parts.push(plural(u64::from(calls), "model call"));
    }
    if let Some(calls) = stats.tool_calls.filter(|n| *n > 0) {
        parts.push(plural(calls as u64, "tool call"));
    }
    if let Some(context) = stats.context_tokens {
        parts.push(format!("context {}", compact_count(context)));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn plural(n: u64, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

fn compact_duration(ms: u64) -> String {
    match ms {
        0..1_000 => format!("{ms}ms"),
        1_000..60_000 => format!("{:.1}s", ms as f64 / 1_000.0),
        _ => {
            let secs = ms / 1_000;
            format!("{}m {:02}s", secs / 60, secs % 60)
        }
    }
}

fn compact_count(n: u32) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", f64::from(n) / 1_000.0),
        _ => format!("{:.1}M", f64::from(n) / 1_000_000.0),
    }
}

/// What the chat shows for a session: a new one is idle until its first run opens it,
/// and only `session/read` can report a stopped execution, so a caller without that
/// fact passes `false`.
pub(crate) fn session_lifecycle(
    lifecycle_status: SessionLifecycleStatus,
    activity: SessionActivity,
    execution_stopped: bool,
) -> ChatSessionLifecycle {
    match (lifecycle_status, activity) {
        (SessionLifecycleStatus::Closed, _) => ChatSessionLifecycle::Closed,
        _ if execution_stopped => ChatSessionLifecycle::Error,
        (_, SessionActivity::Idle) => ChatSessionLifecycle::Idle,
        (_, SessionActivity::Working | SessionActivity::Waiting) => ChatSessionLifecycle::Active,
    }
}

pub(crate) fn session_lifecycle_text(lifecycle: ChatSessionLifecycle) -> &'static str {
    match lifecycle {
        ChatSessionLifecycle::Idle => "idle",
        ChatSessionLifecycle::Active => "active",
        ChatSessionLifecycle::Closed => "closed",
        ChatSessionLifecycle::Error => "error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_lifecycle_answers_closed_first_and_reads_a_stopped_execution_as_error() {
        use SessionActivity::{Idle, Waiting, Working};
        use SessionLifecycleStatus::{Closed, New, Open};
        for (lifecycle, activity, stopped, expected) in [
            (New, Idle, false, ChatSessionLifecycle::Idle),
            (Open, Idle, false, ChatSessionLifecycle::Idle),
            (Open, Working, false, ChatSessionLifecycle::Active),
            (Open, Waiting, false, ChatSessionLifecycle::Active),
            (Open, Working, true, ChatSessionLifecycle::Error),
            (Closed, Idle, true, ChatSessionLifecycle::Closed),
        ] {
            assert_eq!(
                session_lifecycle(lifecycle, activity, stopped),
                expected,
                "{lifecycle:?} {activity:?} {stopped}"
            );
        }
    }

    #[test]
    fn parse_reasoning_effort_leaves_default_to_the_model_and_keeps_none() {
        assert_eq!(parse_reasoning_effort("default").expect("default"), None);
        assert_eq!(parse_reasoning_effort("  ").expect("blank"), None);
        assert_eq!(
            parse_reasoning_effort("none").expect("none").as_deref(),
            Some("none")
        );
        assert_eq!(
            parse_reasoning_effort("off").expect("off").as_deref(),
            Some("none")
        );
        assert_eq!(
            parse_reasoning_effort(" MED ").expect("med").as_deref(),
            Some("medium")
        );
        assert_eq!(
            parse_reasoning_effort("xhigh").expect("xhigh").as_deref(),
            Some("xhigh")
        );
        assert!(parse_reasoning_effort("very high").is_err());
    }

    #[test]
    fn draft_settings_with_old_effort_values_still_decode() {
        let settings: ChatDraftSettings = serde_json::from_value(serde_json::json!({
            "provider": "openai",
            "api_kind": "openai:responses",
            "model": "gpt-6.2-sol",
            "reasoning_effort": "high",
            "max_tokens": null,
            "web_search": null,
            "web_fetch": null,
        }))
        .expect("settings");
        assert_eq!(settings.reasoning_effort.as_deref(), Some("high"));
    }

    #[test]
    fn run_stats_summary_shows_cache_split_and_skips_missing_fields() {
        let stats = ChatRunStats {
            usage: Some(api::LlmUsageView {
                input_tokens: Some(38_100),
                output_tokens: Some(850),
                reasoning_tokens: Some(0),
                total_tokens: Some(38_950),
                cached_input_tokens: Some(31_000),
                cache_write_input_tokens: Some(312),
            }),
            duration_ms: Some(12_345),
            tool_calls: Some(7),
            model_calls: Some(3),
            context_tokens: Some(14_200),
        };
        assert_eq!(
            run_stats_summary(&stats).as_deref(),
            Some(
                "12.3s · in 38.1k (cache 81%: 31.0k read, 312 write) · out 850 \
                 · 3 model calls · 7 tool calls · context 14.2k"
            )
        );

        let sparse = ChatRunStats {
            usage: Some(api::LlmUsageView {
                input_tokens: Some(40),
                output_tokens: Some(2_500_000),
                ..Default::default()
            }),
            duration_ms: Some(75_000),
            tool_calls: Some(0),
            model_calls: Some(1),
            ..Default::default()
        };
        assert_eq!(
            run_stats_summary(&sparse).as_deref(),
            Some("1m 15s · in 40 · out 2.5M · 1 model call")
        );
        assert_eq!(run_stats_summary(&ChatRunStats::default()), None);
    }
}
