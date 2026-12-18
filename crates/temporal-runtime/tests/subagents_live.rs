//! Live coverage for joined and detached sub-agent execution.

#[path = "subagents_live/close.rs"]
mod close;
#[cfg(unix)]
#[path = "subagents_live/external.rs"]
mod external;
#[path = "subagents_live/messages.rs"]
mod messages;
#[path = "subagents_live/receipts.rs"]
mod receipts;
mod support;

use std::{future::Future, sync::Arc, time::Duration};

use api::{
    AgentApiService, AgentProfileInput, ContextEntryKindView, InputItem, ProfileCreateParams,
    ProfileDeleteParams, ProfileDocument, ProfileId, ProfileInstructions, ProfileReadParams,
    ProfileSource, RunStartParams, RunStartSource, SessionCloseParams, SessionConfig,
    SessionEventsReadParams, SessionReadParams, SessionStartParams,
};
use api_projection::model_to_api;
use async_trait::async_trait;
use harness::{
    ContextEntryInput, ContextEntryKind, ContextMessageRole, CoreAgentIoError, CoreAgentLlm,
    CoreAgentTools, LlmFinish, LlmGenerationFacts, LlmGenerationRequest, LlmGenerationResult,
    LlmGenerationStatus, ModelSelection, ObservedToolCall, SessionId, ToolCallId, ToolName,
    storage::{BlobStore, CreateSession, SessionStore},
};
use support::live::{
    LIVE_TEST_LOCK, final_assistant_text, live_workflow_handle, require_storage_live_env,
    terminate_live_session, wait_for_terminal_run, wait_until,
};
use temporal_runtime::{
    gateway::GatewayAgentApi,
    pg_store_from_env,
    subagents::AgentApiSubagentRuntime,
    worker::{ActivityState, SessionTools, WorkerActivities, sessions_worker, worker_runtime},
};
use temporal_workflow::{
    AgentSessionWorkflow, SubagentWaitPolicy, TemporalConnectionConfig, connect_temporal,
};
use temporalio_client::{Client, WorkflowQueryOptions};
use tools::{
    concurrency::AWAIT_TOOL_NAME,
    subagents::{AGENT_DELEGATE_TOOL_NAME, AGENT_RUN_TOOL_NAME},
};

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_agent_run_returns_child_result_inline() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    run_with_scripted_subagent_live_worker(run_agent_run_inline_live_client).await
}

