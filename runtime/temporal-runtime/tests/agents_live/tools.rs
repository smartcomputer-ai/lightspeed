//! What an agent finds, reads and changes with its tools, called by the model.
use super::*;
use serde_json::{Value, json};

/// Calls one tool with the arguments of the brief, and answers with its last result.
pub(super) async fn generate(
    model: &ScriptedAgentLlm,
    request: &LlmGenerationRequest,
    call: &str,
) -> Result<LlmGenerationResult, CoreAgentIoError> {
    let result = request.request.context.entries.iter().rfind(|entry| {
        matches!(entry.kind, ContextEntryKind::ToolResult { .. })
            && matches!(entry.source, harness::ContextEntrySource::Tool { run_id, .. } if run_id == request.run_id)
    });
    if let Some(result) = result {
        let text = model
            .blobs
            .read_text(&result.content.content_ref)
            .await
            .map_err(io_error)?;
        return model.final_result(request, text).await;
    }
    let (tool, arguments) = call
        .split_once(' ')
        .ok_or_else(|| io_error("a call needs arguments"))?;
    let arguments = serde_json::from_str(arguments).map_err(io_error)?;
    model
        .tool_calls_result(request, vec![(tool, arguments)])
        .await
}

/// Lets the session call `tool` in a run of its own. Work that it starts is awaited.
pub(super) async fn call(
    api: &GatewayAgentApi,
    session: &SessionId,
    tool: &str,
    arguments: Value,
) -> anyhow::Result<String> {
    let run =
        support::live::start_text_run(api, session, &format!("CALL {tool} {arguments}")).await?;
    let run = wait_for_terminal_run(api, session, &run.id).await?;
    anyhow::ensure!(run.status == api::RunStatus::Completed, "{run:?}");
    Ok(final_assistant_text(&run).unwrap_or_default().to_owned())
}

pub(super) async fn call_json(
    api: &GatewayAgentApi,
    session: &SessionId,
    tool: &str,
    arguments: Value,
) -> anyhow::Result<Value> {
    let answer = call(api, session, tool, arguments).await?;
    serde_json::from_str(&answer).map_err(|_| anyhow::anyhow!("{tool}: {answer}"))
}

async fn start(
    api: &GatewayAgentApi,
    id: &SessionId,
    model: &ModelSelection,
    visibility: api::Visibility,
    config: Value,
) -> anyhow::Result<()> {
    let config: AgentConfig = serde_json::from_value(config)?;
    api.start_session(SessionStartParams {
        access: Some(api::AccessInput {
            visibility: Some(visibility),
        }),
        metadata: Default::default(),
        session_id: Some(id.to_string()),
        display_name: None,
        config: Some(AgentConfig {
            model: Some(model_to_api(model).into()),
            ..config
        }),
        environment: None,
        profile: None,
        delete_after_close_ms: None,
        integration: None,
    })
    .await?;
    Ok(())
}

fn ids(list: &Value, of: &str) -> Vec<String> {
    let id = if of == "agents" { "session_id" } else { "id" };
    list[of]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry[id].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal and PostgreSQL"]
async fn agent_read_counts_the_queue_beyond_the_run_summary_page() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    require_storage_live_env()?;
    let gate = Arc::new(tokio::sync::Notify::new());
    run_with_agent_gateway(
        SubagentWaitPolicy::default(),
        None,
        Some(WorkerHook::Messages(gate.clone())),
        support::live::LIVE_TEST_BUDGET,
        async move |client, reader, api, _, _, model| {
            let target = SessionId::new(format!("{reader}_target"));
            start(
                &api,
                &reader,
                &model,
                api::Visibility::Restricted,
                json!({"agents": {"reach": "all"}}),
            )
            .await?;
            start(&api, &target, &model, api::Visibility::Universe, json!({})).await?;
            let check = async {
                let active = support::live::start_text_run(&api, &target, "HOLD_QUEUE").await?;
                for _ in 0..21 {
                    let run = support::live::start_text_run(&api, &target, "later").await?;
                    anyhow::ensure!(run.status == api::RunStatus::Queued, "{run:?}");
                }
                let read =
                    call_json(&api, &reader, "agent_read", json!({"session_id": target})).await?;
                anyhow::ensure!(
                    read["run"] == active.id && read["queued_runs"] == 21,
                    "{read}"
                );
                anyhow::Ok(())
            }
            .await;
            for id in [&target, &reader] {
                terminate_live_session(&client, id, "queue test cleanup").await;
            }
            gate.notify_one();
            check
        },
    )
    .await
}

