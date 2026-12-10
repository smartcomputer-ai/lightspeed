//! Exercise response replay through actual harness-assigned context provenance.

use harness::{
    BlobRef, ContextEntry, ContextEntryId, ContextEntryInput, ContextEntryKind, ContextEntrySource,
    ContextMessageRole, ModelSelection, ProviderApiKind, RunId, SessionId, ToolCallId, TurnId,
    storage::InMemoryBlobStore,
};
use llm_clients::{ApiResponse, HeaderSnapshot};
use llm_runtime::openai_completions::{materialize_create_request, result_from_response};
use serde_json::{Value, json};

fn entry(
    id: u64,
    kind: ContextEntryKind,
    source: ContextEntrySource,
    content_ref: BlobRef,
) -> ContextEntry {
    ContextEntry {
        entry_id: ContextEntryId::new(id),
        key: None,
        kind,
        source,
        content: harness::ContentRef {
            content_ref,
            media_type: Some("text/plain".to_owned()),
            provider_kind: None,
        },
        preview: None,
        origin: None,
        provenance_ref: None,
        token_estimate: None,
        supersedes: None,
    }
}

async fn start_run(
    blobs: &InMemoryBlobStore,
    model: ModelSelection,
    history: Vec<ContextEntry>,
) -> (harness::CoreAgentDrive, harness::LlmGenerationRequest) {
    fn commit(drive: &mut harness::CoreAgentDrive, action: harness::CoreAgentAction) {
        let harness::CoreAgentAction::AppendEvents {
            expected_head,
            events,
        } = action
        else {
            panic!("expected events");
        };
        let first = expected_head.map_or(1, |head| head.seq.as_u64() + 1);
        drive
            .resume_appended(
                events
                    .into_iter()
                    .enumerate()
                    .map(|(index, event)| harness::session::StoredSessionEntry {
                        position: harness::session::SessionPosition {
                            seq: harness::session::EventSeq::new(first + index as u64),
                        },
                        observed_at_ms: event.observed_at_ms,
                        joins: event.joins,
                        event: event.event,
                    })
                    .collect(),
            )
            .expect("commit events");
    }

    let mut drive = harness::CoreAgentDrive::from_replayed(
        SessionId::new("provider-replay"),
        harness::CoreAgentState::new(),
    );
    let action = drive
        .admit_command(
            harness::CoreAgentCommand::OpenSession {
                config: harness::SessionConfig {
                    model,
                    generation: Default::default(),
                    limits: Default::default(),
                    context: harness::ContextConfig {
                        input_limit_tokens: None,
                        compaction: None,
                    },
                    features: Default::default(),
                },
            },
            1,
        )
        .expect("open session");
    commit(&mut drive, action);
    if let Some(last) = history.last() {
        // Restore a settled first run in stored order, before the next run plans its request.
        let mut state = drive.state().clone();
        state.context.revision = 1;
        state.id_cursors.last_context_entry_id = last.entry_id.as_u64();
        state.id_cursors.last_run_id = 1;
        state.id_cursors.last_turn_id = 1;
        state.context.entries = history;
        drive = harness::CoreAgentDrive::from_replayed(SessionId::new("provider-replay"), state);
    }
    let action = drive
        .admit_command(
            harness::CoreAgentCommand::RequestRun(harness::RunRequestCommand {
                requested_by: None,
                submission_id: None,
                notify_on_terminal: Vec::new(),
                run_config: Default::default(),
                model_facts: Default::default(),
                source: harness::RunRequestSource::Input {
                    input: vec![ContextEntryInput {
                        kind: ContextEntryKind::Message {
                            role: ContextMessageRole::User,
                        },
                        content: harness::ContentRef::text(
                            blobs.insert_text("Inspect the workspace").await,
                        ),
                        preview: None,
                        origin: None,
                        provenance_ref: None,
                        token_estimate: None,
                    }],
                },
            }),
            2,
        )
        .expect("request run");
    commit(&mut drive, action);
    let mut generation = None;
    for tick in 3..30 {
        match drive.next_action(tick, 64).expect("drive") {
            harness::CoreAgentAction::GenerateLlm { request } => {
                generation = Some(request);
                break;
            }
            action => commit(&mut drive, action),
        }
    }
    (drive, generation.expect("generation request"))
}