/// A child that reads an image and links it by handle in its answer hands
/// it up: the parent's `agent_run` result is followed by the image as a
/// media entry, the run view attaches it to the call, and the envelope names
/// it.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_agent_run_hands_up_media_the_child_linked() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    run_with_scripted_subagent_live_worker(run_agent_run_media_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_agent_run_hands_up_only_explicitly_linked_files() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    run_with_scripted_subagent_live_worker(|client, id, api, blobs, sessions, model| {
        run_file_attachment_live_client(client, id, api, blobs, sessions, model, false)
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_agent_delegate_await_hands_up_file_metadata_without_model_input()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    run_with_scripted_subagent_live_worker(|client, id, api, blobs, sessions, model| {
        run_file_attachment_live_client(client, id, api, blobs, sessions, model, true)
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_agent_run_fans_out_three_children() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    run_with_scripted_subagent_live_worker(run_agent_run_fan_out_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_agent_run_rejects_over_root_limit() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    run_with_scripted_subagent_live_worker(run_agent_run_limit_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_parent_cancel_cancels_the_spawned_assignment() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    // Cancel while parked on a spawned child: the await resolves cancelled,
    // the run-scoped promise cascades to the execution, and the execution
    // cancels the child run.
    run_with_scripted_subagent_live_worker(run_agent_delegate_cancel_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_agent_run_inherits_parent_environment() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    // `environment: { type: "inherit" }` on the child profile activates the
    // parent's provisioned environment in the child and never closes it.
    run_with_scripted_subagent_live_worker(run_agent_run_inherit_environment_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_agent_run_deadline_fails_the_reply_and_keeps_the_child() -> anyhow::Result<()>
{
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    // The grant's `runTimeoutMs` is enforced inside the execution: a child
    // run that outlives it is cancelled and the parent's joined call fails with a
    // `deadline` envelope.
    run_with_scripted_subagent_live_worker(run_agent_run_deadline_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_stopped_child_session_fails_the_delegation() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    // With no time limit set, the liveness check is all that frees the parent of a
    // child whose session workflow was terminated.
    run_with_subagent_wait_policy(
        SubagentWaitPolicy {
            liveness_check_interval_ms: 500,
            ..SubagentWaitPolicy::default()
        },
        run_stopped_child_live_client,
    )
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_set_deadline_holds_across_liveness_checks_and_rollovers()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    // Checks every 500 ms and rollovers would push a restarted 5 s timer past the
    // child's 12 s for good, so the deadline firing at all shows it did not move.
    run_with_subagent_wait_policy(
        FAST_ROLLOVER_POLICY,
        run_deadline_across_rollovers_live_client,
    )
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_child_result_reaches_the_parent_after_rollovers() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    run_with_subagent_wait_policy(
        FAST_ROLLOVER_POLICY,
        run_result_across_rollovers_live_client,
    )
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_force_close_discards_a_session_that_never_opened() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    // A row with no log and no workflow, as a delegation leaves when its child
    // fails before it opens, cannot be closed and blocks its tree's deletion.
    run_with_scripted_subagent_live_worker(
        |_client, session_id, api, _blobs, sessions, _model| async move {
            sessions
                .create_session(CreateSession {
                    metadata: Default::default(),
                    session_id: session_id.clone(),
                    display_name_source: None,
                    display_name: None,
                    origin: None,
                    delete_after_close_ms: None,
                    created_at_ms: 1,
                })
                .await?;
            let error = api
                .close_session(SessionCloseParams {
                    session_id: session_id.as_str().to_owned(),
                    force: true,
                })
                .await
                .expect_err("the session is gone once discarded");
            assert_eq!(error.kind, api::AgentApiErrorKind::NotFound);
            assert_eq!(sessions.load_session(&session_id).await?, None);
            Ok(())
        },
    )
    .await
}

#[derive(Clone)]
struct SubagentScriptedLlm {
    blobs: Arc<dyn BlobStore>,
    message_test_gate: Option<Arc<tokio::sync::Notify>>,
}

/// Scripted parent/child model for the sub-agent live scenarios. Parent
/// scripts are user messages: `AGENT_RUN <profile> [<count>]` emits that many
/// `agent_run` calls in one batch; `AGENT_RUN_SLOW <profile>` emits one
/// joined `agent_run` of the slow child; `AGENT_DELEGATE_SLOW <profile>` emits one
/// `agent_delegate` and then awaits its promise. Children answer their briefs:
/// `CHILD_TASK <n>` completes at once, `SLOW_CHILD` completes after 12 s.
impl SubagentScriptedLlm {
    async fn latest_text_for_kind(
        &self,
        request: &LlmGenerationRequest,
        matches_kind: impl Fn(&ContextEntryKind) -> bool,
    ) -> Result<Option<String>, CoreAgentIoError> {
        for entry in request.request.context.entries.iter().rev() {
            // Media entries carry bytes, not text; a real adapter lowers
            // them to provider blocks, the script looks past them.
            if matches_kind(&entry.kind) && !harness::media::is_media_content(&entry.content) {
                return self
                    .blobs
                    .read_text(&entry.content.content_ref)
                    .await
                    .map(Some)
                    .map_err(io_error);
            }
        }
        Ok(None)
    }

    async fn tool_calls_result(
        &self,
        request: &LlmGenerationRequest,
        calls: Vec<(&str, serde_json::Value)>,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let mut context_entries = Vec::with_capacity(calls.len());
        let mut tool_calls = Vec::with_capacity(calls.len());
        for (index, (tool_name, arguments)) in calls.into_iter().enumerate() {
            if test_support::scripted_tool_id(request, tool_name).is_none() {
                return Err(CoreAgentIoError::Failed {
                    message: format!("scripted subagent test expected {tool_name} to be available"),
                });
            }
            let arguments_ref = self
                .blobs
                .put_bytes(serde_json::to_vec(&arguments).map_err(io_error)?)
                .await
                .map_err(io_error)?;
            let call_id = ToolCallId::new(format!(
                "{tool_name}_call_{}_{index}",
                request.turn_id.as_u64()
            ));
            let tool_name = ToolName::new(tool_name);
            context_entries.push(ContextEntryInput {
                kind: ContextEntryKind::ToolCall {
                    call_id: call_id.clone(),
                    name: tool_name.clone(),
                },
                content: harness::ContentRef {
                    content_ref: arguments_ref.clone(),
                    media_type: Some("application/json".to_owned()),
                    provider_kind: Some("subagent-script".to_owned()),
                },
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            });
            tool_calls.push(ObservedToolCall {
                call_id,
                target: test_support::scripted_tool_id(request, tool_name.as_str()).map(Into::into),
                tool_name,
                provider_kind: Some("subagent-script".to_owned()),
                arguments_ref,
                native_call_ref: None,
            });
        }
        Ok(LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries,
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: Some(format!("subagent-tools-{}", request.turn_id.as_u64())),
                finish: LlmFinish::ToolCalls,
                usage: None,
                tool_calls,
                approval_requests: Vec::new(),
                context_token_estimate: None,
            },
        })
    }

    async fn final_result(
        &self,
        request: &LlmGenerationRequest,
        text: String,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let output_ref = self
            .blobs
            .put_bytes(
                serde_json::to_vec(&serde_json::json!([{ "type": "text", "text": text }]))
                    .map_err(io_error)?,
            )
            .await
            .map_err(io_error)?;
        Ok(LlmGenerationResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            status: LlmGenerationStatus::Succeeded,
            failure_ref: None,
            rejected_entry_ids: Vec::new(),
            context_entries: vec![ContextEntryInput {
                kind: ContextEntryKind::Message {
                    role: ContextMessageRole::Assistant,
                },
                content: harness::ContentRef {
                    content_ref: output_ref,
                    media_type: Some("application/json".to_owned()),
                    provider_kind: Some(
                        llm_clients::content::ANTHROPIC_MESSAGES_TEXT_BLOCKS_PROVIDER_KIND
                            .to_owned(),
                    ),
                },
                preview: Some("subagent scripted final".to_owned()),
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            }],
            facts: LlmGenerationFacts {
                duration_ms: None,
                provider_response_id: Some(format!("subagent-final-{}", request.turn_id.as_u64())),
                finish: LlmFinish::Stop,
                usage: None,
                tool_calls: Vec::new(),
                approval_requests: Vec::new(),
                context_token_estimate: None,
            },
        })
    }
}

fn parse_agent_run_script(text: &str) -> Option<(&str, usize)> {
    let mut parts = text.split_whitespace();
    if parts.next()? != "AGENT_RUN" {
        return None;
    }
    let profile = parts.next()?;
    let count = parts
        .next()
        .and_then(|count| count.parse().ok())
        .unwrap_or(1);
    Some((profile, count))
}

fn parse_reply_promise(tool_result: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(tool_result).ok()?;
    // A reply-keyed acknowledgement shows the model one `promise` handle.
    value["promise"].as_str().map(ToOwned::to_owned)
}

#[async_trait]
impl CoreAgentLlm for SubagentScriptedLlm {
    async fn generate(
        &self,
        request: LlmGenerationRequest,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        if let Some(gate) = &self.message_test_gate {
            return messages::generate(self, &request, gate).await;
        }
        let user_text = self
            .latest_text_for_kind(&request, |kind| {
                matches!(
                    kind,
                    ContextEntryKind::Message {
                        role: ContextMessageRole::User
                    }
                )
            })
            .await?
            .unwrap_or_default();

        if close::handles(&user_text) {
            return close::generate(self, &request, &user_text).await;
        }
        #[cfg(unix)]
        if user_text.starts_with("BRIEF_SIBLING ")
            || user_text.starts_with("MESSAGE_TESTER ")
            || user_text.starts_with("START_ENV_REVIEW ")
            || user_text.starts_with("USE_CHILD ")
            || matches!(user_text.as_str(), "DELEGATE_ENV_HOLD" | "DETACH_ENV_HOLD")
        {
            return external::generate_peer_exchange(self, &request, &user_text).await;
        }

        if matches!(
            user_text.as_str(),
            "RECHECK_PREVIOUS_REVIEWER" | "BATCH_SAME_REVIEWER"
        ) || user_text.starts_with("RECHECK_ENV_REVIEW ")
        {
            let mut outputs = Vec::new();
            for entry in request
                .request
                .context
                .entries
                .iter()
                .rev()
                .take_while(|entry| {
                    !matches!(
                        entry.kind,
                        ContextEntryKind::Message {
                            role: ContextMessageRole::User
                        }
                    )
                })
            {
                if matches!(entry.kind, ContextEntryKind::ToolResult { .. }) {
                    outputs.push(
                        self.blobs
                            .read_text(&entry.content.content_ref)
                            .await
                            .map_err(io_error)?,
                    );
                }
            }
            if !outputs.is_empty() {
                return self.final_result(&request, outputs.join(" | ")).await;
            }
            let catalog = request
                .request
                .context
                .entries
                .iter()
                .rfind(|entry| {
                    entry
                        .key
                        .as_ref()
                        .is_some_and(|k| k.as_str() == tools::catalog::SUBAGENT_CATALOG_CONTEXT_KEY)
                })
                .ok_or_else(|| io_error("missing reviewer catalog"))?;
            let menu = self
                .blobs
                .read_text(&catalog.content.content_ref)
                .await
                .map_err(io_error)?;
            let child = menu
                .lines()
                .filter_map(|line| line.strip_prefix("- "))
                .filter_map(|line| line.split_once(": child ("))
                .map(|(id, _)| id)
                .find(|id| id.starts_with("agent_"))
                .ok_or_else(|| io_error("missing reusable reviewer in catalog"))?;
            let briefs = if user_text == "BATCH_SAME_REVIEWER" {
                vec!["QUEUE_REVIEW left", "QUEUE_REVIEW right"]
            } else {
                vec![
                    user_text
                        .strip_prefix("RECHECK_ENV_REVIEW ")
                        .unwrap_or("CHECK_PRIOR_REVIEW"),
                ]
            };
            let calls = briefs
                .into_iter()
                .map(|input| {
                    (
                        AGENT_RUN_TOOL_NAME,
                        serde_json::json!({"child_session_id":child, "input":input}),
                    )
                })
                .collect();
            return self.tool_calls_result(&request, calls).await;
        }
        if let Some(brief) = user_text.strip_prefix("QUEUE_REVIEW ") {
            tokio::time::sleep(Duration::from_secs(1)).await;
            return self
                .final_result(&request, format!("reviewed {brief}"))
                .await;
        }
        if user_text == "CHECK_PRIOR_REVIEW" {
            let answer = self
                .latest_text_for_kind(&request, |k| {
                    matches!(
                        k,
                        ContextEntryKind::Message {
                            role: ContextMessageRole::Assistant
                        }
                    )
                })
                .await?
                .ok_or_else(|| io_error("reviewer lost its earlier answer"))?;
            let blocks = serde_json::from_str(&answer).map_err(io_error)?;
            let earlier = llm_clients::content::anthropic_text_blocks(&blocks)
                .ok_or_else(|| io_error("earlier review has no text"))?;
            return self
                .final_result(&request, format!("rechecked: {earlier}"))
                .await;
        }

        if let Some(tool_result) = self
            .latest_text_for_kind(&request, |kind| {
                matches!(kind, ContextEntryKind::ToolResult { .. })
            })
            .await?
        {
            if (user_text.starts_with("AGENT_DELEGATE_SLOW")
                || user_text.starts_with("AGENT_DELEGATE_FILES"))
                && let Some(promise_id) = parse_reply_promise(&tool_result)
            {
                return self
                    .tool_calls_result(
                        &request,
                        vec![(
                            AWAIT_TOOL_NAME,
                            serde_json::json!({
                                "promises": [promise_id],
                                "mode": "all",
                                "timeout_ms": 60_000
                            }),
                        )],
                    )
                    .await;
            }
            if user_text.starts_with("CHILD_FILES") {
                for entry in &request.request.context.entries {
                    if matches!(entry.kind, ContextEntryKind::ToolResult { .. }) {
                        let text = self
                            .blobs
                            .read_text(&entry.content.content_ref)
                            .await
                            .map_err(io_error)?;
                        if text.starts_with("File attachment: report.md") {
                            let handle = text
                                .split_whitespace()
                                .find(|word| word.starts_with("file:"))
                                .expect("reference tool handle");
                            return self.final_result(&request, format!("[report]({handle}) and [unknown](file:000000000000000000000000)")).await;
                        }
                    }
                }
                return Err(io_error("child did not receive report reference"));
            }
            if user_text.starts_with("CHILD_MEDIA") {
                // The child links the image it read by the handle the tool
                // result announced, plus one handle it never saw.
                let handles = harness::media::find_media_handles(&tool_result);
                let Some(handle) = handles.first() else {
                    return Err(CoreAgentIoError::Failed {
                        message: format!(
                            "child read_file announced no media handle: {tool_result}"
                        ),
                    });
                };
                return self
                    .final_result(
                        &request,
                        format!("Here is the render: ![render]({handle}) and not ours ![x](media:000000000000)"),
                    )
                    .await;
            }
            // Every tool result the parent sees ends its run, so the test
            // can read the sub-agent envelopes straight from the final text.
            let results = request
                .request
                .context
                .entries
                .iter()
                .filter(|entry| matches!(entry.kind, ContextEntryKind::ToolResult { .. }))
                .map(|entry| entry.content.content_ref.clone())
                .collect::<Vec<_>>();
            let mut texts = Vec::with_capacity(results.len());
            for content_ref in results {
                texts.push(self.blobs.read_text(&content_ref).await.map_err(io_error)?);
            }
            // Media a child handed up follows the result as media entries.
            let media = request
                .request
                .context
                .entries
                .iter()
                .filter(|entry| {
                    matches!(entry.source, harness::ContextEntrySource::Tool { .. })
                        && harness::media::is_media_content(&entry.content)
                })
                .map(|entry| harness::media::media_handle(&entry.content.content_ref))
                .collect::<Vec<_>>();
            let media_report = if media.is_empty() {
                String::new()
            } else {
                format!(" parent media: {}", media.join(" "))
            };
            return self
                .final_result(
                    &request,
                    format!("parent done: {}{media_report}", texts.join(" | ")),
                )
                .await;
        }
        if let Some(profile) = user_text
            .strip_prefix("AGENT_RUN_FILES ")
            .or_else(|| user_text.strip_prefix("AGENT_DELEGATE_FILES "))
        {
            let tool = if user_text.starts_with("AGENT_DELEGATE_FILES") {
                AGENT_DELEGATE_TOOL_NAME
            } else {
                AGENT_RUN_TOOL_NAME
            };
            return self.tool_calls_result(&request, vec![(tool, serde_json::json!({"agent": profile.trim(), "input": "CHILD_FILES", "label": "file child"}))]).await;
        }
        if user_text.starts_with("CHILD_FILES") {
            return self
                .tool_calls_result(
                    &request,
                    vec![
                        (
                            "vfs_reference",
                            serde_json::json!({"path":"/workspace/report.md"}),
                        ),
                        (
                            "vfs_reference",
                            serde_json::json!({"path":"/workspace/intermediate.txt"}),
                        ),
                    ],
                )
                .await;
        }
        if let Some(profile) = user_text.strip_prefix("AGENT_RUN_MEDIA ") {
            return self
                .tool_calls_result(
                    &request,
                    vec![(
                        AGENT_RUN_TOOL_NAME,
                        serde_json::json!({
                            "agent": profile.trim(),
                            "input": "CHILD_MEDIA",
                            "label": "media child"
                        }),
                    )],
                )
                .await;
        }
        if user_text.starts_with("CHILD_MEDIA") {
            return self
                .tool_calls_result(
                    &request,
                    vec![(
                        "vfs_read_file",
                        serde_json::json!({"path": "/workspace/render.png", "offset": null, "limit": null}),
                    )],
                )
                .await;
        }

        if let Some((profile, count)) = parse_agent_run_script(&user_text) {
            let calls = (0..count)
                .map(|index| {
                    (
                        AGENT_RUN_TOOL_NAME,
                        serde_json::json!({
                            "agent": profile,
                            "input": format!("CHILD_TASK {index}"),
                            "label": format!("child {index}")
                        }),
                    )
                })
                .collect();
            return self.tool_calls_result(&request, calls).await;
        }
        if let Some(profile) = user_text.strip_prefix("AGENT_RUN_SLOW ") {
            return self
                .tool_calls_result(
                    &request,
                    vec![(
                        AGENT_RUN_TOOL_NAME,
                        serde_json::json!({
                            "agent": profile.trim(),
                            "input": "SLOW_CHILD",
                            "label": "slow child"
                        }),
                    )],
                )
                .await;
        }
        if let Some(profile) = user_text.strip_prefix("AGENT_DELEGATE_SLOW ") {
            return self
                .tool_calls_result(
                    &request,
                    vec![(
                        AGENT_DELEGATE_TOOL_NAME,
                        serde_json::json!({
                            "agent": profile.trim(),
                            "input": "SLOW_CHILD",
                            "label": "slow child"
                        }),
                    )],
                )
                .await;
        }
        if let Some(index) = user_text.strip_prefix("CHILD_TASK ") {
            return self
                .final_result(&request, format!("child completed {}", index.trim()))
                .await;
        }
        if user_text.starts_with("SLOW_CHILD") {
            tokio::time::sleep(Duration::from_secs(12)).await;
            return self
                .final_result(&request, "slow child completed".to_owned())
                .await;
        }
        self.final_result(&request, "scripted run completed".to_owned())
            .await
    }
}

/// Checks often and rolls over after a check or two.
const FAST_ROLLOVER_POLICY: SubagentWaitPolicy = SubagentWaitPolicy {
    liveness_check_interval_ms: 500,
    continue_as_new_history_threshold: 20,
};

async fn run_with_scripted_subagent_live_worker<F, Fut>(run_client: F) -> anyhow::Result<()>
where
    F: FnOnce(
        Client,
        SessionId,
        Arc<GatewayAgentApi>,
        Arc<dyn BlobStore>,
        Arc<dyn SessionStore>,
        ModelSelection,
    ) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    run_with_subagent_wait_policy(SubagentWaitPolicy::default(), run_client).await
}

async fn run_with_subagent_wait_policy<F, Fut>(
    wait: SubagentWaitPolicy,
    run_client: F,
) -> anyhow::Result<()>
where
    F: FnOnce(
        Client,
        SessionId,
        Arc<GatewayAgentApi>,
        Arc<dyn BlobStore>,
        Arc<dyn SessionStore>,
        ModelSelection,
    ) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    run_with_subagent_gateway(
        wait,
        None,
        None,
        support::live::LIVE_TEST_BUDGET,
        run_client,
    )
    .await
}

enum WorkerHook {
    Messages(Arc<tokio::sync::Notify>),
    #[cfg(unix)]
    LostTerminal(external::LostTerminal),
}

async fn run_with_subagent_gateway<F, Fut>(
    wait: SubagentWaitPolicy,
    gateway: Option<temporal_runtime::environments::gateway::EnvironmentGatewayClientConfig>,
    hook: Option<WorkerHook>,
    budget: Duration,
    run_client: F,
) -> anyhow::Result<()>
where
    F: FnOnce(
        Client,
        SessionId,
        Arc<GatewayAgentApi>,
        Arc<dyn BlobStore>,
        Arc<dyn SessionStore>,
        ModelSelection,
    ) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let task_queue = format!("lightspeed-agent-live-{}", uuid::Uuid::new_v4().simple());
    let session_id = SessionId::new(format!("session_live_{}", uuid::Uuid::new_v4().simple()));

    let runtime = worker_runtime()?;
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let mut builder =
        GatewayAgentApi::builder(client.clone(), store.clone()).with_task_queue(task_queue.clone());
    if let Some(config) = &gateway {
        builder = builder.with_environment_gateway(config.clone());
    }
    let api = Arc::new(builder.build());

    let blobs_for_worker: Arc<dyn BlobStore> = store.clone();
    let llm = Arc::new(SubagentScriptedLlm {
        blobs: blobs_for_worker.clone(),
        message_test_gate: match &hook {
            Some(WorkerHook::Messages(gate)) => Some(gate.clone()),
            _ => None,
        },
    }) as Arc<dyn CoreAgentLlm>;
    let hosted = Arc::new(SessionTools::from_pg_store(store.clone()));
    let tools = hosted.clone() as Arc<dyn CoreAgentTools>;
    let mut state = ActivityState::from_pg_store(store.clone(), llm, tools)
        .with_hosted_tools(hosted)
        .with_workflow_tool_executions(client.clone())
        .with_subagent_runtime(Arc::new(AgentApiSubagentRuntime::new(api.clone())))
        .with_subagent_wait_policy(wait);
    if let Some(config) = gateway {
        state = state.with_environment_gateway(config);
    }
    let activities = WorkerActivities::for_universe(store.config().universe_id, state);
    let mut worker = match hook {
        #[cfg(unix)]
        Some(WorkerHook::LostTerminal(interceptor)) => {
            let options = temporalio_sdk::WorkerOptions::new(task_queue)
                .register_workflow::<AgentSessionWorkflow>()?
                .register_workflow::<temporal_workflow::ExternalSessionWorkflow>()?
                .register_workflow::<temporal_workflow::SubagentExecutionWorkflow>()?
                .register_activities(activities)
                .activity_inbound_interceptor(interceptor)
                .build();
            temporalio_sdk::Worker::new(&runtime, client.clone(), options)?
        }
        _ => sessions_worker(&runtime, client.clone(), task_queue, activities)?,
    };
    let shutdown_worker = worker.shutdown_handle();
    let worker_future = async { worker.run().await.map_err(anyhow::Error::from) };
    tokio::pin!(worker_future);

    let blobs_for_client: Arc<dyn BlobStore> = store.clone();
    let sessions_for_client: Arc<dyn SessionStore> = store;
    let client_future = temporal_runtime::gateway::request_context::with_request_context(
        support::live::local_request_context().await?,
        run_client(
            client.clone(),
            session_id,
            api,
            blobs_for_client,
            sessions_for_client,
            model,
        ),
    );
    tokio::pin!(client_future);

    let client_result = tokio::select! {
        worker_result = worker_future.as_mut() => {
            return match worker_result {
                Ok(()) => Err(anyhow::anyhow!("Temporal worker stopped before the live sub-agent test completed")),
                Err(error) => Err(error.context("Temporal worker failed")),
            };
        }
        client_result = support::live::bounded_live_test("subagents_live", budget, client_future.as_mut()) => client_result,
    };

    shutdown_worker();
    // A cancelled slow child may still be inside its scripted 12 s LLM
    // sleep; the worker drains that activity before it stops.
    let shutdown_result = support::live::bounded_live_test(
        "sub-agent worker shutdown",
        Duration::from_secs(30),
        worker_future.as_mut(),
    )
    .await;
    client_result.and(shutdown_result)
}

fn io_error(error: impl std::fmt::Display) -> CoreAgentIoError {
    CoreAgentIoError::Failed {
        message: error.to_string(),
    }
}

/// `features.subagents` granting exactly one agent profile.
fn subagents_features(profile_id: &ProfileId, max_concurrent: u32) -> api::FeaturesConfig {
    subagents_features_with_deadline(profile_id, max_concurrent, None)
}

fn subagents_features_with_deadline(
    profile_id: &ProfileId,
    max_concurrent: u32,
    run_timeout_ms: Option<u64>,
) -> api::FeaturesConfig {
    api::FeaturesConfig {
        subagents: Some(api::SubagentsFeature {
            allow_environment_agents: false,
            version: api::CURRENT_FEATURE_VERSION,
            agents: vec![api::SubagentAgentRef {
                profile_id: profile_id.clone(),
            }],
            max_depth: 2,
            max_concurrent,
            run_timeout_ms,
        }),
        ..api::FeaturesConfig::default()
    }
}

/// A child profile for the scripted worker: no tools, scripted instructions.
async fn create_child_profile(api: &GatewayAgentApi) -> anyhow::Result<ProfileId> {
    create_child_profile_with_config(api, SessionConfig::default()).await
}

async fn create_child_profile_with_config(
    api: &GatewayAgentApi,
    config: SessionConfig,
) -> anyhow::Result<ProfileId> {
    let profile_id = ProfileId::new(format!(
        "live_subagent_child_{}",
        uuid::Uuid::new_v4().simple()
    ));
    api.create_profile(ProfileCreateParams {
        profile: AgentProfileInput {
            profile_id: profile_id.clone(),
            display_name: Some("Live child".to_owned()),
            description: Some("Answers CHILD_TASK briefs".to_owned()),
            document: ProfileDocument {
                metadata: Default::default(),
                config: Some(config),
                instructions: Some(ProfileInstructions::Text {
                    text: "You are a scripted live sub-agent.".to_owned(),
                }),
                retention: None,
            },
        },
    })
    .await?;
    Ok(profile_id)
}

async fn start_subagent_parent(
    api: &GatewayAgentApi,
    session_id: &SessionId,
    model: &ModelSelection,
    profile_id: &ProfileId,
    max_concurrent: u32,
    script: &str,
) -> anyhow::Result<String> {
    start_subagent_parent_with_features(
        api,
        session_id,
        model,
        subagents_features(profile_id, max_concurrent),
        script,
    )
    .await
}

async fn start_subagent_parent_with_features(
    api: &GatewayAgentApi,
    session_id: &SessionId,
    model: &ModelSelection,
    features: api::FeaturesConfig,
    script: &str,
) -> anyhow::Result<String> {
    api.start_session(SessionStartParams {
        engine: None,
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: None,
        config: Some(
            SessionConfig {
                model: Some(model_to_api(model)),
                features: Some(features),
                ..SessionConfig::default()
            }
            .into(),
        ),
        profile: None,
        delete_after_close_ms: None,
        integration: None,
    })
    .await?;
    let run = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: script.to_owned(),
                }],
            },
            config: None,
        })
        .await?;
    Ok(run.run.id)
}

