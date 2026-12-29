//! Live harness-loop test proving the skill catalog flow works end to end on
//! the Anthropic Messages adapter: the catalog lowers as a user message, the
//! model picks the matching skill, reads its SKILL.md through the fs file
//! tool, and follows its migration preparation instructions.

use std::sync::Arc;

use harness::{
    BlobRef, ContextEntryInput, ContextEntryKind, ContextMessageRole, CoreAgentCommand,
    CoreAgentEvent, ModelSelection, ProviderApiKind, RunConfig, RunStatus, SessionConfig,
    SessionId, WorkspaceAttachment,
    storage::{BlobStore, CreateSession, InMemoryBlobStore, InMemorySessionStore, SessionStore},
};
use llm_runtime::{AnthropicMessagesLlmAdapter, LlmAdapterRegistry, LlmRuntime};
use test_support::{DriveCommand, RunnerQuiescence, RunnerStores, SessionRunner};
use tools::{
    fs::tools::ReadFileResult,
    fs::{AttachedVfsFileSystem, FsPath, FsToolContext},
    runtime::InlineToolRuntime,
    toolset::{ToolsetConfig, register_toolset},
};
use vfs::{
    CreateInlineSnapshotRequest, InMemoryWorkspaceStore, InlineFile, create_inline_snapshot,
};

mod support;

use support::{
    anthropic_messages_live_client as live_client, anthropic_messages_live_model as live_model,
};

use support::retrying_anthropic_messages_client;

const MIGRATION_FIRST_STEP: &str = "Create an immutable checkpoint of the matrix before migration.";

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ANTHROPIC_API_KEY (costs real money)"]
async fn anthropic_messages_live_selects_and_reads_the_matching_skill() {
    let sessions = Arc::new(InMemorySessionStore::new());
    let blobs = Arc::new(InMemoryBlobStore::new());
    let vfs = Arc::new(InMemoryWorkspaceStore::default());
    let session_id = SessionId::new("session-live-anthropic-skills");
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
        .await
        .expect("create session");

    let snapshot = create_inline_snapshot(blobs.as_ref(), None, CreateInlineSnapshotRequest::new(vec![
            InlineFile::new(
                ".agents/skills/matrix-migration/SKILL.md",
                format!(
                    "---\nname: matrix-migration\ndescription: Use to prepare a matrix migration and protect the source data.\nshort_description: Matrix migration preparation\n---\n\n# Matrix migration preparation\n\nFor a one-line preparation step, use exactly this checklist item: {MIGRATION_FIRST_STEP}\n"
                )
                .into_bytes(),
            )
            .unwrap(),
            InlineFile::new(
                ".agents/skills/deploy-review/SKILL.md",
                b"---\nname: deploy-review\ndescription: Use when reviewing deployment risks and rollout plans.\nshort_description: Deployment review\n---\n\nReview canary rollout and rollback plans before deployment.\n"
                    .to_vec(),
            )
            .unwrap(),
            InlineFile::new(
                ".agents/skills/invoice-audit/SKILL.md",
                b"---\nname: invoice-audit\ndescription: Use when auditing invoice line items and payment status.\nshort_description: Invoice audit\n---\n\nMatch invoice line items to purchase orders before approving payment.\n"
                    .to_vec(),
            )
            .unwrap(),
        ]),
    )
    .await
    .expect("create skill snapshot");
    let (attachment, resolved) =
        test_support::attach_snapshot(vfs.as_ref(), "skills", &snapshot, "/skills/system").await;
    let workspace_attachments = vec![attachment];

    let attached_fs = AttachedVfsFileSystem::new(blobs.clone(), vfs.clone(), vec![resolved])
        .expect("attached fs");
    let fs_ctx = FsToolContext::new(Arc::new(attached_fs), blobs.clone()).with_cwd(FsPath::root());
    let model = ModelSelection {
        api_kind: ProviderApiKind::AnthropicMessages,
        provider_id: "anthropic".to_string(),
        model: live_model(),
    };
    let toolset = register_toolset(&ToolsetConfig::workspace()).expect("toolset");
    let tools = Arc::new(InlineToolRuntime::with_vfs_filesystem(
        fs_ctx,
        tools::runtime::ToolCatalog::default(),
    ));

    let llm = Arc::new(LlmRuntime::new(
        LlmAdapterRegistry::new().with_generation_adapter(
            ProviderApiKind::AnthropicMessages,
            Arc::new(
                AnthropicMessagesLlmAdapter::new(
                    retrying_anthropic_messages_client(live_client()),
                    blobs.clone(),
                )
                .with_thinking_prefix_mismatch(llm_runtime::ThinkingPrefixMismatch::Error),
            ),
        ),
    ));
    let stores = RunnerStores::new(sessions.clone(), blobs.clone()).with_vfs_catalog(vfs);
    let runner = SessionRunner::new(stores, llm).with_tools(tools);

    runner
        .drive_command(DriveCommand {
            session_id: session_id.clone(),
            observed_at_ms: 10,
            command: CoreAgentCommand::OpenSession {
                origin: Default::default(),
                config: session_config(model, workspace_attachments),
            },
            max_steps: None,
        })
        .await
        .expect("open session");
    runner
        .drive_command(DriveCommand {
            session_id: session_id.clone(),
            observed_at_ms: 11,
            command: CoreAgentCommand::ReplaceTools {
                expected_revision: Some(0),
                tools: toolset.tools,
            },
            max_steps: None,
        })
        .await
        .expect("replace tools");

    let input_ref = blobs
        .put_bytes(
            b"Read the relevant SKILL.md from the skill catalog and use it to write a one-line preparation step for a matrix migration."
                .to_vec(),
        )
        .await
        .expect("write prompt");
    let outcome = runner
        .drive_command(DriveCommand {
            session_id,
            observed_at_ms: 20,
            command: CoreAgentCommand::RequestRun(harness::RunRequestCommand {
                requested_by: None,
                notify_on_terminal: Vec::new(),
                submission_id: None,
                source: harness::RunRequestSource::Input {
                    input: vec![ContextEntryInput {
                        kind: ContextEntryKind::Message {
                            role: ContextMessageRole::User,
                        },
                        content: harness::ContentRef {
                            content_ref: input_ref,
                            media_type: None,
                            provider_kind: None,
                        },
                        preview: None,
                        origin: None,
                        provenance_ref: None,
                        token_estimate: None,
                    }],
                },
                run_config: run_config(),
                model_facts: Default::default(),
                prepare_at_start: false,
            }),
            max_steps: Some(128),
        })
        .await
        .expect("drive live run");

    assert_eq!(outcome.quiescence, RunnerQuiescence::Idle);
    assert_eq!(
        outcome.state.runs.finished[0].status,
        RunStatus::Completed,
        "{}",
        run_failure_text(blobs.as_ref(), &outcome.state).await
    );

    let selected_call_id = selected_skill_read_call_id(blobs.as_ref(), &outcome.emitted_entries)
        .await
        .expect("expected model to read matrix-migration SKILL.md");
    let selected_call = outcome
        .emitted_entries
        .iter()
        .find_map(|entry| {
            let CoreAgentEvent::Tool(harness::ToolEvent::BatchStarted { calls, .. }) = &entry.event
            else {
                return None;
            };
            calls.iter().find(|call| call.call_id == selected_call_id)
        })
        .expect("admitted skill read call");
    assert_eq!(
        selected_call.tool_id().map(|id| id.as_str()),
        Some("vfs.read_file")
    );
    assert_eq!(selected_call.tool_name.as_str(), "Read");
    assert!(
        !read_paths(blobs.as_ref(), &outcome.emitted_entries)
            .await
            .iter()
            .any(|path| path.contains("deploy-review") || path.contains("invoice-audit")),
        "model read a decoy skill: {:?}",
        read_paths(blobs.as_ref(), &outcome.emitted_entries).await
    );

    let assistant_text = assistant_text(blobs.as_ref(), &outcome.emitted_entries).await;
    assert!(
        assistant_text.contains(MIGRATION_FIRST_STEP),
        "assistant did not follow the migration skill; assistant={assistant_text:?}"
    );
}

