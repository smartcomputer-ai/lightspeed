//! A parent closes a child it no longer needs with `agent_close`: refused
//! while the child's assignment is outstanding, then closing the child and
//! its own children once the assignment is awaited.
use super::*;
use serde_json::json;
use tools::agent_close::AGENT_CLOSE_TOOL_NAME;

const OUTSTANDING: &str = "still has an outstanding assignment";

/// Briefs: `CLOSE_CHILD_FLOW <child> <grandchild>` for the parent,
/// `SLOW_AGENT_RUN <grandchild>` for the child, which holds its assignment
/// open for a while before it runs a grandchild, and `USE_CLOSED_CHILD <id>`
/// for a follow-up assignment to a closed child.
pub(super) fn handles(brief: &str) -> bool {
    ["CLOSE_CHILD_FLOW ", "SLOW_AGENT_RUN ", "USE_CLOSED_CHILD "]
        .iter()
        .any(|prefix| brief.starts_with(prefix))
}

pub(super) async fn generate(
    model: &SubagentScriptedLlm,
    request: &LlmGenerationRequest,
    brief: &str,
) -> Result<LlmGenerationResult, CoreAgentIoError> {
    // This run's tool results in order, each with the tool that produced it.
    let mut results: Vec<(&str, String)> = Vec::new();
    for entry in &request.request.context.entries {
        let ContextEntryKind::ToolResult { call_id, .. } = &entry.kind else {
            continue;
        };
        if !matches!(entry.source, harness::ContextEntrySource::Tool { run_id, .. } if run_id == request.run_id)
        {
            continue;
        }
        let tool = [
            AGENT_DELEGATE_TOOL_NAME,
            AGENT_RUN_TOOL_NAME,
            AGENT_CLOSE_TOOL_NAME,
            AWAIT_TOOL_NAME,
            "agent_list",
        ]
        .into_iter()
        .find(|name| call_id.as_str().starts_with(&format!("{name}_call_")))
        .ok_or_else(|| io_error(format!("unexpected tool result {call_id}")))?;
        let text = model
            .blobs
            .read_text(&entry.content.content_ref)
            .await
            .map_err(io_error)?;
        results.push((tool, text));
    }
    let call = |name, arguments| model.tool_calls_result(request, vec![(name, arguments)]);

    if let Some(grandchild) = brief.strip_prefix("SLOW_AGENT_RUN ") {
        if let Some((_, result)) = results.first() {
            return model
                .final_result(request, format!("child done: {result}"))
                .await;
        }
        // Keep the assignment outstanding while the parent tries to close.
        tokio::time::sleep(Duration::from_secs(8)).await;
        return call(
            AGENT_RUN_TOOL_NAME,
            json!({"agent": grandchild, "input": "CHILD_TASK 0", "label": "grandchild"}),
        )
        .await;
    }
    if let Some(child) = brief.strip_prefix("USE_CLOSED_CHILD ") {
        if let Some((_, result)) = results.first() {
            return model.final_result(request, result.clone()).await;
        }
        return call(
            AGENT_RUN_TOOL_NAME,
            json!({"child_session_id": child, "input": "CHILD_TASK 1"}),
        )
        .await;
    }
    let (child_profile, grandchild_profile) = brief
        .strip_prefix("CLOSE_CHILD_FLOW ")
        .and_then(|args| args.split_once(' '))
        .ok_or_else(|| io_error(format!("unexpected close brief: {brief}")))?;
    let Some((_, ack)) = results.first() else {
        return call(
            AGENT_DELEGATE_TOOL_NAME,
            json!({
                "agent": child_profile,
                "input": format!("SLOW_AGENT_RUN {grandchild_profile}"),
                "label": "closable child"
            }),
        )
        .await;
    };
    let promise = parse_reply_promise(ack).ok_or_else(|| io_error(format!("no promise: {ack}")))?;
    // The spawned child appears in the listing once its session exists.
    let child = results
        .iter()
        .filter(|(tool, _)| *tool == "agent_list")
        .find_map(|(_, listing)| listed_child(listing));
    let Some(child) = child else {
        if results.len() > 60 {
            return Err(io_error("the delegated child never appeared in agent_list"));
        }
        if results.len() > 1 {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        return call("agent_list", json!({})).await;
    };
    let closes: Vec<_> = results
        .iter()
        .filter(|(tool, _)| *tool == AGENT_CLOSE_TOOL_NAME)
        .map(|(_, text)| text.as_str())
        .collect();
    let awaited = results
        .iter()
        .find(|(tool, _)| *tool == AWAIT_TOOL_NAME)
        .map(|(_, text)| text.as_str());
    match (closes.as_slice(), awaited) {
        ([], None) => call(AGENT_CLOSE_TOOL_NAME, json!({"child_session_id": child})).await,
        ([_], None) => {
            call(
                AWAIT_TOOL_NAME,
                json!({"promises": [promise], "mode": "all", "timeout_ms": 60_000}),
            )
            .await
        }
        ([_], Some(_)) => call(AGENT_CLOSE_TOOL_NAME, json!({"child_session_id": child})).await,
        ([refused, closed], Some(awaited)) => model
            .final_result(
                request,
                json!({"child": child, "refused": refused, "awaited": awaited, "closed": closed})
                    .to_string(),
            )
            .await,
        _ => Err(io_error(format!("unexpected close flow: {results:?}"))),
    }
}

fn listed_child(listing: &str) -> Option<String> {
    let listing: serde_json::Value = serde_json::from_str(listing).ok()?;
    listing["agents"]
        .as_array()?
        .iter()
        .find(|agent| agent["relation"] == "child")
        .and_then(|agent| agent["session_id"].as_str())
        .map(str::to_owned)
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn agent_close_closes_an_awaited_child_and_its_descendants() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    run_with_scripted_subagent_live_worker(async |client, parent, api, _blobs, sessions, model| {
        let grandchild_profile = create_child_profile(api.as_ref()).await?;
        let child_profile = create_child_profile_with_config(
            api.as_ref(),
            SessionConfig {
                // The tree's limit counts the child's own assignment.
                features: Some(subagents_features(&grandchild_profile, 4)),
                ..SessionConfig::default()
            },
        )
        .await?;
        let scenario = close_flow(
            &api,
            &sessions,
            &parent,
            &model,
            &child_profile,
            &grandchild_profile,
        )
        .await;
        let mut cleanup = vec![parent.clone()];
        for child in list_children(&sessions, &parent).await? {
            cleanup.extend(
                list_children(&sessions, &child.session_id)
                    .await?
                    .into_iter()
                    .map(|grandchild| grandchild.session_id),
            );
            cleanup.push(child.session_id);
        }
        let _ = api
            .delete_profile(ProfileDeleteParams {
                profile_id: grandchild_profile,
            })
            .await;
        cleanup_subagent_test(&client, api.as_ref(), child_profile, &cleanup).await;
        scenario
    })
    .await
}

async fn close_flow(
    api: &Arc<GatewayAgentApi>,
    sessions: &Arc<dyn SessionStore>,
    parent: &SessionId,
    model: &ModelSelection,
    child_profile: &ProfileId,
    grandchild_profile: &ProfileId,
) -> anyhow::Result<()> {
    let run_id = start_subagent_parent(
        api.as_ref(),
        parent,
        model,
        child_profile,
        4,
        &format!("CLOSE_CHILD_FLOW {child_profile} {grandchild_profile}"),
    )
    .await?;
    let run = support::live::wait_for_terminal_run_with_timeout(
        api.as_ref(),
        parent,
        &run_id,
        Duration::from_secs(90),
    )
    .await?;
    anyhow::ensure!(run.status == api::RunStatus::Completed, "{run:?}");
    let report: serde_json::Value = serde_json::from_str(
        final_assistant_text(&run).ok_or_else(|| anyhow::anyhow!("no parent answer: {run:?}"))?,
    )?;
    let child = SessionId::new(report["child"].as_str().unwrap_or_default());
    let refused = report["refused"].as_str().unwrap_or_default();
    anyhow::ensure!(
        refused.contains(OUTSTANDING) && refused.contains(child.as_str()),
        "agent_close was not refused while the assignment was outstanding: {refused}"
    );
    anyhow::ensure!(
        report["awaited"]
            .as_str()
            .is_some_and(|text| text.contains("child done")),
        "the awaited assignment did not complete: {report}"
    );
    anyhow::ensure!(
        report["closed"].as_str() == Some(format!("Closed child {child}.").as_str()),
        "{report}"
    );
    let closes: Vec<_> = run
        .tool_batches
        .iter()
        .flat_map(|batch| &batch.calls)
        .filter(|call| call.tool_name == AGENT_CLOSE_TOOL_NAME)
        .map(|call| call.status)
        .collect();
    anyhow::ensure!(
        closes == [api::ToolItemStatus::Failed, api::ToolItemStatus::Succeeded],
        "{closes:?}"
    );

    let children = list_children(sessions, parent).await?;
    let [listed] = children.as_slice() else {
        anyhow::bail!("expected one child, got {children:?}")
    };
    anyhow::ensure!(listed.session_id == child);
    let grandchildren = list_children(sessions, &child).await?;
    anyhow::ensure!(
        grandchildren.len() == 1,
        "the child did not run a grandchild: {grandchildren:?}; {report}"
    );
    for session in [&child, &grandchildren[0].session_id] {
        let record = sessions
            .load_session(session)
            .await?
            .ok_or_else(|| anyhow::anyhow!("{session} disappeared"))?;
        anyhow::ensure!(
            record.lifecycle_status == harness::storage::SessionLifecycleStatus::Closed,
            "{session} is still {:?}",
            record.lifecycle_status
        );
    }

    // A closed child takes no further assignment.
    let follow_up =
        support::live::start_text_run(api, parent, &format!("USE_CLOSED_CHILD {child}")).await?;
    let follow_up = wait_for_terminal_run(api.as_ref(), parent, &follow_up.id).await?;
    let call = follow_up
        .tool_batches
        .iter()
        .flat_map(|batch| &batch.calls)
        .find(|call| call.tool_name == AGENT_RUN_TOOL_NAME)
        .ok_or_else(|| anyhow::anyhow!("no follow-up agent_run: {follow_up:?}"))?;
    anyhow::ensure!(
        call.status == api::ToolItemStatus::Failed
            && call
                .output
                .as_deref()
                .is_some_and(|text| text.contains("must identify an open direct child")),
        "{call:?}"
    );
    Ok(())
}