async fn list_children(
    sessions: &Arc<dyn SessionStore>,
    parent: &SessionId,
) -> anyhow::Result<Vec<harness::storage::SessionRecord>> {
    Ok(sessions
        .list_sessions(harness::storage::ListSessions {
            limit: 50,
            parent: Some(parent.clone()),
            ..Default::default()
        })
        .await?
        .sessions)
}

async fn wait_for_reusable_children(
    sessions: &Arc<dyn SessionStore>,
    parent: &SessionId,
    expected: usize,
) -> anyhow::Result<Vec<harness::storage::SessionRecord>> {
    let mut children = Vec::new();
    wait_until(
        "sub-agent children to become available",
        Duration::from_secs(60),
        async || {
            children = list_children(sessions, parent).await?;
            Ok(children.len() == expected
                && children.iter().all(|child| {
                    child.lifecycle_status == harness::storage::SessionLifecycleStatus::Open
                }))
        },
    )
    .await?;
    Ok(children)
}

async fn cleanup_subagent_test(
    client: &Client,
    api: &GatewayAgentApi,
    profile_id: ProfileId,
    sessions: &[SessionId],
) {
    let _ = api.delete_profile(ProfileDeleteParams { profile_id }).await;
    for id in sessions {
        terminate_live_session(client, id, "subagent live test cleanup").await;
    }
}