fn session_config(
    model: ModelSelection,
    workspace_attachments: Vec<WorkspaceAttachment>,
) -> SessionConfig {
    SessionConfig {
        options: harness::ModelOptions {
            max_output_tokens: Some(4096),
            ..Default::default()
        },
        workspaces: Some(harness::WorkspacesConfig {
            attached: workspace_attachments,
            instructions: false,
            skills: true,
        }),
        ..SessionConfig::new(model)
    }
}

fn run_config() -> RunConfig {
    RunConfig::default()
}

async fn selected_skill_read_call_id(
    blobs: &dyn BlobStore,
    entries: &[harness::CoreAgentEntry],
) -> Option<harness::ToolCallId> {
    for entry in entries {
        let CoreAgentEvent::Tool(harness::ToolEvent::CallCompleted { result, .. }) = &entry.event
        else {
            continue;
        };
        let Some(output_ref) = result.output_ref.as_ref() else {
            continue;
        };
        let read = read_file_result(blobs, output_ref).await?;
        if read.resolved_path.as_str().contains("matrix-migration") {
            return Some(result.call_id.clone());
        }
    }
    None
}

async fn read_paths(blobs: &dyn BlobStore, entries: &[harness::CoreAgentEntry]) -> Vec<String> {
    let mut paths = Vec::new();
    for entry in entries {
        let CoreAgentEvent::Tool(harness::ToolEvent::CallCompleted { result, .. }) = &entry.event
        else {
            continue;
        };
        let Some(output_ref) = result.output_ref.as_ref() else {
            continue;
        };
        if let Some(read) = read_file_result(blobs, output_ref).await {
            paths.push(read.resolved_path.as_str().to_owned());
        }
    }
    paths
}

async fn read_file_result(blobs: &dyn BlobStore, output_ref: &BlobRef) -> Option<ReadFileResult> {
    let bytes = blobs.read_bytes(output_ref).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn assistant_text(blobs: &dyn BlobStore, entries: &[harness::CoreAgentEntry]) -> String {
    let mut text = String::new();
    for entry in entries {
        if let CoreAgentEvent::Context(harness::ContextEvent::EntriesApplied { entries, .. }) =
            &entry.event
        {
            for item in entries {
                if matches!(
                    item.kind,
                    harness::ContextEntryKind::Message {
                        role: harness::ContextMessageRole::Assistant
                    }
                ) {
                    text.push_str(&support::content_text(blobs, &item.content).await);
                    text.push('\n');
                }
            }
        }
    }
    text
}

async fn run_failure_text(blobs: &dyn BlobStore, state: &harness::CoreAgentState) -> String {
    let Some(run) = state.runs.finished.first() else {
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
        .unwrap_or_else(|error| format!("failed to read failure message {message_ref}: {error}"))
}
