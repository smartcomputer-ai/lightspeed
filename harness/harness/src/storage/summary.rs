//! Pure display projection over committed events and bounded, resolved text.
use super::session::{SessionActivity, SessionRecord};
use crate::external::{ExternalCodec, ExternalEvent, kind as external_kind};
use crate::{
    ContextEntry, ContextEntryKind, ContextEntrySource, ContextEvent, ContextMessageRole,
    CoreAgentCodec, CoreAgentEvent, CoreAgentLifecycleEvent, RunEvent, RunFailureKind, RunId,
    ToolEvent, event_kind, session::StoredSessionEntry,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionSummary {
    /// Immutable launch definition selected by an external session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_agent_id: Option<String>,
    /// Working directory the external agent was launched in. Absent when the
    /// launch left it to the environment daemon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_cwd: Option<String>,
    pub activity_phase: Option<String>,
    pub activity_since_ms: Option<u64>,
    pub last_run: Option<LastRun>,
    /// Last committed external config, projected on append so reads work offline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_config: Option<ExternalConfigSummary>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub external_supports_steering: bool,
    /// Highest accepted external run, including queued runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_external_run_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_external_run_id: Option<u64>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    external_pending_interactions: BTreeSet<String>,
    /// Open non-blocking interactions of an external session and the run that
    /// raised each. They outlive their run, so readers find them here.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub external_open_questions: BTreeMap<String, u64>,
    pub execution_failure: Option<ExecutionFailure>,
    pub execution_failure_at_ms: Option<u64>,
    pub last_message_preview: Option<String>,
    pub last_message_role: Option<ContextMessageRole>,
    pub last_message_at_ms: Option<u64>,
    pub last_message_origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    answer_in_question: Option<AnswerInQuestion>,
    /// The machine that the session works on.
    pub environment_id: Option<String>,
    /// The profile that the current configuration was made from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<AppliedProfile>,
    pub attachments: Attachments,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedProfile {
    pub profile_id: String,
    pub revision: Option<u64>,
}

/// The answer a run had given when it was asked about its running commands. If it
/// stays the run's output, it is what a list shows, and not the reply "done".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct AnswerInQuestion {
    run_id: RunId,
    preview: Option<String>,
    at_ms: Option<u64>,
    origin: Option<String>,
    /// The latest message of the model since.
    latest: Option<crate::BlobRef>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalConfigSummary {
    pub revision: u64,
    pub options: BTreeMap<String, crate::external::ExternalConfigValue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecutionFailure {
    Failed,
    Terminated,
    TimedOut,
    Missing,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachments {
    pub workspaces: Vec<String>,
    pub environments: Vec<String>,
    pub mcp_servers: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LastRunStatus {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRun {
    pub run_id: RunId,
    pub status: LastRunStatus,
    pub failure_kind: Option<RunFailureKind>,
    pub finished_at_ms: u64,
}

/// Only these events need decoding or payload resolution on the append path.
fn needs_payload(kind: &str) -> bool {
    matches!(
        kind,
        event_kind::LIFECYCLE_OPENED
            | event_kind::LIFECYCLE_CONFIG_CHANGED
            | event_kind::CONTEXT_ENTRIES_APPLIED
            | event_kind::CONTEXT_KEY_PREFIX_REPLACED
            | event_kind::RUN_COMPLETED
            | event_kind::RUN_FAILED
            | event_kind::RUN_CANCELLED
            | event_kind::RUN_FORCE_CANCELLED
            | event_kind::RUN_QUEUED_CANCELLED
            | event_kind::RUN_RUNNING_COMMANDS_RAISED
            | event_kind::TOOL_BATCH_PARKED
            | event_kind::TOOL_BATCH_UNPARKED
    )
}

pub fn message_entries(entry: &StoredSessionEntry) -> Vec<ContextEntry> {
    if !matches!(
        entry.event.kind.as_str(),
        event_kind::CONTEXT_ENTRIES_APPLIED | event_kind::CONTEXT_KEY_PREFIX_REPLACED
    ) {
        return Vec::new();
    }
    match CoreAgentCodec.decode_event(&entry.event) {
        Ok(CoreAgentEvent::Context(
            ContextEvent::EntriesApplied { entries, .. }
            | ContextEvent::KeyPrefixReplaced { entries, .. },
        )) => entries,
        _ => Vec::new(),
    }
}

pub fn is_user_text(entry: &ContextEntry) -> bool {
    matches!(
        entry.kind,
        ContextEntryKind::Message {
            role: ContextMessageRole::User
        }
    ) && !matches!(entry.source, ContextEntrySource::Runtime { .. })
        && entry.content.provider_kind.is_none()
        && entry
            .content
            .media_type
            .as_deref()
            .is_none_or(|mime| mime.starts_with("text/"))
        && !entry
            .preview
            .as_deref()
            .is_some_and(|preview| preview.starts_with("[document"))
}

/// Whether an append needs the previous display projection. Other log events
/// can advance the session head without reading or writing the summary row.
pub fn affects_projection(kind: &str) -> bool {
    needs_payload(kind)
        || matches!(
            kind,
            external_kind::OPENED
                | external_kind::CAPABILITIES_NEGOTIATED
                | external_kind::INSTANCE_STARTED
                | external_kind::INSTANCE_STOPPED
                | external_kind::INSTANCE_LOST
                | external_kind::CONFIG_CHANGED
                | external_kind::CLOSED
                | external_kind::RUN_ACCEPTED
                | external_kind::RUN_STARTED
                | external_kind::RUN_COMPLETED
                | external_kind::RUN_CANCELLED
                | external_kind::RUN_FAILED
                | external_kind::RUN_INTERRUPTED
                | external_kind::INTERACTION_REQUESTED
                | external_kind::INTERACTION_RESPONDED
                | external_kind::INTERACTION_EXPIRED
        )
        || matches!(
            kind,
            event_kind::LIFECYCLE_CLOSED
                | event_kind::RUN_STARTED
                | event_kind::INTERACTION_RUN_PARKED
                | event_kind::INTERACTION_RUN_UNPARKED
                | event_kind::TURN_STARTED
                | event_kind::TURN_GENERATION_REQUESTED
                | event_kind::TOOL_CALL_STARTED
                | event_kind::WORKFLOW_TOOL_CONFIG_DECLARED_BINDINGS_ADMITTED
        )
}

pub fn project_summary(
    record: &mut SessionRecord,
    entry: &StoredSessionEntry,
    text: impl Fn(&ContextEntry) -> Option<String>,
) {
    if !affects_projection(entry.event.kind.as_str()) {
        return;
    }
    let before = (
        record.activity,
        record.lifecycle_status,
        record.lifecycle_controlled,
        record.summary.clone(),
    );
    super::session::apply_lifecycle_projection(record, entry);
    if entry.event.kind.starts_with(external_kind::PREFIX)
        && let Ok(event) = ExternalCodec.decode_event(&entry.event)
    {
        project_external(record, event, entry.observed_at_ms);
    }
    if needs_payload(entry.event.kind.as_str())
        && let Ok(event) = CoreAgentCodec.decode_event(&entry.event)
    {
        match event {
            CoreAgentEvent::Lifecycle(
                CoreAgentLifecycleEvent::Opened { config, origin }
                | CoreAgentLifecycleEvent::ConfigChanged { config, origin, .. },
            ) => {
                let environment_id = config.environment.map(|machine| machine.environment_id);
                record.summary.attachments = Attachments {
                    workspaces: config
                        .workspaces
                        .into_iter()
                        .flat_map(|workspaces| workspaces.attached)
                        .map(|attachment| attachment.workspace_id)
                        .collect(),
                    environments: environment_id.iter().cloned().collect(),
                    mcp_servers: config.mcp_servers,
                };
                record.summary.environment_id = environment_id;
                record.summary.profile = origin.profile_id.map(|profile_id| AppliedProfile {
                    profile_id,
                    revision: origin.profile_revision,
                });
                record.summary.attachments.workspaces.sort();
                record.summary.attachments.workspaces.dedup();
                record.summary.attachments.mcp_servers.sort();
            }
            CoreAgentEvent::Tool(ToolEvent::BatchParked { .. }) => {
                record.summary.activity_phase = Some("awaiting".into())
            }
            CoreAgentEvent::Tool(ToolEvent::BatchUnparked { .. }) => {
                record.summary.activity_phase = None
            }
            CoreAgentEvent::Run(RunEvent::RunningCommandsRaised { run_id, .. }) => {
                let summary = &mut record.summary;
                summary.answer_in_question = Some(AnswerInQuestion {
                    run_id,
                    preview: summary.last_message_preview.clone(),
                    at_ms: summary.last_message_at_ms,
                    origin: summary.last_message_origin.clone(),
                    latest: None,
                });
            }
            CoreAgentEvent::Run(run) => {
                let summary = &mut record.summary;
                let mut answer_of = |run_id| {
                    summary
                        .answer_in_question
                        .take_if(|answer| answer.run_id == run_id)
                };
                let (run_id, status, failure_kind) = match run {
                    RunEvent::Completed { run_id, output } => {
                        if let Some(answer) = answer_of(run_id)
                            && answer.latest.is_some()
                            && answer.latest != output.map(|output| output.content_ref)
                        {
                            record.summary.last_message_preview = answer.preview;
                            record.summary.last_message_at_ms = answer.at_ms;
                            record.summary.last_message_origin = answer.origin;
                        }
                        (run_id, LastRunStatus::Completed, None)
                    }
                    RunEvent::Failed { run_id, failure } => {
                        answer_of(run_id);
                        (run_id, LastRunStatus::Failed, Some(failure.kind))
                    }
                    RunEvent::Cancelled { run_id }
                    | RunEvent::ForceCancelled { run_id }
                    | RunEvent::QueuedCancelled { run_id, .. } => {
                        answer_of(run_id);
                        (run_id, LastRunStatus::Cancelled, None)
                    }
                    _ => return,
                };
                record.summary.last_run = Some(LastRun {
                    run_id,
                    status,
                    failure_kind,
                    finished_at_ms: entry.observed_at_ms,
                });
            }
            CoreAgentEvent::Context(
                ContextEvent::EntriesApplied { entries, .. }
                | ContextEvent::KeyPrefixReplaced { entries, .. },
            ) => {
                for message in entries {
                    let ContextEntryKind::Message { role } = message.kind else {
                        continue;
                    };
                    if matches!(message.source, ContextEntrySource::Runtime { .. }) {
                        continue;
                    }
                    let content = match role {
                        ContextMessageRole::Assistant => message.preview.clone(),
                        ContextMessageRole::User if is_user_text(&message) => text(&message),
                        _ => None,
                    };
                    let Some(preview) = content.and_then(|content| plain_preview(&content)) else {
                        continue;
                    };
                    if let Some(answer) = &mut record.summary.answer_in_question
                        && role == ContextMessageRole::Assistant
                    {
                        answer.latest = Some(message.content.content_ref.clone());
                    }
                    record.summary.last_message_preview = Some(preview);
                    record.summary.last_message_role = Some(role);
                    record.summary.last_message_at_ms = Some(entry.observed_at_ms);
                    record.summary.last_message_origin = message.origin;
                }
            }
            _ => {}
        }
    }
    if matches!(
        entry.event.kind.as_str(),
        event_kind::RUN_STARTED
            | event_kind::RUN_COMPLETED
            | event_kind::RUN_FAILED
            | event_kind::RUN_CANCELLED
            | event_kind::RUN_FORCE_CANCELLED
            | event_kind::LIFECYCLE_CLOSED
    ) {
        record.summary.execution_failure = None;
        record.summary.execution_failure_at_ms = None;
        record.summary.activity_phase = None;
    }
    if record.activity == SessionActivity::Idle {
        record.summary.activity_since_ms = None;
    } else if before.0 != record.activity
        || before.3.activity_phase != record.summary.activity_phase
    {
        record.summary.activity_since_ms = Some(entry.observed_at_ms);
    }
    if before
        != (
            record.activity,
            record.lifecycle_status,
            record.lifecycle_controlled,
            record.summary.clone(),
        )
    {
        record.revision = record.revision.saturating_add(1);
    }
}

fn project_external(record: &mut SessionRecord, event: ExternalEvent, at_ms: u64) {
    let summary = &mut record.summary;
    match &event {
        ExternalEvent::InteractionRequested {
            run_id,
            interaction_id,
            blocking: false,
            ..
        } => {
            summary
                .external_open_questions
                .insert(interaction_id.clone(), *run_id);
        }
        ExternalEvent::InteractionResponded { interaction_id, .. }
        | ExternalEvent::InteractionExpired { interaction_id, .. } => {
            summary.external_open_questions.remove(interaction_id);
        }
        ExternalEvent::Closed {} => summary.external_open_questions.clear(),
        _ => {}
    }
    match event {
        ExternalEvent::Opened {
            agent_id,
            environment_id,
            cwd,
            ..
        } => {
            summary.external_agent_id = Some(agent_id);
            summary.external_cwd = cwd;
            summary.environment_id = Some(environment_id.clone());
            summary.attachments.environments = vec![environment_id];
        }
        ExternalEvent::CapabilitiesNegotiated {
            supports_steering, ..
        } => {
            summary.external_supports_steering = supports_steering;
        }
        ExternalEvent::InstanceStarted { .. }
        | ExternalEvent::InstanceStopped { .. }
        | ExternalEvent::InstanceLost { .. } => {
            summary.external_supports_steering = false;
        }
        ExternalEvent::ConfigChanged { revision, options } => {
            summary.external_config = Some(ExternalConfigSummary { revision, options });
        }
        ExternalEvent::RunAccepted { run_id, .. } => {
            summary.latest_external_run_id = Some(
                summary
                    .latest_external_run_id
                    .map_or(run_id, |id| id.max(run_id)),
            );
        }
        ExternalEvent::RunStarted { run_id } => {
            summary.active_external_run_id = Some(run_id);
            summary.external_pending_interactions.clear();
            summary.execution_failure = None;
            summary.execution_failure_at_ms = None;
            record.activity = SessionActivity::Working;
        }
        // Only a blocking interaction holds the run and makes the session wait.
        ExternalEvent::InteractionRequested {
            run_id,
            interaction_id,
            blocking: true,
            ..
        } if summary.active_external_run_id == Some(run_id) => {
            summary.external_pending_interactions.insert(interaction_id);
            record.activity = SessionActivity::Waiting;
        }
        ExternalEvent::InteractionResponded {
            run_id,
            interaction_id,
            ..
        }
        | ExternalEvent::InteractionExpired {
            run_id,
            interaction_id,
        } if summary.active_external_run_id == Some(run_id) => {
            summary
                .external_pending_interactions
                .remove(&interaction_id);
            if summary.external_pending_interactions.is_empty() {
                record.activity = SessionActivity::Working;
            }
        }
        ExternalEvent::Closed {} => {
            summary.active_external_run_id = None;
            summary.external_pending_interactions.clear();
        }
        event => {
            let (run_id, status) = match event {
                ExternalEvent::RunCompleted { run_id, .. } => (run_id, LastRunStatus::Completed),
                ExternalEvent::RunCancelled { run_id } => (run_id, LastRunStatus::Cancelled),
                ExternalEvent::RunFailed { run_id, .. } => (run_id, LastRunStatus::Failed),
                ExternalEvent::RunInterrupted { run_id, .. } => {
                    (run_id, LastRunStatus::Interrupted)
                }
                _ => return,
            };
            if summary.active_external_run_id == Some(run_id) {
                summary.active_external_run_id = None;
                summary.external_pending_interactions.clear();
                record.activity = SessionActivity::Idle;
            }
            summary.last_run = Some(LastRun {
                run_id: RunId::new(run_id),
                status,
                failure_kind: None,
                finished_at_ms: at_ms,
            });
        }
    }
}

/// Same bounded plain-line policy as the UI: skip fenced code, retain link
/// labels and snake_case, strip markup and collapse whitespace.
pub fn plain_preview(markdown: &str) -> Option<String> {
    let mut without_code = String::new();
    for (index, part) in markdown.split("```").enumerate() {
        if index % 2 == 0 {
            without_code.push_str(part);
            without_code.push(' ');
        }
    }
    let mut words = String::new();
    for line in without_code.lines() {
        let trimmed = line.trim_start();
        let indent = line[..line.len() - trimmed.len()].chars().count();
        let mut line = line;
        if indent <= 3 {
            line = trimmed;
            let headings = line.bytes().take_while(|byte| *byte == b'#').count();
            if (1..=6).contains(&headings) && line[headings..].starts_with(char::is_whitespace) {
                line = line[headings..].trim_start();
            } else if let Some(quoted) = line.strip_prefix('>') {
                line = quoted.trim_start();
            } else if line.starts_with(['-', '*', '+'])
                && line[1..].starts_with(char::is_whitespace)
            {
                line = line[1..].trim_start();
            } else {
                let digits = line.bytes().take_while(u8::is_ascii_digit).count();
                if digits > 0
                    && line[digits..].starts_with(['.', ')'])
                    && line[digits + 1..].starts_with(char::is_whitespace)
                {
                    line = line[digits + 1..].trim_start();
                }
            }
        }
        let mut rest = line;
        while !rest.is_empty() {
            let label_start = if rest.starts_with("![") {
                Some(2)
            } else if rest.starts_with('[') {
                Some(1)
            } else {
                None
            };
            if let Some(start) = label_start
                && let Some(end) = rest.find("](")
                && let Some(close) = rest[end + 2..].find(')')
            {
                words.push_str(&rest[start..end]);
                rest = &rest[end + 3 + close..];
                continue;
            }
            if let Some(after) = rest.strip_prefix("~~") {
                rest = after;
                continue;
            }
            let ch = rest.chars().next().expect("nonempty remainder");
            if !matches!(ch, '*' | '`') {
                words.push(ch);
            }
            rest = &rest[ch.len_utf8()..];
        }
        words.push(' ');
    }
    let text = words.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        None
    } else if text.chars().count() > 200 {
        Some(format!(
            "{}…",
            text.chars().take(199).collect::<String>().trim_end()
        ))
    } else {
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(flavor = "current_thread")]
    async fn projection_replays_activity_terminal_state_and_preserves_unrelated_failures() {
        use crate::storage::{CreateSession, InMemorySessionStore, SessionStore};
        use crate::{InteractionEvent, SessionId};
        let initial = InMemorySessionStore::new()
            .create_session(CreateSession {
                session_id: SessionId::new("summary-replay"),
                display_name: None,
                display_name_source: None,
                metadata: Default::default(),
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let run_id = RunId::new(1);
        let events = [
            CoreAgentEvent::Run(RunEvent::Started { run_id }),
            CoreAgentEvent::Environment(crate::EnvironmentEvent::ActiveEnvironmentCleared),
            CoreAgentEvent::Interaction(InteractionEvent::RunParked { run_id }),
            CoreAgentEvent::Interaction(InteractionEvent::RunUnparked { run_id }),
            CoreAgentEvent::Run(RunEvent::QueuedCancelled {
                run_id: RunId::new(2),
                requested_by: None,
            }),
            CoreAgentEvent::Run(RunEvent::Completed {
                run_id,
                output: None,
            }),
        ];
        let entries: Vec<_> = events
            .into_iter()
            .enumerate()
            .map(|(index, event)| {
                let encoded = CoreAgentCodec
                    .encode_uncommitted(&crate::UncommittedCoreAgentEvent {
                        observed_at_ms: 10 + index as u64,
                        joins: Default::default(),
                        event,
                    })
                    .unwrap();
                StoredSessionEntry {
                    position: crate::SessionPosition {
                        seq: crate::session::EventSeq::new(index as u64 + 1),
                    },
                    observed_at_ms: encoded.observed_at_ms,
                    joins: encoded.joins,
                    event: encoded.event,
                }
            })
            .collect();
        let mut record = initial.clone();
        record.summary.execution_failure = Some(ExecutionFailure::Missing);
        project_summary(&mut record, &entries[0], |_| None);
        assert_eq!(record.summary.execution_failure, None);
        assert_eq!(record.summary.activity_since_ms, Some(10));
        project_summary(&mut record, &entries[1], |_| None);
        project_summary(&mut record, &entries[2], |_| None);
        assert_eq!(record.activity, SessionActivity::Waiting);
        assert_eq!(record.summary.activity_since_ms, Some(12));
        project_summary(&mut record, &entries[3], |_| None);
        assert_eq!(record.activity, SessionActivity::Working);
        assert_eq!(record.summary.activity_since_ms, Some(13));
        project_summary(&mut record, &entries[4], |_| None);
        assert_eq!(
            record.activity,
            SessionActivity::Working,
            "cancelling a queued run must not hide the active run"
        );
        project_summary(&mut record, &entries[5], |_| None);
        assert_eq!(record.activity, SessionActivity::Idle);
        assert_eq!(record.summary.activity_since_ms, None);
        assert_eq!(
            record.summary.last_run.as_ref().unwrap().status,
            LastRunStatus::Completed
        );
        let mut replayed = initial;
        for entry in entries {
            project_summary(&mut replayed, &entry, |_| None);
        }
        assert_eq!(record, replayed);
        record.summary.execution_failure = Some(ExecutionFailure::Failed);
        let unrelated = StoredSessionEntry {
            position: crate::SessionPosition {
                seq: crate::session::EventSeq::new(7),
            },
            observed_at_ms: 20,
            joins: Default::default(),
            event: crate::StoredEvent {
                kind: "unrelated".into(),
                version: 1,
                payload: serde_json::json!({}),
            },
        };
        let before = record.clone();
        project_summary(&mut record, &unrelated, |_| None);
        assert_eq!(record, before);
    }

    /// The reply to the question about running commands is not the run's output, unless
    /// the model went on working after it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_summary_follows_the_configuration_and_its_origin() {
        use crate::storage::{CreateSession, InMemorySessionStore, SessionStore};
        let mut record = InMemorySessionStore::new()
            .create_session(CreateSession {
                session_id: crate::SessionId::new("summary-config"),
                display_name: None,
                display_name_source: None,
                metadata: Default::default(),
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let mut config = crate::SessionConfig::new(crate::ModelSelection {
            api_kind: crate::ProviderApiKind::OpenAiResponses,
            provider_id: "openai".to_owned(),
            model: "model".to_owned(),
        });
        config.environment = Some(crate::SessionEnvironment {
            environment_id: "build".to_owned(),
            directory: None,
        });
        config.mcp_servers = vec!["wiki".to_owned(), "github".to_owned()];
        let opened = CoreAgentLifecycleEvent::Opened {
            config: config.clone(),
            origin: crate::ConfigOrigin {
                config_revision: 1,
                profile_id: Some("coder".to_owned()),
                profile_revision: Some(7),
            },
        };
        config.environment = None;
        let changed = CoreAgentLifecycleEvent::ConfigChanged {
            config,
            revision: 1,
            origin: Default::default(),
        };
        let mut seq = 0;
        let mut project = |event| {
            seq += 1;
            let encoded = CoreAgentCodec
                .encode_uncommitted(&crate::UncommittedCoreAgentEvent {
                    observed_at_ms: seq,
                    joins: Default::default(),
                    event: CoreAgentEvent::Lifecycle(event),
                })
                .unwrap();
            let entry = StoredSessionEntry {
                position: crate::SessionPosition {
                    seq: crate::session::EventSeq::new(seq),
                },
                observed_at_ms: encoded.observed_at_ms,
                joins: encoded.joins,
                event: encoded.event,
            };
            project_summary(&mut record, &entry, |_| None);
            record.summary.clone()
        };
        let summary = project(opened);
        assert_eq!(summary.environment_id.as_deref(), Some("build"));
        assert_eq!(summary.attachments.environments, ["build"]);
        assert_eq!(summary.attachments.mcp_servers, ["github", "wiki"]);
        assert_eq!(
            summary.profile,
            Some(AppliedProfile {
                profile_id: "coder".to_owned(),
                revision: Some(7),
            })
        );
        let summary = project(changed);
        assert_eq!(summary.environment_id, None);
        assert!(summary.attachments.environments.is_empty());
        assert_eq!(summary.profile, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_list_shows_the_answer_that_is_the_output_of_the_run() {
        use crate::storage::{CreateSession, InMemorySessionStore, SessionStore};
        let initial = InMemorySessionStore::new()
            .create_session(CreateSession {
                session_id: crate::SessionId::new("summary-question"),
                display_name: None,
                display_name_source: None,
                metadata: Default::default(),
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let run_id = RunId::new(1);
        let message = |id: u64, text: &str| {
            CoreAgentEvent::Context(ContextEvent::entries_applied(
                id,
                vec![ContextEntry {
                    entry_id: crate::ContextEntryId::new(id),
                    key: None,
                    kind: ContextEntryKind::Message {
                        role: ContextMessageRole::Assistant,
                    },
                    source: ContextEntrySource::AssistantOutput {
                        run_id,
                        turn_id: crate::TurnId::new(id),
                    },
                    content: crate::ContentRef::text(crate::BlobRef::from_bytes(text.as_bytes())),
                    preview: Some(text.to_owned()),
                    token_estimate: None,
                    origin: None,
                    provenance_ref: None,
                    supersedes: Default::default(),
                }],
            ))
        };
        for (output, shown) in [
            ("It runs on port 3000.", "It runs on port 3000."),
            ("Done.", "Done."),
        ] {
            let mut record = initial.clone();
            for (index, event) in [
                CoreAgentEvent::Run(RunEvent::Started { run_id }),
                message(1, "It runs on port 3000."),
                CoreAgentEvent::Run(RunEvent::RunningCommandsRaised {
                    run_id,
                    promise_ids: Vec::new(),
                }),
                message(2, "Done."),
                CoreAgentEvent::Run(RunEvent::Completed {
                    run_id,
                    output: Some(crate::ContentRef::text(crate::BlobRef::from_bytes(
                        output.as_bytes(),
                    ))),
                }),
            ]
            .into_iter()
            .enumerate()
            {
                let encoded = CoreAgentCodec
                    .encode_uncommitted(&crate::UncommittedCoreAgentEvent {
                        observed_at_ms: 10 + index as u64,
                        joins: Default::default(),
                        event,
                    })
                    .unwrap();
                let entry = StoredSessionEntry {
                    position: crate::SessionPosition {
                        seq: crate::session::EventSeq::new(index as u64 + 1),
                    },
                    observed_at_ms: encoded.observed_at_ms,
                    joins: encoded.joins,
                    event: encoded.event,
                };
                project_summary(&mut record, &entry, |_| None);
            }
            assert_eq!(record.summary.last_message_preview.as_deref(), Some(shown));
            assert_eq!(record.summary.answer_in_question, None);
        }
    }

    #[test]
    fn preview_reduces_markup_and_bounds_unicode() {
        assert_eq!(
            plain_preview(
                "# Hello **world**\n- [snake_case](https://example.test)\n```rust\nsecret\n```"
            ),
            Some("Hello world snake_case".into())
        );
        assert_eq!(plain_preview("```rust\nonly code"), None);
        assert_eq!(
            plain_preview("#tag ~home ~~gone~~ snake_case"),
            Some("#tag ~home gone snake_case".into())
        );
        let long = plain_preview(&"界".repeat(250)).unwrap();
        assert_eq!(long.chars().count(), 200);
        assert!(long.ends_with('…'));
    }
}