async fn run_agent_run_media_live_client(
    client: Client,
    session_id: SessionId,
    api: Arc<GatewayAgentApi>,
    _blobs: Arc<dyn BlobStore>,
    _sessions: Arc<dyn SessionStore>,
    model: ModelSelection,
) -> anyhow::Result<()> {
    // A workspace holding one PNG, linked read-only into the child's profile.
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend_from_slice(b"live-subagent-render");
    let handle = harness::media::media_handle(&harness::BlobRef::from_bytes(&png));
    let snapshot = support::live::upload_snapshot(
        api.as_ref(),
        vec![vfs::InlineFile::new("/render.png", png)?],
    )
    .await?;
    let workspace = api
        .create_vfs_workspace(api::VfsWorkspaceCreateParams {
            snapshot_ref: Some(snapshot.snapshot_ref.to_string()),
            ..Default::default()
        })
        .await?
        .workspace;
    let child_config: SessionConfig = serde_json::from_value(serde_json::json!({
        "features": {"vfs": {
            "workspaces": [{
                "path": "/workspace",
                "workspaceId": workspace.workspace_id,
                "access": "read"
            }]
        }}
    }))?;
    let profile_id = create_child_profile_with_config(api.as_ref(), child_config).await?;
    let run_id = start_subagent_parent(
        api.as_ref(),
        &session_id,
        &model,
        &profile_id,
        4,
        &format!("AGENT_RUN_MEDIA {profile_id}"),
    )
    .await?;

    let parent_run = wait_for_terminal_run(api.as_ref(), &session_id, &run_id).await?;
    assert_eq!(
        parent_run.status,
        api::RunStatus::Completed,
        "parent run: {parent_run:?}"
    );
    let parent_output = final_assistant_text(&parent_run).expect("parent assistant output");
    assert!(
        parent_output.contains(&format!("\"handle\":\"{handle}\"")),
        "the envelope must name the handed-up image: {parent_output}"
    );
    assert!(
        parent_output.contains("\"name\":\"render.png\""),
        "the envelope must carry the file name: {parent_output}"
    );
    assert!(
        !parent_output.contains("\"handle\":\"media:000000000000\""),
        "a handle the child never saw must not be handed up: {parent_output}"
    );
    assert!(
        parent_output.ends_with(&format!(" parent media: {handle}")),
        "the parent must see exactly the handed-up image as a media entry: {parent_output}"
    );
    let agent_call = parent_run
        .tool_batches
        .iter()
        .flat_map(|batch| &batch.calls)
        .find(|call| call.tool_name == AGENT_RUN_TOOL_NAME)
        .expect("agent_run call");
    assert_eq!(agent_call.status, api::ToolItemStatus::Succeeded);
    assert_eq!(
        agent_call
            .media
            .iter()
            .map(|item| (item.handle.clone(), item.mime.clone(), item.name.clone()))
            .collect::<Vec<_>>(),
        vec![(
            handle.clone(),
            "image/png".to_owned(),
            Some("render.png".to_owned())
        )]
    );
    let parent_view = api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: None,
        })
        .await?
        .session;
    let handles = parent_view
        .active_context
        .entries
        .iter()
        .filter_map(|entry| entry.content.media_handle.clone())
        .collect::<Vec<_>>();
    assert_eq!(handles, vec![handle]);

    api.delete_profile(ProfileDeleteParams { profile_id })
        .await?;
    terminate_live_session(&client, &session_id, "sub-agent media live cleanup").await;
    Ok(())
}