#[tokio::test(flavor = "current_thread")]
async fn harness_completion_history_reconstructs_one_message_and_preserves_request_prefixes() {
    let blobs = InMemoryBlobStore::new();
    let (drive, generation) = start_run(
        &blobs,
        ModelSelection {
            api_kind: ProviderApiKind::OpenAiCompletions,
            provider_id: "openai".into(),
            model: "gpt-6.1-terra".into(),
        },
        vec![],
    )
    .await;
    let initial = materialize_create_request(&blobs, &generation.request)
        .await
        .expect("initial request");
    let tool = json!({"id":"call_1", "type":"function", "function": {
        "name":"lookup", "arguments":"{ \"path\": \"/\" }"
    }});

    // The request policy deliberately lowers visible content to text and
    // excludes response metadata. Reasoning/signatures and calls must still
    // rejoin that message exactly, using provenance assigned by the harness.
    for (content, refusal, expected_content, with_tools) in [
        (json!("Checking"), Value::Null, json!("Checking"), true),
        (
            json!([{"type":"text", "text":"Hello "}, {"type":"text", "text":"world"}]),
            Value::Null,
            json!("Hello world"),
            true,
        ),
        (
            Value::Null,
            json!("Cannot do that"),
            json!("Cannot do that"),
            false,
        ),
        (Value::Null, Value::Null, Value::Null, true),
        (json!("Done"), Value::Null, json!("Done"), false),
    ] {
        let mut native = json!({
            "role":"assistant", "content":content, "refusal":refusal,
            "reasoning_content":"exact reasoning", "reasoning":"compatible reasoning",
            "reasoning_details":[{"type":"reasoning.text", "text":"exact", "signature":"sig_1"}],
            "response_metadata":{"retained":true}
        });
        if !content.is_null() || !refusal.is_null() {
            native["annotations"] = json!([]);
        }
        if with_tools {
            native["tool_calls"] = json!([tool.clone()]);
        }
        let raw = json!({"id":"completion", "choices":[{
            "index":0, "finish_reason": if with_tools { "tool_calls" } else { "stop" },
            "message":native
        }]});
        let response = ApiResponse {
            parsed: serde_json::from_value(raw.clone()).expect("response"),
            raw_json: raw,
            status: 200,
            headers: HeaderSnapshot::default(),
        };
        let result = result_from_response(&blobs, &generation, &response)
            .await
            .expect("convert");
        let proposals =
            harness::generation_result_proposals(drive.state(), result).expect("engine provenance");
        let retained = proposals
            .into_iter()
            .find_map(|proposal| match proposal.event {
                harness::CoreAgentEvent::Context(harness::ContextEvent::EntriesApplied {
                    entries,
                    ..
                }) => Some(entries),
                _ => None,
            })
            .expect("context entries");
        assert!(
            retained
                .iter()
                .any(|entry| matches!(entry.source, ContextEntrySource::Reasoning { .. }))
        );
        let mut followup = generation.request.clone();
        followup.context.entries.extend(retained.clone());
        let replay = materialize_create_request(&blobs, &followup)
            .await
            .expect("reconstruct");
        assert_eq!(
            &replay.messages[..initial.messages.len()],
            &initial.messages
        );
        assert_eq!(replay.messages.len(), initial.messages.len() + 1);
        let mut expected = json!({
            "role":"assistant", "content":expected_content,
            "reasoning_content":native["reasoning_content"], "reasoning":native["reasoning"],
            "reasoning_details":native["reasoning_details"]
        });
        if !refusal.is_null() {
            expected["refusal"] = refusal;
        }
        if with_tools {
            expected["tool_calls"] = native["tool_calls"].clone();
        }
        assert_eq!(
            serde_json::to_value(replay.messages.last().unwrap()).unwrap(),
            expected
        );

        let (kind, source) = if with_tools {
            (
                ContextEntryKind::ToolResult {
                    call_id: ToolCallId::new("call_1"),
                    is_error: false,
                },
                ContextEntrySource::Tool {
                    run_id: generation.run_id,
                    turn_id: generation.turn_id,
                    batch_id: None,
                },
            )
        } else {
            (
                ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                },
                ContextEntrySource::RunInput {
                    run_id: RunId::new(2),
                    input_index: 0,
                },
            )
        };
        followup.context.entries.push(entry(
            100,
            kind,
            source,
            blobs.insert_text("Continue").await,
        ));
        let with_result = materialize_create_request(&blobs, &followup)
            .await
            .expect("tool followup");
        assert_eq!(
            &with_result.messages[..replay.messages.len()],
            &replay.messages
        );

        // Adjacent turns (including a new run with a reused turn number)
        // must never absorb one another's reasoning or tool calls.
        for (run_id, turn_id) in [
            (generation.run_id, TurnId::new(2)),
            (RunId::new(2), generation.turn_id),
        ] {
            let mut adjacent = retained.clone();
            adjacent.extend(retained.iter().cloned().map(|mut entry| {
                entry.source = match entry.kind {
                    ContextEntryKind::ReasoningState => {
                        ContextEntrySource::Reasoning { run_id, turn_id }
                    }
                    _ => ContextEntrySource::AssistantOutput { run_id, turn_id },
                };
                entry
            }));
            let mut adjacent_request = generation.request.clone();
            adjacent_request.context.entries = adjacent;
            let replay = materialize_create_request(&blobs, &adjacent_request)
                .await
                .expect("adjacent turns");
            assert_eq!(
                serde_json::to_value(replay.messages).unwrap(),
                json!([expected.clone(), expected.clone()])
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_note_recorded_during_a_tool_call_follows_its_result_on_every_provider_wire() {
    use llm_runtime::{anthropic_messages, openai_responses};
    const NOTE: &str = "Message from agent child (run 1):\nCheck the index.";
    let blobs = InMemoryBlobStore::new();
    for (api_kind, provider_id, model, native_kind, native_call) in [
        (
            ProviderApiKind::OpenAiCompletions,
            "openai",
            "gpt-6.1-terra",
            llm_runtime::openai_completions::OPENAI_COMPLETIONS_TOOL_CALL_PROVIDER_KIND,
            json!({"type":"function","id":"call_1","function":{"name":"agent_run","arguments":"{}"}}),
        ),
        (
            ProviderApiKind::OpenAiResponses,
            "openai",
            "gpt-6.1-terra",
            "openai.responses.function_call",
            json!({"type":"function_call", "call_id":"call_1","name":"agent_run","arguments":"{}"}),
        ),
        (
            ProviderApiKind::AnthropicMessages,
            "anthropic",
            "claude-sonnet-4-6",
            "anthropic.messages.tool_use",
            json!({"type":"tool_use","id":"call_1","name":"agent_run","input":{}}),
        ),
    ] {
        let call_id = ToolCallId::new("call_1");
        let mut call = entry(
            2,
            ContextEntryKind::ToolCall {
                call_id: call_id.clone(),
                name: harness::ToolName::new("agent_run"),
            },
            ContextEntrySource::AssistantOutput {
                run_id: RunId::new(1),
                turn_id: TurnId::new(1),
            },
            llm_runtime::blob_io::put_json(&blobs, &native_call)
                .await
                .unwrap(),
        );
        call.content.media_type = Some("application/json".into());
        call.content.provider_kind = Some(native_kind.into());
        let user_message = ContextEntryKind::Message {
            role: ContextMessageRole::User,
        };
        let mut note = entry(
            3,
            user_message.clone(),
            ContextEntrySource::ContextEdit,
            blobs.insert_text(NOTE).await,
        );
        note.key = Some(harness::ContextEntryKey::new("runtime.agent_message.test"));
        note.origin = Some("agent:child".into());
        let history = vec![
            entry(
                1,
                user_message,
                ContextEntrySource::RunInput {
                    run_id: RunId::new(1),
                    input_index: 0,
                },
                blobs.insert_text("Ask a reviewer").await,
            ),
            call,
            note,
            entry(
                4,
                ContextEntryKind::ToolResult {
                    call_id,
                    is_error: false,
                },
                ContextEntrySource::Tool {
                    run_id: RunId::new(1),
                    turn_id: TurnId::new(1),
                    batch_id: Some(harness::ToolBatchId::new(1)),
                },
                blobs.insert_text("Review complete").await,
            ),
        ];
        let (_, generation) = start_run(
            &blobs,
            ModelSelection {
                api_kind: api_kind.clone(),
                provider_id: provider_id.into(),
                model: model.into(),
            },
            history,
        )
        .await;
        let request = &generation.request;
        assert_eq!(
            request
                .context
                .entries
                .iter()
                .map(|e| e.entry_id.as_u64())
                .take(4)
                .collect::<Vec<_>>(),
            [1, 2, 4, 3]
        );
        match api_kind {
            ProviderApiKind::OpenAiCompletions => {
                let wire = serde_json::to_value(
                    materialize_create_request(&blobs, request).await.unwrap(),
                )
                .unwrap();
                assert_eq!(wire["messages"][1]["tool_calls"][0]["id"], "call_1");
                assert_eq!(wire["messages"][2]["tool_call_id"], "call_1");
                assert_eq!(wire["messages"][3]["content"][0]["text"], NOTE);
            }
            ProviderApiKind::OpenAiResponses => {
                let wire = serde_json::to_value(
                    openai_responses::materialize_create_request(&blobs, request)
                        .await
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(wire["input"][1]["call_id"], "call_1");
                assert_eq!(wire["input"][2]["type"], "function_call_output");
                assert_eq!(wire["input"][2]["call_id"], "call_1");
                assert_eq!(wire["input"][3]["content"][0]["text"], NOTE);
            }
            ProviderApiKind::AnthropicMessages => {
                let wire = serde_json::to_value(
                    anthropic_messages::materialize_create_request(&blobs, request)
                        .await
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(wire["messages"][1]["content"][0]["id"], "call_1");
                assert_eq!(wire["messages"][2]["content"][0]["tool_use_id"], "call_1");
                assert_eq!(wire["messages"][2]["content"][1]["text"], NOTE);
            }
        }
    }
}
