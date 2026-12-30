//! Exercise passive delivery and user steering while a parent awaits its child.
use super::*;
use harness::ContextEntrySource;
use serde_json::json;
use tokio::sync::Notify;

const FINDING: &str = "The migration needs an index.";
const STEERING: &str = "Keep the release date private and tell the reviewer to check indexes.";
const FORWARDED: &str = "Please check the indexes.";

pub(super) async fn generate(
    llm: &ScriptedAgentLlm,
    request: &LlmGenerationRequest,
    gate: &Notify,
) -> Result<LlmGenerationResult, CoreAgentIoError> {
    let mut brief = String::new();
    let mut results = Vec::new();
    let mut notes = Vec::new();
    let mut steering = Vec::new();
    for entry in &request.request.context.entries {
        let read = || llm.blobs.read_text(&entry.content.content_ref);
        match &entry.source {
            ContextEntrySource::RunInput { run_id, .. } if *run_id == request.run_id => {
                brief = read().await.map_err(io_error)?;
            }
            ContextEntrySource::Steering { .. } => steering.push(read().await.map_err(io_error)?),
            ContextEntrySource::Tool { run_id, .. }
                if *run_id == request.run_id
                    && matches!(entry.kind, ContextEntryKind::ToolResult { .. }) =>
            {
                results.push(read().await.map_err(io_error)?);
            }
            _ if entry.origin.is_some()
                && matches!(entry.kind, ContextEntryKind::Message { .. }) =>
            {
                notes.push(read().await.map_err(io_error)?);
            }
            _ => {}
        }
    }

    if brief == "HOLD_QUEUE" {
        gate.notified().await;
        return llm.final_result(request, "released".into()).await;
    }
    if let Some(call) = brief.strip_prefix("CALL ") {
        return session_tools::generate(llm, request, call).await;
    }
    let call = if let Some(profile) = brief.strip_prefix("REVIEW_WITH_NOTES ") {
        match results.as_slice() {
            [] => (
                AGENT_START_TOOL_NAME,
                json!({"profile":profile, "input":"REPORT_FINDING"}),
            ),
            [started] => {
                let promise = parse_reply_promise(started).ok_or_else(|| io_error(started))?;
                (AWAIT_TOOL_NAME, json!({"promises":[promise], "mode":"all"}))
            }
            [started, _] => {
                if !steering.iter().any(|text| text == STEERING)
                    || !notes.iter().any(|text| text.contains(FINDING))
                {
                    return Err(io_error(
                        "parent must receive both user steering and the child's note",
                    ));
                }
                let result: serde_json::Value = serde_json::from_str(started).map_err(io_error)?;
                let child = result["session_id"]
                    .as_str()
                    .ok_or_else(|| io_error(started))?;
                ("agent_message", json!({"to":child,"text":FORWARDED}))
            }
            [_, _, receipt] => return llm.final_result(request, receipt.clone()).await,
            _ => return Err(io_error("unexpected extra parent tool call")),
        }
    } else if brief == "REPORT_FINDING" {
        if let Some(receipt) = results.first() {
            if !receipt.starts_with("Message recorded in ") {
                return Err(io_error(format!("child message failed: {receipt}")));
            }
            gate.notified().await;
            return llm
                .final_result(request, "review finished".to_owned())
                .await;
        }
        ("agent_message", json!({"to":"parent","text":FINDING}))
    } else if brief == "READ_NOTE" {
        if !steering.is_empty() || !notes.iter().any(|note| note.contains(FORWARDED)) {
            return Err(io_error(
                "child must receive only the note its parent chose to send",
            ));
        }
        return llm.final_result(request, FORWARDED.to_owned()).await;
    } else {
        return Err(io_error(format!("unexpected message test brief: {brief}")));
    };

    llm.tool_calls_result(request, vec![call]).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal and PostgreSQL"]
async fn parent_and_child_exchange_notes_without_waking_or_forwarding_steering()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    require_storage_live_env()?;
    let gate = Arc::new(Notify::new());
    run_with_agent_gateway(
        SubagentWaitPolicy::default(),
        None,
        Some(WorkerHook::Messages(gate.clone())),
        support::live::LIVE_TEST_BUDGET,
        move |client, parent, api, _, sessions, model| async move {
            let profile = create_child_profile(&api).await?;
            let first = start_parent(
                &api,
                &parent,
                &model,
                &profile,
                1,
                &format!("REVIEW_WITH_NOTES {profile}"),
            )
            .await?;
            let scenario = check_message_exchange(&api, &sessions, &parent, &first, &gate).await;
            gate.notify_one();
            let ids = list_children(&sessions, &parent).await?;
            api.close_session(SessionCloseParams {
                session_id: parent.to_string(),
                force: true,
            })
            .await?;
            let mut cleanup = vec![parent];
            cleanup.extend(ids.into_iter().map(|c| c.session_id));
            cleanup_agent_test(&client, &api, profile, &cleanup).await;
            scenario
        },
    )
    .await
}