async fn run_file_attachment_live_client(
    client: Client,
    session_id: SessionId,
    api: Arc<GatewayAgentApi>,
    blobs: Arc<dyn BlobStore>,
    _sessions: Arc<dyn SessionStore>,
    model: ModelSelection,
    spawned: bool,
) -> anyhow::Result<()> {
    let bytes = b"# Final report\n";
    let reference = harness::FileAttachment::new(
        harness::BlobRef::from_bytes(bytes),
        "report.md".into(),
        None,
    );
    let snapshot = support::live::upload_snapshot(
        api.as_ref(),
        vec![
            vfs::InlineFile::new("/report.md", bytes.to_vec())?,
            vfs::InlineFile::new("/intermediate.txt", b"private intermediate".to_vec())?,
        ],
    )
    .await?;
    let workspace = api
        .create_vfs_workspace(api::VfsWorkspaceCreateParams {
            snapshot_ref: Some(snapshot.snapshot_ref.to_string()),
            ..Default::default()
        })
        .await?
        .workspace;
    // Only the child receives the workspace. The parent's link must stand alone.
    let child_config =
        serde_json::from_value(serde_json::json!({"features":{"vfs":{"workspaces":[{
            "path":"/workspace", "workspaceId":workspace.workspace_id, "access":"read"
        }]}}}))?;
    let profile_id = create_child_profile_with_config(api.as_ref(), child_config).await?;
    let script = if spawned {
        "AGENT_DELEGATE_FILES"
    } else {
        "AGENT_RUN_FILES"
    };
    let run_id = start_subagent_parent(
        api.as_ref(),
        &session_id,
        &model,
        &profile_id,
        4,
        &format!("{script} {profile_id}"),
    )
    .await?;
    let run = wait_for_terminal_run(api.as_ref(), &session_id, &run_id).await?;
    assert_eq!(run.status, api::RunStatus::Completed, "{run:?}");
    let call_name = if spawned {
        AWAIT_TOOL_NAME
    } else {
        AGENT_RUN_TOOL_NAME
    };
    let call = run
        .tool_batches
        .iter()
        .flat_map(|batch| &batch.calls)
        .find(|call| call.tool_name == call_name)
        .expect("receiving tool call");
    assert_eq!(call.attachments.len(), 1, "only the linked report travels");
    let attachment = &call.attachments[0];
    assert_eq!(attachment.handle, reference.handle);
    assert_eq!(attachment.blob_ref, reference.content_ref.as_str());
    let source = attachment
        .source
        .as_ref()
        .expect("workspace origin travels with the file");
    assert_eq!(source.kind, "vfs_workspace");
    assert_eq!(source.id, workspace.workspace_id);
    assert_eq!(source.path, "report.md");
    assert!(call.effects.is_empty(), "attachments are not effects");
    assert!(
        call.media.is_empty(),
        "file metadata does not load model input"
    );
    assert_eq!(blobs.read_bytes(&reference.content_ref).await?, bytes);
    let output = final_assistant_text(&run).expect("parent output");
    assert!(output.contains(&reference.handle));
    assert!(!output.contains("intermediate.txt"));
    let events = api
        .read_session_events(SessionEventsReadParams {
            session_id: session_id.to_string(),
            direction: Default::default(),
            before: None,
            after: None,
            limit: Some(500),
            wait_ms: Some(0),
        })
        .await?;
    assert!(events.events.iter().any(|event| matches!(&event.kind,
        api::SessionEventKindView::ToolCallCompleted { attachments, .. }
            if attachments.iter().any(|item| item.handle == reference.handle))));
    api.delete_profile(ProfileDeleteParams { profile_id })
        .await?;
    terminate_live_session(&client, &session_id, "file attachment live cleanup").await;
    Ok(())
}

async fn run_agent_run_inline_live_client(
    client: Client,
    session_id: SessionId,
    api: Arc<GatewayAgentApi>,
    _blobs: Arc<dyn BlobStore>,
    sessions: Arc<dyn SessionStore>,
    model: ModelSelection,
) -> anyhow::Result<()> {
    let profile_id = create_child_profile(api.as_ref()).await?;
    let profile = api
        .read_profile(ProfileReadParams {
            profile_id: profile_id.clone(),
        })
        .await?
        .profile;
    let run_id = start_subagent_parent(
        api.as_ref(),
        &session_id,
        &model,
        &profile_id,
        16,
        &format!("AGENT_RUN {profile_id}"),
    )
    .await?;

    let parent_run = wait_for_terminal_run(api.as_ref(), &session_id, &run_id).await?;
    assert_eq!(
        parent_run.status,
        api::RunStatus::Completed,
        "parent run: {parent_run:?}"
    );
    let parent_output = final_assistant_text(&parent_run).expect("parent assistant output");
    assert!(
        parent_output.contains("\"status\":\"completed\"")
            && parent_output.contains("child completed 0"),
        "expected the child's result envelope inline, got: {parent_output}"
    );
    let events = api
        .read_session_events(SessionEventsReadParams {
            direction: Default::default(),
            before: None,
            session_id: session_id.as_str().to_owned(),
            after: None,
            limit: Some(500),
            wait_ms: Some(0),
        })
        .await?
        .events;
    let output = events
        .iter()
        .find_map(|event| match &event.kind {
            api::SessionEventKindView::RunCompleted {
                run_id: completed_run_id,
                output,
            } if completed_run_id == &run_id => output.clone(),
            _ => None,
        })
        .expect("completed run must retain its native output descriptor");
    assert_eq!(output.mime.as_deref(), Some("application/json"));
    assert_eq!(
        output.provider_kind.as_deref(),
        Some(llm_clients::content::ANTHROPIC_MESSAGES_TEXT_BLOCKS_PROVIDER_KIND)
    );
    assert_eq!(parent_run.output.as_ref(), Some(&output));
    assert_eq!(parent_run.output_text.as_deref(), Some(parent_output));
    let agent_calls = parent_run
        .tool_batches
        .iter()
        .flat_map(|batch| &batch.calls)
        .filter(|call| call.tool_name == AGENT_RUN_TOOL_NAME)
        .collect::<Vec<_>>();
    assert_eq!(agent_calls.len(), 1, "expected one joined agent_run call");
    assert_eq!(agent_calls[0].tool_id.as_deref(), Some("subagent.run"));
    assert_eq!(agent_calls[0].status, api::ToolItemStatus::Succeeded);

    let children = wait_for_reusable_children(&sessions, &session_id, 1).await?;
    let child = &children[0];
    let origin = child.origin.as_ref().expect("child origin");
    assert_eq!(origin.parent_session_id, session_id);
    assert_eq!(origin.root_session_id, session_id);
    assert_eq!(origin.depth, 1);
    assert!(
        matches!(&origin.agent, harness::storage::SubagentOriginAgent::Profile { profile_id: id, profile_revision } if id == profile_id.as_str() && *profile_revision == profile.revision)
    );
    assert_eq!(child.display_name.as_deref(), Some("child 0"));
    assert_eq!(child.source_session_id, None);

    let child_view = api
        .read_session(SessionReadParams {
            session_id: child.session_id.as_str().to_owned(),
            run_limit: None,
        })
        .await?
        .session;
    let child_origin = child_view.origin.expect("child origin view");
    assert_eq!(child_origin.parent_session_id, session_id.as_str());
    assert_eq!(child_origin.parent_run_id, run_id);
    assert!(
        matches!(child_origin.agent, api::SubagentAgentPin::Profile { profile_id: id, .. } if id == profile_id)
    );
    assert_eq!(
        child_view.lifecycle_status,
        api::SessionLifecycleStatus::Open
    );
    let listed = api
        .list_sessions(api::SessionListParams {
            limit: None,
            trees: vec![session_id.as_str().to_owned()],
            subagent: Some(true),
            ..Default::default()
        })
        .await?;
    assert_eq!(listed.sessions.len(), 1);
    assert!(listed.sessions[0].origin.is_some());
    let parent_view = api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: None,
        })
        .await?;
    assert!(parent_view.session.origin.is_none());
    // The grant publishes the sub-agent catalog as a context entry; the model
    // reads the menu from there, not from the schema.
    assert!(
        parent_view
            .session
            .active_context
            .entries
            .iter()
            .any(|entry| entry.key.as_deref()
                == Some(tools::catalog::SUBAGENT_CATALOG_CONTEXT_KEY)
                && matches!(entry.kind, ContextEntryKindView::Catalog { .. })),
        "expected a sub-agent catalog context entry on the parent"
    );

    let check =
        support::live::start_text_run(&api, &session_id, "RECHECK_PREVIOUS_REVIEWER").await?;
    let check = wait_for_terminal_run(&api, &session_id, &check.id).await?;
    assert_eq!(check.status, api::RunStatus::Completed);
    let followup = final_assistant_text(&check).expect("follow-up result");
    assert!(
        followup.contains("rechecked: child completed 0"),
        "{followup}"
    );
    assert_eq!(list_children(&sessions, &session_id).await?.len(), 1);
    let reused = api
        .read_session(SessionReadParams {
            session_id: child.session_id.to_string(),
            run_limit: None,
        })
        .await?;
    assert_eq!(reused.session.runs.len(), 2);
    assert_ne!(reused.session.runs[0].id, reused.session.runs[1].id);
    let batch = support::live::start_text_run(&api, &session_id, "BATCH_SAME_REVIEWER").await?;
    let batch = wait_for_terminal_run(&api, &session_id, &batch.id).await?;
    assert_eq!(batch.status, api::RunStatus::Completed);
    let output = final_assistant_text(&batch).expect("both reviews");
    assert!(
        output.contains("reviewed left") && output.contains("reviewed right"),
        "{output}"
    );
    let reviewed = api
        .read_session(SessionReadParams {
            session_id: child.session_id.to_string(),
            run_limit: None,
        })
        .await?;
    assert_eq!(reviewed.session.runs.len(), 4);
    assert!(
        reviewed
            .session
            .runs
            .iter()
            .all(|run| run.status == api::RunStatus::Completed)
    );
    api.close_session(SessionCloseParams {
        session_id: session_id.to_string(),
        force: false,
    })
    .await?;
    assert_eq!(
        list_children(&sessions, &session_id).await?[0].lifecycle_status,
        harness::storage::SessionLifecycleStatus::Closed
    );

    let child_ids = children
        .iter()
        .map(|child| child.session_id.clone())
        .collect::<Vec<_>>();
    let mut all = vec![session_id];
    all.extend(child_ids);
    cleanup_subagent_test(&client, api.as_ref(), profile_id, &all).await;
    Ok(())
}