/// Both sessions use the provider. Check the calls too, since the parent could
/// answer the question without ever giving the child work.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL, MinIO and OPENAI_API_KEY (costs real money)"]
async fn openai_starts_waits_for_and_reads_a_child() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    support::live::require_openai_live_env()?;
    support::live::run_with_live_worker_builder(
        |client, queue| async move {
            let store = pg_store_from_env().await?;
            let api = GatewayAgentApi::builder(client.clone(), store.clone())
                .with_task_queue(queue)
                .build();
            let state = ActivityState::from_pg_store_with_default_runtime(store.clone())?
                .with_workflow_tool_executions(client)
                .with_subagent_runtime(Arc::new(AgentApiSubagentRuntime::new(Arc::new(api))));
            Ok(WorkerActivities::for_universe(store.config().universe_id, state))
        },
        |client, queue, parent| async move {
            let model = support::live::openai_live_model();
            let store = pg_store_from_env().await?;
            support::live::seed_agent_default(&store, &model).await?;
            support::live::provide_model_through_live_tests_vault(
                &client, store.config().universe_id, &model.provider_id,
            ).await?;
            let api = GatewayAgentApi::builder(client, store).with_task_queue(queue).build();
            let config = AgentConfig {
                agents: Some(api::Agents {
                    configure: true,
                    max_depth: Some(1),
                    max_concurrent: Some(1),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let run = start_parent_with_config(
                &api, &parent, &model, config, None,
                r#"Call agent_start once with config {"instructions":"Return just the product as digits."},
                label Calculator and input "What is 17 times 23?". Call await on the promise,
                then agent_read on that child to verify its answer. Reply only with the verified number."#,
            ).await?;
            let result = wait_for_terminal_run(&api, &parent, &run).await;
            api.close_session(SessionCloseParams { session_id: parent.to_string(), force: true }).await?;
            let run = result?;
            anyhow::ensure!(run.status == api::RunStatus::Completed, "{run:?}");
            let mut calls = run.tool_batches.iter().flat_map(|batch| &batch.calls)
                .filter(|call| call.status == api::ToolItemStatus::Succeeded && !call.is_error);
            let mut next = |name: &str| calls.find(|call| call.tool_name == name)
                .ok_or_else(|| anyhow::anyhow!("missing successful {name}: {:?}", run.tool_batches));
            let started = next(AGENT_START_TOOL_NAME)?;
            let ack: Value = serde_json::from_str(started.output.as_deref().unwrap_or_default())?;
            let waited = next(AWAIT_TOOL_NAME)?;
            let reply: Value = serde_json::from_str(waited.output.as_deref().unwrap_or_default())?;
            let child: tools::agents::SubagentResultEnvelope =
                serde_json::from_value(reply["results"][0]["output"].clone())?;
            anyhow::ensure!(child.session_id.starts_with("@s") && ack["session_id"] == child.session_id, "{ack} {child:?}");
            anyhow::ensure!(child.status == tools::agents::SubagentResultStatus::Completed, "{child:?}");
            anyhow::ensure!(child.output.as_deref().map(str::trim) == Some("391"), "{child:?}");
            let read = next("agent_read")?;
            let args: Value = serde_json::from_str(read.arguments.as_deref().unwrap_or_default())?;
            anyhow::ensure!(args["session_id"] == child.session_id, "{args}");
            anyhow::ensure!(final_assistant_text(&run).map(str::trim) == Some("391"), "{run:?}");
            Ok(())
        },
    ).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal and PostgreSQL"]
async fn an_agent_describes_reads_and_reconfigures_its_child() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    require_storage_live_env()?;
    run_with_scripted_agents(async |client, lead, api, _, sessions, model| {
        let profile = create_child_profile(&api).await?;
        let workspace = api.create_vfs_workspace(Default::default()).await?.workspace.workspace_id;
        start(
            &api,
            &lead,
            &model,
            api::Visibility::Restricted,
            json!({"agents": {"profiles": [profile], "configure": true, "configureSelf": true, "maxDepth": 1}, "universe": {"workspaces": [workspace]}}),
        )
        .await?;
        let directory = call_json(&api, &lead, "universe_list", json!({"kind":"workspace"})).await?;
        let short = &directory["entries"][0]["id"];
        anyhow::ensure!(short.as_str().is_some_and(|s| s.starts_with("@w")), "{directory}");
        let started = call_json(
            &api,
            &lead,
            "agent_start",
            json!({
                "config": {"instructions": "Count.", "agents": {"profiles": "all"},
                    "workspaces":{"attached":[{"workspaceId":short,"path":"/data","access":"read"}]},
                    "universe":{"workspaces":[short]}},
                "input": "CHILD_TASK 7", "label": "Counter"
            }),
        )
        .await?;
        anyhow::ensure!(started["results"][0]["output"]["output"] == "child completed 7", "{started}");
        let [child] = &list_children(&sessions, &lead).await?[..] else {
            anyhow::bail!("expected one child");
        };
        let child = child.session_id.clone();
        let handle = session_handle(&child).await?;
        anyhow::ensure!(started["results"][0]["output"]["session_id"] == handle, "{started}");

        let read = call_json(&api, &lead, "agent_read", json!({"session_id": child})).await?;
        anyhow::ensure!(
            read["session_id"] == handle && read["name"] == "Counter"
                && read["activity"] == "idle"
                && read["config"]["instructions"] == "Count."
                && read["entries"].to_string().contains("child completed 7"),
            "{read}"
        );
        assert_eq!(&read["config"]["workspaces"]["attached"][0]["workspaceId"], short);
        assert_eq!(&read["config"]["universe"]["workspaces"][0], short);
        let saved = support::live::read_session_view(&api, &child).await?.config.unwrap();
        assert_eq!(saved.workspaces.unwrap().attached[0].workspace_id, workspace);
        assert_eq!(saved.universe.unwrap().workspaces, api::Selection::Listed(vec![workspace]));
        let revision = read["config_revision"].as_u64().expect("child configuration revision");
        let found = call_json(&api, &lead, "agent_read", json!({"session_id": child, "query": "CHILD_TASK"})).await?;
        anyhow::ensure!(found["entries"].as_array().is_some_and(|entries| entries.len() == 1), "{found}");

        // From the next run on, it works with the profile.
        let change = json!({"session_id": handle, "config_revision": revision, "profile": profile});
        let changed = call_json(&api, &lead, "agent_configure", change.clone()).await?;
        anyhow::ensure!(changed["config_revision"] == revision + 1, "{changed}");
        anyhow::ensure!(changed["session_id"] == handle);
        let stale = call(&api, &lead, "agent_configure", change).await?;
        anyhow::ensure!(stale.contains("revision"), "{stale}");
        let again = call_json(&api, &lead, "agent_assign", json!({"session_id": handle, "input": "CHILD_TASK 8"})).await?;
        anyhow::ensure!(again["results"][0]["output"]["output"] == "child completed 8", "{again}");
        let view = support::live::read_session_view(&api, &child).await?;
        anyhow::ensure!(view.profile.as_ref().is_some_and(|used| used.profile_id == profile), "{view:?}");
        anyhow::ensure!(view.active_config.as_ref().is_some_and(|config| config.agents.is_none()), "{view:?}");

        // It asks a person in its own session, and the lead sees that it waits.
        call(&api, &lead, "agent_assign", json!({
            "session_id": child, "input": r#"CALL ask_user {"question": "Which branch?"}"#
        }))
        .await?;
        let read = call_json(&api, &lead, "agent_read", json!({"session_id": child})).await?;
        anyhow::ensure!(read["waiting_for"][0].as_str().is_some_and(|text| text.contains("Which branch?")), "{read}");
        let list = call_json(&api, &lead, "agent_list", json!({})).await?;
        anyhow::ensure!(list["agents"][0]["relation"] == "child" && ids(&list, "agents") == [handle], "{list}");

        // Its own configuration changes from the next run, and its limits only narrow.
        let own = call_json(&api, &lead, "agent_read", json!({"session_id": "self"})).await?;
        let more = |depth| json!({
            "session_id": "self", "config_revision": own["config_revision"],
            "config": {"agents": {"profiles": "all", "configureSelf": true, "maxDepth": depth}}
        });
        let refused = call(&api, &lead, "agent_configure", more(5)).await?;
        anyhow::ensure!(refused.contains("maxDepth"), "{refused}");
        call_json(&api, &lead, "agent_configure", more(1)).await?;
        let refused = call(&api, &lead, "agent_start", json!({"config": {}, "input": "CHILD_TASK 9"})).await?;
        anyhow::ensure!(refused.contains("agents.configure"), "{refused}");

        cleanup_agent_test(&client, &api, profile, &[child, lead]).await;
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal and PostgreSQL"]
async fn an_agent_sees_what_is_shared_and_what_it_was_given() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    require_storage_live_env()?;
    run_with_scripted_agents(async |client, lead, api, _, _, model| {
        let id = |name: &str| SessionId::new(format!("{lead}_{name}"));
        let (shared, private, focused) = (id("shared"), id("private"), id("focused"));
        let workspace = async || {
            anyhow::Ok(
                api.create_vfs_workspace(Default::default())
                    .await?
                    .workspace
                    .workspace_id,
            )
        };
        let (given, hidden) = (workspace().await?, workspace().await?);
        let reaching = json!({"agents": {"reach": "all"}, "universe": {"workspaces": [given]}});
        start(&api, &lead, &model, api::Visibility::Restricted, reaching).await?;
        start(
            &api,
            &focused,
            &model,
            api::Visibility::Restricted,
            json!({"agents": {"profiles": "all"}}),
        )
        .await?;
        start(&api, &shared, &model, api::Visibility::Universe, json!({})).await?;
        start(
            &api,
            &private,
            &model,
            api::Visibility::Restricted,
            json!({}),
        )
        .await?;
        for session in [&shared, &private] {
            let run = support::live::start_text_run(&api, session, "CHILD_TASK 3").await?;
            wait_for_terminal_run(&api, session, &run.id).await?;
        }

        let list = call_json(
            &api,
            &lead,
            "agent_list",
            json!({"scope": "all", "query": lead}),
        )
        .await?;
        let shared_handle = session_handle(&shared).await?;
        anyhow::ensure!(ids(&list, "agents") == [shared_handle.clone()], "{list}");
        let read = call_json(&api, &lead, "agent_read", json!({"session_id": shared})).await?;
        anyhow::ensure!(
            read["entries"].to_string().contains("child completed 3"),
            "{read}"
        );
        let noted = call(
            &api,
            &lead,
            "agent_message",
            json!({"to": shared_handle, "text": "Hello"}),
        )
        .await?;
        anyhow::ensure!(noted.contains("Message recorded"), "{noted}");
        // Sharing it neither starts work there nor allows changes to it.
        let refused = call(
            &api,
            &lead,
            "agent_message",
            json!({"to": private, "text": "Hello"}),
        )
        .await?;
        let unknown = call(
            &api,
            &lead,
            "agent_message",
            json!({"to": id("missing"), "text": "Hello"}),
        )
        .await?;
        anyhow::ensure!(
            refused.replace(private.as_str(), "") == unknown.replace(id("missing").as_str(), ""),
            "a private session must look like none: {refused} / {unknown}"
        );
        let refused = call(&api, &lead, "agent_read", json!({"session_id": private})).await?;
        anyhow::ensure!(!refused.contains("child completed 3"), "{refused}");

        // Without reach, there is only the own tree.
        for (tool, arguments) in [
            ("agent_list", json!({"scope": "all"})),
            ("agent_read", json!({"session_id": shared_handle})),
            (
                "agent_message",
                json!({"to": shared_handle, "text": "Hello"}),
            ),
        ] {
            let refused = call(&api, &focused, tool, arguments).await?;
            anyhow::ensure!(
                !refused.contains("child completed 3") && !refused.contains("recorded"),
                "{tool}: {refused}"
            );
        }

        let list = call_json(&api, &lead, "universe_list", json!({"kind": "workspace"})).await?;
        let workspaces = ids(&list, "entries");
        let [handle] = workspaces.as_slice() else {
            anyhow::bail!("{list}")
        };
        anyhow::ensure!(handle.starts_with("@w"));
        for id in [handle, &given] {
            let read = call_json(
                &api,
                &lead,
                "universe_read",
                json!({"kind":"workspace","id":id}),
            )
            .await?;
            anyhow::ensure!(read["id"] == *handle, "{read}");
        }
        let wrong = call(&api, &lead, "agent_read", json!({"session_id": handle})).await?;
        anyhow::ensure!(wrong.contains("invalid session handle"), "{wrong}");
        let unknown = call(
            &api,
            &lead,
            "universe_read",
            json!({"kind":"workspace","id":"@w9223372036854775807"}),
        )
        .await?;
        anyhow::ensure!(unknown.contains("invalid workspace handle"), "{unknown}");
        let refused = call(
            &api,
            &lead,
            "universe_read",
            json!({"kind": "workspace", "id": hidden}),
        )
        .await?;
        anyhow::ensure!(
            serde_json::from_str::<Value>(&refused).is_err(),
            "{refused}"
        );
        let refused = call(&api, &lead, "universe_list", json!({"kind": "environment"})).await?;
        anyhow::ensure!(refused.contains("doesn't allow"), "{refused}");

        for session in [&lead, &shared, &private, &focused] {
            terminate_live_session(&client, session, "live test cleanup").await;
        }
        Ok(())
    })
    .await
}