async fn check_message_exchange(
    api: &GatewayAgentApi,
    sessions: &Arc<dyn SessionStore>,
    parent: &SessionId,
    first: &str,
    gate: &Notify,
) -> anyhow::Result<()> {
    support::live::wait_for_event(api, parent, |event| {
        matches!(event, api::SessionEventKindView::ContextEntriesApplied { entries, .. }
            if entries.iter().any(|e| e.key.as_deref().is_some_and(|k| k.starts_with("runtime.agent_message."))
                && e.text.as_deref().is_some_and(|t| t.contains(FINDING))))
    }).await?;
    let steered = api
        .steer_run(api::RunSteerParams {
            queued_run_id: None,
            enqueue_if_finished: false,
            session_id: parent.to_string(),
            run_id: first.to_owned(),
            submission_id: None,
            items: vec![InputItem::Text {
                text: STEERING.into(),
                origin: None,
                provenance_ref: None,
            }],
        })
        .await?;
    anyhow::ensure!(
        steered.run.status == api::RunStatus::Parked,
        "awaiting parent woke before its child completed"
    );
    gate.notify_one();
    let answer = wait_for_terminal_run(api, parent, first).await?;
    anyhow::ensure!(answer.status == api::RunStatus::Completed, "{answer:?}");
    let children = list_children(sessions, parent).await?;
    let [child] = children.as_slice() else {
        anyhow::bail!("expected one child")
    };
    let child = &child.session_id;
    let receipt = format!(
        "Message recorded in {} for the next model step.",
        session_handle(child).await?
    );
    anyhow::ensure!(
        final_assistant_text(&answer) == Some(receipt.as_str()),
        "{answer:?}"
    );
    let before = api
        .read_session(SessionReadParams {
            session_id: child.to_string(),
            run_limit: None,
        })
        .await?
        .session;
    anyhow::ensure!(
        before.runs.len() == 1 && before.runs[0].status == api::RunStatus::Completed,
        "a passive message started work"
    );
    let expected_origin = format!("agent:{parent}");
    let notes: Vec<_> = before
        .active_context
        .entries
        .iter()
        .filter(|e| e.origin.as_deref() == Some(expected_origin.as_str()))
        .collect();
    let [note] = notes.as_slice() else {
        anyhow::bail!("expected one note from parent, got {notes:?}")
    };
    anyhow::ensure!(
        note.text.as_deref().is_some_and(|t| t.ends_with(FORWARDED)),
        "{note:?}"
    );
    anyhow::ensure!(
        !before
            .active_context
            .entries
            .iter()
            .any(|e| e.text.as_deref().is_some_and(|t| t.contains(STEERING))),
        "raw user steering reached the child"
    );
    let second = support::live::start_text_run(api, child, "READ_NOTE").await?;
    let recalled = wait_for_terminal_run(api, child, &second.id).await?;
    anyhow::ensure!(
        final_assistant_text(&recalled) == Some(FORWARDED),
        "{recalled:?}"
    );
    Ok(())
}