async fn run_agent_run_fan_out_live_client(
    client: Client,
    session_id: SessionId,
    api: Arc<GatewayAgentApi>,
    _blobs: Arc<dyn BlobStore>,
    sessions: Arc<dyn SessionStore>,
    model: ModelSelection,
) -> anyhow::Result<()> {
    let profile_id = create_child_profile(api.as_ref()).await?;
    let run_id = start_subagent_parent(
        api.as_ref(),
        &session_id,
        &model,
        &profile_id,
        16,
        &format!("AGENT_RUN {profile_id} 3"),
    )
    .await?;

    let parent_run = wait_for_terminal_run(api.as_ref(), &session_id, &run_id).await?;
    assert_eq!(
        parent_run.status,
        api::RunStatus::Completed,
        "parent run: {parent_run:?}"
    );
    let parent_output = final_assistant_text(&parent_run).expect("parent assistant output");
    for index in 0..3 {
        assert!(
            parent_output.contains(&format!("child completed {index}")),
            "expected child {index} result inline, got: {parent_output}"
        );
    }
    let agent_calls = parent_run
        .tool_batches
        .iter()
        .flat_map(|batch| &batch.calls)
        .filter(|call| call.tool_name == AGENT_RUN_TOOL_NAME)
        .collect::<Vec<_>>();
    assert_eq!(
        agent_calls.len(),
        3,
        "expected three joined agent_run calls"
    );
    assert!(
        agent_calls
            .iter()
            .all(|call| call.status == api::ToolItemStatus::Succeeded)
    );
    let children = wait_for_reusable_children(&sessions, &session_id, 3).await?;
    assert!(children.iter().all(|child| {
        child
            .origin
            .as_ref()
            .is_some_and(|origin| origin.depth == 1)
    }));

    let mut all = vec![session_id];
    all.extend(children.iter().map(|child| child.session_id.clone()));
    cleanup_subagent_test(&client, api.as_ref(), profile_id, &all).await;
    Ok(())
}

async fn run_agent_run_limit_live_client(
    client: Client,
    session_id: SessionId,
    api: Arc<GatewayAgentApi>,
    _blobs: Arc<dyn BlobStore>,
    sessions: Arc<dyn SessionStore>,
    model: ModelSelection,
) -> anyhow::Result<()> {
    let profile_id = create_child_profile(api.as_ref()).await?;
    // maxConcurrent = 1: the second of two parallel calls must be refused at the
    // reservation and surface as a failed call, not as a worker error.
    let run_id = start_subagent_parent(
        api.as_ref(),
        &session_id,
        &model,
        &profile_id,
        1,
        &format!("AGENT_RUN {profile_id} 2"),
    )
    .await?;

    let parent_run = wait_for_terminal_run(api.as_ref(), &session_id, &run_id).await?;
    assert_eq!(
        parent_run.status,
        api::RunStatus::Completed,
        "parent run: {parent_run:?}"
    );
    let agent_calls = parent_run
        .tool_batches
        .iter()
        .flat_map(|batch| &batch.calls)
        .filter(|call| call.tool_name == AGENT_RUN_TOOL_NAME)
        .collect::<Vec<_>>();
    assert_eq!(agent_calls.len(), 2);
    let succeeded = agent_calls
        .iter()
        .filter(|call| call.status == api::ToolItemStatus::Succeeded)
        .count();
    let failed = agent_calls
        .iter()
        .filter(|call| call.status == api::ToolItemStatus::Failed)
        .count();
    assert_eq!((succeeded, failed), (1, 1), "one child, one refusal");
    let parent_output = final_assistant_text(&parent_run).expect("parent assistant output");
    assert!(
        parent_output.contains("maxConcurrent"),
        "expected the refusal to name the limit, got: {parent_output}"
    );
    let children = wait_for_reusable_children(&sessions, &session_id, 1).await?;

    let mut all = vec![session_id];
    all.extend(children.iter().map(|child| child.session_id.clone()));
    cleanup_subagent_test(&client, api.as_ref(), profile_id, &all).await;
    Ok(())
}

async fn run_agent_run_deadline_live_client(
    client: Client,
    session_id: SessionId,
    api: Arc<GatewayAgentApi>,
    _blobs: Arc<dyn BlobStore>,
    sessions: Arc<dyn SessionStore>,
    model: ModelSelection,
) -> anyhow::Result<()> {
    let profile_id = create_child_profile(api.as_ref()).await?;
    // The slow child takes 12 s; a 3 s grant deadline must cut it off.
    let run_id = start_subagent_parent_with_features(
        api.as_ref(),
        &session_id,
        &model,
        subagents_features_with_deadline(&profile_id, 16, Some(3_000)),
        &format!("AGENT_RUN_SLOW {profile_id}"),
    )
    .await?;

    let parent_run = wait_for_terminal_run(api.as_ref(), &session_id, &run_id).await?;
    assert_eq!(
        parent_run.status,
        api::RunStatus::Completed,
        "parent run: {parent_run:?}"
    );
    let agent_calls = parent_run
        .tool_batches
        .iter()
        .flat_map(|batch| &batch.calls)
        .filter(|call| call.tool_name == AGENT_RUN_TOOL_NAME)
        .collect::<Vec<_>>();
    assert_eq!(agent_calls.len(), 1, "expected one joined agent_run call");
    assert_eq!(
        agent_calls[0].status,
        api::ToolItemStatus::Failed,
        "a deadline resolves the joined call as failed"
    );
    let parent_output = final_assistant_text(&parent_run).expect("parent assistant output");
    assert!(
        parent_output.contains("\"status\":\"deadline\"")
            && !parent_output.contains("slow child completed"),
        "expected a deadline envelope without the child's output, got: {parent_output}"
    );

    // The reviewer remains available after its deadline.
    let children = wait_for_reusable_children(&sessions, &session_id, 1).await?;
    assert_eq!(children[0].display_name.as_deref(), Some("slow child"));

    let mut all = vec![session_id];
    all.extend(children.iter().map(|child| child.session_id.clone()));
    cleanup_subagent_test(&client, api.as_ref(), profile_id, &all).await;
    Ok(())
}

