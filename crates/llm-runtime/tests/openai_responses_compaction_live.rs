use std::sync::Arc;

use harness::{
    BlobRef, CompactionPolicy, ContextCompactionStatus, ContextCompactionTrigger, ContextConfig,
    ContextEntryInput, ContextEntryKey, ContextEntryKind, ContextMessageRole, ContextRemovalReason,
    CoreAgentCommand, CoreAgentEvent, ModelSelection, OPENAI_RESPONSES_COMPACTION_PROVIDER_KIND,
    ProviderApiKind, RunConfig, RunStatus, SessionConfig, SessionId, TokenEstimate,
    TokenEstimateQuality,
    storage::{BlobStore, CreateSession, InMemoryBlobStore, InMemorySessionStore, SessionStore},
};
use llm_runtime::{LlmAdapterRegistry, LlmRuntime, OpenAiResponsesLlmAdapter};
use test_support::{DriveCommand, RunnerQuiescence, RunnerStores, SessionRunner};

mod support;

use support::{env_or_dotenv_var, openai_responses_live_client as live_client};

use support::unstored_openai_responses_client;

const LIVE_MARKER: &str = "LIGHTSPEED-COMPACTION-LIVE-87421";

fn live_compaction_model() -> String {
    env_or_dotenv_var("OPENAI_RESPONSES_COMPACTION_MODEL")
        .or_else(|_| env_or_dotenv_var("OPENAI_RESPONSES_MODEL"))
        .or_else(|_| env_or_dotenv_var("OPENAI_LIVE_MODEL"))
        .unwrap_or_else(|_| "gpt-6.1-terra".to_string())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires OPENAI_API_KEY and a compaction-capable OpenAI Responses model (costs real money)"]
async fn openai_responses_live_harness_prunes_and_reuses_provider_compaction() {
    let sessions = Arc::new(InMemorySessionStore::new());
    let blobs = Arc::new(InMemoryBlobStore::new());
    let session_id = SessionId::new("session-live-compaction-engine");
    sessions
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: session_id.clone(),
            display_name: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .expect("create session");

    let model = ModelSelection {
        api_kind: ProviderApiKind::OpenAiResponses,
        provider_id: "openai".to_string(),
        model: live_compaction_model(),
    };
    let llm = Arc::new(LlmRuntime::new(
        LlmAdapterRegistry::new().with_generation_adapter(
            ProviderApiKind::OpenAiResponses,
            Arc::new(OpenAiResponsesLlmAdapter::new(
                unstored_openai_responses_client(live_client()),
                blobs.clone(),
            )),
        ),
    ));
    let runner = SessionRunner::new(RunnerStores::new(sessions, blobs.clone()), llm);

    runner
        .drive_command(DriveCommand {
            session_id: session_id.clone(),
            observed_at_ms: 10,
            command: CoreAgentCommand::OpenSession {
                config: session_config(model),
            },
            max_steps: Some(64),
        })
        .await
        .expect("open session");

    let first_input_ref = blobs
        .put_bytes(first_prompt().into_bytes())
        .await
        .expect("store first prompt");
    let first = runner
        .drive_command(DriveCommand {
            session_id: session_id.clone(),
            observed_at_ms: 20,
            command: CoreAgentCommand::RequestRun(harness::RunRequestCommand {
                requested_by: None,
                notify_on_terminal: Vec::new(),
                submission_id: None,
                source: harness::RunRequestSource::Input {
                    input: user_input(first_input_ref.clone()),
                },
                run_config: run_config(),
                model_facts: Default::default(),
            }),
            max_steps: Some(128),
        })
        .await
        .expect("drive first live run");

    assert_eq!(first.quiescence, RunnerQuiescence::Idle);
    assert_eq!(
        first.state.runs.finished[0].status,
        RunStatus::Completed,
        "{}",
        run_failure_text(blobs.as_ref(), &first.state).await
    );
    assert!(
        first.emitted_entries.iter().any(|entry| matches!(
            &entry.event,
            CoreAgentEvent::Context(harness::ContextEvent::EntriesRemoved {
                reason: ContextRemovalReason::ProviderCompacted,
                ..
            })
        )),
        "expected provider-compacted context removal event"
    );
    assert!(
        !first
            .state
            .context
            .entries
            .iter()
            .any(|entry| entry.content.content_ref == first_input_ref),
        "pre-compaction input should be pruned from active context"
    );
    assert_eq!(
        provider_compaction_entries(&first.state).len(),
        1,
        "latest active context should retain exactly one OpenAI compaction item"
    );

    let second_input_ref = blobs
        .put_bytes(
            b"What exact live marker was preserved earlier? Reply with only the marker.".to_vec(),
        )
        .await
        .expect("store second prompt");
    let second = runner
        .drive_command(DriveCommand {
            session_id,
            observed_at_ms: 30,
            command: CoreAgentCommand::RequestRun(harness::RunRequestCommand {
                requested_by: None,
                notify_on_terminal: Vec::new(),
                submission_id: None,
                source: harness::RunRequestSource::Input {
                    input: user_input(second_input_ref),
                },
                run_config: run_config(),
                model_facts: Default::default(),
            }),
            max_steps: Some(128),
        })
        .await
        .expect("drive second live run");

    assert_eq!(second.quiescence, RunnerQuiescence::Idle);
    assert_eq!(
        second.state.runs.finished[1].status,
        RunStatus::Completed,
        "{}",
        run_failure_text(blobs.as_ref(), &second.state).await
    );
    let output = second.state.runs.finished[1]
        .output
        .as_ref()
        .expect("completed run output");
    assert_eq!(output.media_type.as_deref(), Some("application/json"));
    assert_eq!(
        output.provider_kind.as_deref(),
        Some(llm_clients::content::OPENAI_RESPONSES_MESSAGE_PROVIDER_KIND)
    );
    let assistant_text = support::content_text(blobs.as_ref(), output).await;
    assert!(
        assistant_text.contains(LIVE_MARKER),
        "second response did not recover marker from compacted context; assistant={assistant_text:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires OPENAI_API_KEY and a compaction-capable OpenAI Responses model (costs real money)"]
async fn openai_responses_live_manual_standalone_compaction() {
    let session_id = SessionId::new("session-live-manual-standalone-compaction");
    let (runner, blobs) = live_runner(&session_id).await;

    runner
        .drive_command(DriveCommand {
            session_id: session_id.clone(),
            observed_at_ms: 10,
            command: CoreAgentCommand::OpenSession {
                config: standalone_session_config(live_model_selection(), None),
            },
            max_steps: Some(64),
        })
        .await
        .expect("open session");

    let context_ref = store_openai_raw_message(
        blobs.as_ref(),
        "Summarize this short context for future continuation: Lightspeed is testing manual standalone compaction.",
    )
    .await;
    let seed = runner
        .drive_command(DriveCommand {
            session_id: session_id.clone(),
            observed_at_ms: 20,
            command: CoreAgentCommand::UpsertContext {
                expected_revision: None,
                key: ContextEntryKey::new("client.openai.raw.manual"),
                entry: openai_raw_context_input(context_ref.clone(), None),
            },
            max_steps: Some(64),
        })
        .await
        .expect("seed context");

    assert!(seed.accepted);
    assert_eq!(seed.quiescence, RunnerQuiescence::Idle);
    assert!(
        provider_compaction_entries(&seed.state).is_empty(),
        "manual standalone compaction should not run before the explicit command"
    );

    let compacted = runner
        .drive_command(DriveCommand {
            session_id,
            observed_at_ms: 30,
            command: CoreAgentCommand::CompactContext,
            max_steps: Some(128),
        })
        .await
        .expect("manual compact context");

    assert_eq!(compacted.quiescence, RunnerQuiescence::Idle);
    assert!(
        has_compaction_requested(&compacted.emitted_entries, ContextCompactionTrigger::Manual),
        "expected manual compaction request event"
    );
    assert!(
        has_compaction_finished(
            &compacted.emitted_entries,
            ContextCompactionStatus::Succeeded
        ),
        "{}",
        compaction_failure_text(blobs.as_ref(), &compacted.emitted_entries).await
    );
    assert!(
        has_provider_compacted_removal(&compacted.emitted_entries),
        "expected provider-compacted prune after standalone compaction"
    );
    assert!(
        !active_context_contains_ref(&compacted.state, &context_ref),
        "pre-compaction context should be pruned from active context"
    );
    assert_eq!(
        provider_compaction_entries(&compacted.state).len(),
        1,
        "active context should retain exactly one OpenAI compaction item"
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires OPENAI_API_KEY and a compaction-capable OpenAI Responses model (costs real money)"]
async fn openai_responses_live_high_watermark_standalone_compaction() {
    let session_id = SessionId::new("session-live-high-watermark-standalone-compaction");
    let (runner, blobs) = live_runner(&session_id).await;

    runner
        .drive_command(DriveCommand {
            session_id: session_id.clone(),
            observed_at_ms: 10,
            command: CoreAgentCommand::OpenSession {
                config: standalone_session_config(live_model_selection(), Some(10)),
            },
            max_steps: Some(64),
        })
        .await
        .expect("open session");

    let context_ref = store_openai_raw_message(
        blobs.as_ref(),
        "Summarize this short context for future continuation: Lightspeed is testing high-watermark standalone compaction.",
    )
    .await;
    runner
        .drive_command(DriveCommand {
            session_id: session_id.clone(),
            observed_at_ms: 20,
            command: CoreAgentCommand::UpsertContext {
                expected_revision: None,
                key: ContextEntryKey::new("client.openai.raw.high_watermark"),
                entry: openai_raw_context_input(context_ref.clone(), Some(11)),
            },
            max_steps: Some(64),
        })
        .await
        .expect("seed context");
    let prompt_ref = blobs
        .put_bytes(b"Reply with the single word OK.".to_vec())
        .await
        .expect("store prompt");
    let compacted = runner
        .drive_command(DriveCommand {
            session_id,
            observed_at_ms: 30,
            command: CoreAgentCommand::RequestRun(harness::RunRequestCommand {
                requested_by: None,
                notify_on_terminal: Vec::new(),
                submission_id: None,
                source: harness::RunRequestSource::Input {
                    input: user_input(prompt_ref),
                },
                run_config: run_config(),
                model_facts: Default::default(),
            }),
            max_steps: Some(128),
        })
        .await
        .expect("compact at high watermark when the run starts");

    assert_eq!(compacted.quiescence, RunnerQuiescence::Idle);
    assert!(
        has_compaction_requested(
            &compacted.emitted_entries,
            ContextCompactionTrigger::HighWatermark
        ),
        "expected high-watermark compaction request event"
    );
    assert!(
        has_compaction_finished(
            &compacted.emitted_entries,
            ContextCompactionStatus::Succeeded
        ),
        "{}",
        compaction_failure_text(blobs.as_ref(), &compacted.emitted_entries).await
    );
    assert!(
        has_provider_compacted_removal(&compacted.emitted_entries),
        "expected provider-compacted prune after high-watermark compaction"
    );
    assert!(
        !active_context_contains_ref(&compacted.state, &context_ref),
        "pre-compaction context should be pruned from active context"
    );
    assert_eq!(
        provider_compaction_entries(&compacted.state).len(),
        1,
        "active context should retain exactly one OpenAI compaction item"
    );
}

async fn live_runner(session_id: &SessionId) -> (SessionRunner, Arc<InMemoryBlobStore>) {
    let sessions = Arc::new(InMemorySessionStore::new());
    let blobs = Arc::new(InMemoryBlobStore::new());
    sessions
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: session_id.clone(),
            display_name: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .expect("create session");

    let adapter = Arc::new(OpenAiResponsesLlmAdapter::new(
        unstored_openai_responses_client(live_client()),
        blobs.clone(),
    ));
    let llm = Arc::new(LlmRuntime::new(
        LlmAdapterRegistry::new()
            .with_generation_adapter(ProviderApiKind::OpenAiResponses, adapter.clone())
            .with_compaction_adapter(ProviderApiKind::OpenAiResponses, adapter),
    ));
    (
        SessionRunner::new(RunnerStores::new(sessions, blobs.clone()), llm),
        blobs,
    )
}

fn live_model_selection() -> ModelSelection {
    ModelSelection {
        api_kind: ProviderApiKind::OpenAiResponses,
        provider_id: "openai".to_string(),
        model: live_compaction_model(),
    }
}

fn session_config(model: ModelSelection) -> SessionConfig {
    SessionConfig {
        model,
        generation: harness::GenerationConfig {
            max_output_tokens: Some(1024),
            reasoning_effort: None,
            tool_choice: None,
            parallel_tool_use: None,
            processing_tier: None,
        },
        limits: Default::default(),
        context: ContextConfig {
            input_limit_tokens: None,
            compaction: Some(CompactionPolicy::ProviderTriggered {
                compact_threshold_tokens: Some(2_000),
            }),
        },
        features: Default::default(),
    }
}

fn standalone_session_config(
    model: ModelSelection,
    compact_threshold_tokens: Option<u32>,
) -> SessionConfig {
    SessionConfig {
        model,
        generation: harness::GenerationConfig {
            max_output_tokens: Some(1024),
            reasoning_effort: None,
            tool_choice: None,
            parallel_tool_use: None,
            processing_tier: None,
        },
        limits: Default::default(),
        context: ContextConfig {
            input_limit_tokens: None,
            compaction: Some(CompactionPolicy::ProviderStandalone {
                compact_threshold_tokens,
                target_tokens: Some(128),
            }),
        },
        features: Default::default(),
    }
}

fn run_config() -> RunConfig {
    RunConfig {
        max_turns: None,
        reasoning_effort: None,
        parallel_tool_use: None,
        processing_tier: None,
        model_override: None,
        max_output_tokens: None,
        tool_choice: None,
    }
}

fn user_input(content_ref: BlobRef) -> Vec<ContextEntryInput> {
    vec![ContextEntryInput {
        kind: ContextEntryKind::Message {
            role: ContextMessageRole::User,
        },
        content: harness::ContentRef {
            content_ref,
            media_type: None,
            provider_kind: None,
        },
        preview: None,
        origin: None,
        provenance_ref: None,
        token_estimate: None,
    }]
}

async fn store_openai_raw_message(blobs: &dyn BlobStore, text: &str) -> BlobRef {
    let raw = serde_json::json!({
        "role": "user",
        "content": text,
    });
    blobs
        .put_bytes(serde_json::to_vec(&raw).expect("raw OpenAI message JSON"))
        .await
        .expect("store raw OpenAI message")
}

fn openai_raw_context_input(
    content_ref: BlobRef,
    token_estimate: Option<u32>,
) -> ContextEntryInput {
    ContextEntryInput {
        kind: ContextEntryKind::ProviderOpaque,
        content: harness::ContentRef {
            content_ref,
            media_type: Some("application/json".to_owned()),
            provider_kind: Some("openai.responses.input_message".to_owned()),
        },
        preview: Some("OpenAI raw input message".to_owned()),
        origin: None,
        provenance_ref: None,
        token_estimate: token_estimate.map(|tokens| TokenEstimate {
            tokens,
            quality: TokenEstimateQuality::Estimated,
        }),
    }
}

fn first_prompt() -> String {
    let repeated = format!(
        "The exact live marker is {LIVE_MARKER}. Preserve this exact marker for a later question."
    );
    format!(
        "{}\n\nReply with exactly READY after preserving the marker.",
        std::iter::repeat_n(repeated.as_str(), 260)
            .collect::<Vec<_>>()
            .join("\n")
    )
}

fn provider_compaction_entries(state: &harness::CoreAgentState) -> Vec<&harness::ContextEntry> {
    state
        .context
        .entries
        .iter()
        .filter(|entry| {
            entry.content.provider_kind.as_deref()
                == Some(OPENAI_RESPONSES_COMPACTION_PROVIDER_KIND)
        })
        .collect()
}

fn active_context_contains_ref(state: &harness::CoreAgentState, content_ref: &BlobRef) -> bool {
    state
        .context
        .entries
        .iter()
        .any(|entry| &entry.content.content_ref == content_ref)
}

fn has_compaction_requested(
    entries: &[harness::CoreAgentEntry],
    expected_trigger: ContextCompactionTrigger,
) -> bool {
    entries.iter().any(|entry| {
        matches!(
            &entry.event,
            CoreAgentEvent::Context(harness::ContextEvent::CompactionRequested {
                trigger,
                ..
            }) if *trigger == expected_trigger
        )
    })
}

fn has_compaction_finished(
    entries: &[harness::CoreAgentEntry],
    expected_status: ContextCompactionStatus,
) -> bool {
    entries.iter().any(|entry| {
        matches!(
            &entry.event,
            CoreAgentEvent::Context(harness::ContextEvent::CompactionFinished {
                status,
                ..
            }) if *status == expected_status
        )
    })
}

fn has_provider_compacted_removal(entries: &[harness::CoreAgentEntry]) -> bool {
    entries.iter().any(|entry| {
        matches!(
            &entry.event,
            CoreAgentEvent::Context(harness::ContextEvent::EntriesRemoved {
                reason: ContextRemovalReason::ProviderCompacted,
                ..
            })
        )
    })
}

async fn compaction_failure_text(
    blobs: &dyn BlobStore,
    entries: &[harness::CoreAgentEntry],
) -> String {
    for entry in entries {
        if let CoreAgentEvent::Context(harness::ContextEvent::CompactionFinished {
            status: ContextCompactionStatus::Failed,
            failure_ref: Some(failure_ref),
            ..
        }) = &entry.event
        {
            return blobs
                .read_text(failure_ref)
                .await
                .unwrap_or_else(|error| format!("failed to read compaction failure: {error}"));
        }
    }
    "compaction did not finish with a failure ref".to_owned()
}

async fn run_failure_text(blobs: &dyn BlobStore, state: &harness::CoreAgentState) -> String {
    let Some(run) = state.runs.finished.last() else {
        return "run did not complete".to_owned();
    };
    let Some(failure) = run.failure.as_ref() else {
        return format!("run status was {:?}", run.status);
    };
    let Some(message_ref) = failure.message_ref.as_ref() else {
        return format!("run failed without message: {:?}", failure.kind);
    };
    blobs
        .read_text(message_ref)
        .await
        .unwrap_or_else(|error| format!("failed to read failure message: {error}"))
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires OPENAI_API_KEY and a compaction-capable Responses model (costs real money)"]
async fn openai_responses_live_provider_triggered_without_threshold_override() {
    let session_id = SessionId::new("provider-default-threshold");
    let (runner, blobs) = live_runner(&session_id).await;
    let mut config = session_config(live_model_selection());
    config.context.compaction = Some(CompactionPolicy::ProviderTriggered {
        compact_threshold_tokens: None,
    });
    let opened = runner
        .drive_command(DriveCommand {
            session_id: session_id.clone(),
            observed_at_ms: 10,
            command: CoreAgentCommand::OpenSession { config },
            max_steps: Some(64),
        })
        .await
        .unwrap();
    assert!(opened.accepted);
    let input = blobs
        .put_bytes(b"Reply with only READY.".to_vec())
        .await
        .unwrap();
    let result = runner
        .drive_command(DriveCommand {
            session_id,
            observed_at_ms: 20,
            max_steps: Some(64),
            command: CoreAgentCommand::RequestRun(harness::RunRequestCommand {
                requested_by: None,
                notify_on_terminal: vec![],
                submission_id: None,
                source: harness::RunRequestSource::Input {
                    input: user_input(input),
                },
                run_config: run_config(),
                model_facts: Default::default(),
            }),
        })
        .await
        .unwrap();
    assert_eq!(result.quiescence, RunnerQuiescence::Idle);
    assert_eq!(
        result.state.runs.finished.last().unwrap().status,
        harness::RunStatus::Completed,
        "{}",
        run_failure_text(blobs.as_ref(), &result.state).await
    );
}