async fn run_stopped_child_live_client(
    client: Client,
    session_id: SessionId,
    api: Arc<GatewayAgentApi>,
    _blobs: Arc<dyn BlobStore>,
    sessions: Arc<dyn SessionStore>,
    model: ModelSelection,
) -> anyhow::Result<()> {
    let profile_id = create_child_profile(api.as_ref()).await?;
    let run_id = start_subagent_parent(
        api.as_ref(),
        &session_id,
        &model,
        &profile_id,
        16,
        &format!("AGENT_RUN_SLOW {profile_id}"),
    )
    .await?;

    // Stop the child once it is running its brief. Stopped any sooner, the delegation
    // is still being prepared, and that step has its own failure path.
    let mut child_id = None;
    wait_until(
        "the child's run to start",
        Duration::from_secs(30),
        async || {
            let Some(child) = list_children(&sessions, &session_id).await?.pop() else {
                return Ok(false);
            };
            let started = api
                .read_session(SessionReadParams {
                    session_id: child.session_id.as_str().to_owned(),
                    run_limit: None,
                })
                .await
                .is_ok_and(|view| !view.session.runs.is_empty());
            child_id = Some(child.session_id);
            Ok(started)
        },
    )
    .await?;
    let child_id = child_id.expect("the wait found a child");
    tokio::time::sleep(Duration::from_secs(1)).await;
    terminate_live_session(&client, &child_id, "a child whose session stopped").await;

    let parent_run = wait_for_terminal_run(api.as_ref(), &session_id, &run_id).await?;
    assert_eq!(
        parent_run.status,
        api::RunStatus::Completed,
        "parent run: {parent_run:?}"
    );
    let agent_calls = parent_run
        .tool_batches
        .iter()
        .flat_map(|batch| &batch.calls)
        .filter(|call| call.tool_name == AGENT_RUN_TOOL_NAME)
        .collect::<Vec<_>>();
    assert_eq!(agent_calls.len(), 1, "expected one joined agent_run call");
    assert_eq!(agent_calls[0].status, api::ToolItemStatus::Failed);
    let parent_output = final_assistant_text(&parent_run).expect("parent assistant output");
    assert!(
        parent_output.contains("\"status\":\"failed\"")
            && parent_output.contains("session stopped before its run finished")
            && parent_output.contains("was terminated")
            && !parent_output.contains("slow child completed"),
        "expected a failed envelope saying the child's session stopped, got: {parent_output}"
    );

    let children = wait_for_reusable_children(&sessions, &session_id, 1).await?;
    let mut all = vec![session_id];
    all.extend(children.iter().map(|child| child.session_id.clone()));
    cleanup_subagent_test(&client, api.as_ref(), profile_id, &all).await;
    Ok(())
}

async fn rolled_over_executions(client: &Client) -> anyhow::Result<usize> {
    Ok(client
        .count_workflows(
            "WorkflowType = 'SubagentExecutionWorkflow' AND ExecutionStatus = 'ContinuedAsNew'",
            Default::default(),
        )
        .await?
        .count())
}

/// The suite runs serially, so what this adds to the count is the one delegation.
async fn wait_for_rollovers_since(client: &Client, before: usize) -> anyhow::Result<()> {
    wait_until(
        "the execution to have rolled over",
        Duration::from_secs(30),
        async || Ok(rolled_over_executions(client).await? > before),
    )
    .await
}

async fn run_deadline_across_rollovers_live_client(
    client: Client,
    session_id: SessionId,
    api: Arc<GatewayAgentApi>,
    _blobs: Arc<dyn BlobStore>,
    sessions: Arc<dyn SessionStore>,
    model: ModelSelection,
) -> anyhow::Result<()> {
    let rolled_over_before = rolled_over_executions(&client).await?;
    let profile_id = create_child_profile(api.as_ref()).await?;
    let run_id = start_subagent_parent_with_features(
        api.as_ref(),
        &session_id,
        &model,
        subagents_features_with_deadline(&profile_id, 16, Some(5_000)),
        &format!("AGENT_RUN_SLOW {profile_id}"),
    )
    .await?;

    let parent_run = wait_for_terminal_run(api.as_ref(), &session_id, &run_id).await?;
    assert_eq!(
        parent_run.status,
        api::RunStatus::Completed,
        "parent run: {parent_run:?}"
    );
    let parent_output = final_assistant_text(&parent_run).expect("parent assistant output");
    assert!(
        parent_output.contains("\"status\":\"deadline\"")
            && !parent_output.contains("slow child completed"),
        "expected a deadline envelope without the child's output, got: {parent_output}"
    );
    wait_for_rollovers_since(&client, rolled_over_before).await?;

    let children = wait_for_reusable_children(&sessions, &session_id, 1).await?;
    let mut all = vec![session_id];
    all.extend(children.iter().map(|child| child.session_id.clone()));
    cleanup_subagent_test(&client, api.as_ref(), profile_id, &all).await;
    Ok(())
}

async fn run_result_across_rollovers_live_client(
    client: Client,
    session_id: SessionId,
    api: Arc<GatewayAgentApi>,
    _blobs: Arc<dyn BlobStore>,
    sessions: Arc<dyn SessionStore>,
    model: ModelSelection,
) -> anyhow::Result<()> {
    let rolled_over_before = rolled_over_executions(&client).await?;
    let profile_id = create_child_profile(api.as_ref()).await?;
    let run_id = start_subagent_parent(
        api.as_ref(),
        &session_id,
        &model,
        &profile_id,
        16,
        &format!("AGENT_RUN_SLOW {profile_id}"),
    )
    .await?;

    let parent_run = wait_for_terminal_run(api.as_ref(), &session_id, &run_id).await?;
    assert_eq!(
        parent_run.status,
        api::RunStatus::Completed,
        "parent run: {parent_run:?}"
    );
    let parent_output = final_assistant_text(&parent_run).expect("parent assistant output");
    assert!(
        parent_output.contains("slow child completed"),
        "expected the child's output after the rollovers, got: {parent_output}"
    );
    wait_for_rollovers_since(&client, rolled_over_before).await?;

    let children = wait_for_reusable_children(&sessions, &session_id, 1).await?;
    let mut all = vec![session_id];
    all.extend(children.iter().map(|child| child.session_id.clone()));
    cleanup_subagent_test(&client, api.as_ref(), profile_id, &all).await;
    Ok(())
}

async fn run_agent_run_inherit_environment_live_client(
    client: Client,
    session_id: SessionId,
    api: Arc<GatewayAgentApi>,
    _blobs: Arc<dyn BlobStore>,
    sessions: Arc<dyn SessionStore>,
    model: ModelSelection,
) -> anyhow::Result<()> {
    use std::collections::BTreeMap;

    use temporal_runtime::environments::fake_controller::FakeController;

    let store = pg_store_from_env().await?;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let provider_id = format!("fake-inherit-{suffix}");
    // Serves the controller and data routes until the test returns.
    let controller = FakeController::start().await?;
    register_fake_provider(&store, &controller, &provider_id).await?;

    // Child profile: inherits whatever environment its parent has active.
    let child_profile_id = ProfileId::new(format!("live_inherit_child_{suffix}"));
    api.create_profile(ProfileCreateParams {
        profile: AgentProfileInput {
            profile_id: child_profile_id.clone(),
            display_name: Some("Inheriting child".to_owned()),
            description: Some("Answers CHILD_TASK briefs on the parent\'s environment".to_owned()),
            document: ProfileDocument {
                metadata: Default::default(),
                config: Some(SessionConfig {
                    features: Some(api::FeaturesConfig {
                        environments: Some(environments_feature(api::EnvironmentAttachment {
                            environment_id: None,
                            inherit: true,
                            default: true,
                            access: api::EnvironmentAccess::Exec,
                            working_directory: None,
                        })),
                        ..api::FeaturesConfig::default()
                    }),
                    ..SessionConfig::default()
                }),
                instructions: Some(ProfileInstructions::Text {
                    text: "You are a scripted live sub-agent.".to_owned(),
                }),
                retention: None,
            },
        },
    })
    .await?;

    let independent_environment = api
        .create_environment(api::EnvironmentCreateParams {
            environment_id: None,
            request_id: format!("inherit-env-{suffix}"),
            provider_id: provider_id.clone(),
            template_id: "rust-v1".into(),
            display_name: None,
            metadata: BTreeMap::new(),
            idle: None,
        })
        .await?
        .environment;
    // Parent selects an independently created environment and may run the child.
    api.start_session(SessionStartParams {
        engine: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: None,
        config: None,
        delete_after_close_ms: None,
        access: None,
        profile: Some(ProfileSource::Inline {
            profile: Box::new(api::InlineAgentProfile {
                display_name: None,
                description: None,
                document: ProfileDocument {
                    metadata: Default::default(),
                    config: Some(SessionConfig {
                        model: Some(model_to_api(&model)),
                        features: Some(api::FeaturesConfig {
                            environments: Some(environments_feature(api::EnvironmentAttachment {
                                environment_id: Some(
                                    independent_environment.environment_id.clone(),
                                ),
                                inherit: false,
                                default: true,
                                access: api::EnvironmentAccess::Exec,
                                working_directory: None,
                            })),
                            ..subagents_features(&child_profile_id, 16)
                        }),
                        ..SessionConfig::default()
                    }),
                    instructions: None,
                    retention: None,
                },
            }),
        }),
        integration: None,
    })
    .await?;
    let parent_environment = api
        .read_session(SessionReadParams {
            session_id: session_id.as_str().to_owned(),
            run_limit: None,
        })
        .await?
        .session
        .active_environment_id
        .expect("parent should have a provisioned environment");

    let run = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: format!("AGENT_RUN {child_profile_id}"),
                }],
            },
            config: None,
        })
        .await?;
    let parent_run = wait_for_terminal_run(api.as_ref(), &session_id, &run.run.id).await?;
    assert_eq!(parent_run.status, api::RunStatus::Completed);
    let parent_output = final_assistant_text(&parent_run).expect("parent assistant output");
    assert!(
        parent_output.contains("child completed 0"),
        "expected the child result inline, got: {parent_output}"
    );

    let children = wait_for_reusable_children(&sessions, &session_id, 1).await?;
    // Check the durable activation of the parent's environment.
    let child_events = api
        .read_session_events(SessionEventsReadParams {
            direction: Default::default(),
            before: None,
            session_id: children[0].session_id.as_str().to_owned(),
            after: None,
            limit: Some(500),
            wait_ms: Some(0),
        })
        .await?
        .events;
    let inherited = child_events.iter().any(|event| {
        serde_json::to_string(&event.kind).is_ok_and(|json| {
            json.contains("activeEnvironmentChanged") && json.contains(parent_environment.as_str())
        })
    });
    assert!(
        inherited,
        "child should have activated the parent\'s environment {parent_environment}; events: {}",
        serde_json::to_string(&child_events)?
    );
    // The child never closes an inherited environment.
    let environment = api
        .read_environment(api::EnvironmentReadParams {
            environment_id: parent_environment.clone(),
        })
        .await?
        .environment;
    assert!(
        !matches!(
            environment.state,
            api::EnvironmentStateView::Closing | api::EnvironmentStateView::Closed
        ),
        "inherited environment must stay open after the child closes, got {:?}",
        environment.state
    );

    let mut all = vec![session_id];
    all.extend(children.iter().map(|child| child.session_id.clone()));
    cleanup_subagent_test(&client, api.as_ref(), child_profile_id, &all).await;
    api.close_environment(api::EnvironmentCloseParams {
        environment_id: independent_environment.environment_id,
    })
    .await?;
    Ok(())
}

fn environments_feature(attachment: api::EnvironmentAttachment) -> api::EnvironmentsFeature {
    api::EnvironmentsFeature {
        version: api::CURRENT_FEATURE_VERSION,
        selection: false,
        prompts: None,
        skills: None,
        environments: vec![attachment],
    }
}

/// Registers the fake controller as a provider bound to this universe,
/// directly through the store: the deployment API is deployment-scoped and
/// these tests drive one universe's gateway.
async fn register_fake_provider(
    store: &store_pg::PgStore,
    controller: &temporal_runtime::environments::fake_controller::FakeController,
    provider_id: &str,
) -> anyhow::Result<()> {
    use environments::{
        EnvironmentEndpoint, EnvironmentProviderBindingStore, EnvironmentProviderId,
        EnvironmentProviderStore, ProviderCredentialChange, PutEnvironmentProvider,
        PutEnvironmentProviderBinding,
    };

    store
        .put_provider(PutEnvironmentProvider {
            provider_id: EnvironmentProviderId::new(provider_id),
            display_name: Some("Live fake provider".to_owned()),
            controller_endpoint: EnvironmentEndpoint::parse(controller.controller_url())?,
            data_route_base: None,
            credential: match controller.credential() {
                Some(credential) => {
                    ProviderCredentialChange::Set(credentials::SecretValue::new(credential))
                }
                None => ProviderCredentialChange::Keep,
            },
            updated_at_ms: 1,
        })
        .await?;
    store
        .put_provider_binding(PutEnvironmentProviderBinding {
            universe_id: store.config().universe_id,
            provider_id: EnvironmentProviderId::new(provider_id),
            updated_at_ms: 1,
        })
        .await?;
    Ok(())
}

async fn run_agent_delegate_cancel_live_client(
    client: Client,
    session_id: SessionId,
    api: Arc<GatewayAgentApi>,
    _blobs: Arc<dyn BlobStore>,
    sessions: Arc<dyn SessionStore>,
    model: ModelSelection,
) -> anyhow::Result<()> {
    let profile_id = create_child_profile(api.as_ref()).await?;
    let run_id = start_subagent_parent(
        api.as_ref(),
        &session_id,
        &model,
        &profile_id,
        16,
        &format!("AGENT_DELEGATE_SLOW {profile_id}"),
    )
    .await?;

    // The parent spawns, then parks on await; the slow child is running.
    let parked = wait_until(
        "the parent to park on await",
        Duration::from_secs(30),
        async || {
            let handle = live_workflow_handle(&client, &session_id)?;
            let status = handle
                .query(
                    AgentSessionWorkflow::status,
                    (),
                    WorkflowQueryOptions::default(),
                )
                .await?;
            Ok(status
                .active_run
                .is_some_and(|run| run.status == harness::RunStatus::Parked))
        },
    )
    .await;
    if let Err(error) = parked {
        let view = api
            .read_session(SessionReadParams {
                session_id: session_id.as_str().to_owned(),
                run_limit: None,
            })
            .await?
            .session;
        let runs = serde_json::to_string_pretty(&view.runs)?;
        anyhow::bail!("{error}; parent runs: {runs}");
    }
    let mut children = Vec::new();
    wait_until(
        "the slow child to exist",
        Duration::from_secs(30),
        async || {
            children = list_children(&sessions, &session_id).await?;
            Ok(children.len() == 1)
        },
    )
    .await?;
    let child_id = children[0].session_id.clone();

    let mut active_child_run = None;
    wait_until(
        "the child assignment to start",
        Duration::from_secs(30),
        async || {
            let session = api
                .read_session(SessionReadParams {
                    session_id: child_id.to_string(),
                    run_limit: None,
                })
                .await?
                .session;
            active_child_run = session
                .runs
                .iter()
                .find(|run| run.status == api::RunStatus::Running)
                .map(|run| run.id.clone());
            Ok(active_child_run.is_some())
        },
    )
    .await?;

    api.cancel_run(api::RunCancelParams {
        session_id: session_id.as_str().to_owned(),
        run_id: run_id.clone(),
    })
    .await?;
    let parent_run = wait_for_terminal_run(api.as_ref(), &session_id, &run_id).await?;
    assert_eq!(parent_run.status, api::RunStatus::Cancelled);
    let await_calls = parent_run
        .tool_batches
        .iter()
        .flat_map(|batch| &batch.calls)
        .filter(|call| call.tool_name == AWAIT_TOOL_NAME)
        .collect::<Vec<_>>();
    assert_eq!(await_calls.len(), 1, "expected one parked await call");
    assert_eq!(await_calls[0].tool_id.as_deref(), Some("concurrency.await"));
    assert_eq!(await_calls[0].status, api::ToolItemStatus::Succeeded);
    let await_result: tools::concurrency::AwaitOutput =
        serde_json::from_str(await_calls[0].output.as_deref().expect("await result"))?;
    assert_eq!(
        await_result.outcome,
        temporal_workflow::AwaitOutcome::Cancelled
    );

    // The cascade: run-scoped promise cancelled -> execution cancelled ->
    // child assignment cancelled by the execution.
    let children = wait_for_reusable_children(&sessions, &session_id, 1).await?;
    assert_eq!(children[0].session_id, child_id);

    // Wait for cancellation to reach the child before retiring the test worker.
    let events = api
        .read_session_events(SessionEventsReadParams {
            session_id: session_id.to_string(),
            limit: Some(500),
            direction: Default::default(),
            before: None,
            after: None,
            wait_ms: None,
        })
        .await?
        .events;
    let execution_id = events
        .iter()
        .find_map(|event| match &event.kind {
            api::SessionEventKindView::WorkflowToolStartRequested { execution_id, .. } => {
                Some(execution_id.clone())
            }
            _ => None,
        })
        .expect("spawned child execution");
    let execution = client.get_workflow_handle::<temporalio_client::UntypedWorkflow>(
        temporal_workflow::compose_workflow_tool_execution_id(
            support::live::live_universe_id()?,
            &execution_id,
        ),
    );
    wait_until(
        "cancelled child supervisor to finish",
        Duration::from_secs(30),
        async || {
            use temporalio_client::WorkflowExecutionStatus;
            let status = execution
                .describe(temporalio_client::WorkflowDescribeOptions::default())
                .await?
                .status();
            match status {
                WorkflowExecutionStatus::Running => Ok(false),
                WorkflowExecutionStatus::Completed | WorkflowExecutionStatus::Canceled => Ok(true),
                status => anyhow::bail!("child supervisor ended unexpectedly: {status:?}"),
            }
        },
    )
    .await?;

    let child_run = wait_for_terminal_run(&api, &child_id, &active_child_run.unwrap()).await?;
    assert_eq!(child_run.status, api::RunStatus::Cancelled);

    cleanup_subagent_test(&client, api.as_ref(), profile_id, &[session_id, child_id]).await;
    Ok(())
}
