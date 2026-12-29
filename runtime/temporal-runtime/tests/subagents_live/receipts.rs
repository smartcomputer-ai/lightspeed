use super::*;
use temporal_runtime::subagents::SubagentChildRuntime;
use temporalio_client::WorkflowSignalOptions;

pub(super) fn call(sender: &SessionId, id: &str) -> harness::ToolInvocationCallRequest {
    harness::ToolInvocationCallRequest {
        session_id: sender.clone(),
        run_id: harness::RunId::new(1),
        turn_id: harness::TurnId::new(1),
        batch_id: harness::ToolBatchId::new(1),
        workspace_attachments: vec![],
        environment: None,
        environment_use: None,
        subagents_policy: None,
        code_mode_policy: None,
        promise_id_base: 0,
        call: harness::ToolInvocationRequest {
            call_id: ToolCallId::new(id),
            tool_id: Some(harness::ToolId::new(
                tools::agent_message::AGENT_MESSAGE_TOOL_ID,
            )),
            tool_name: ToolName::new("agent_message"),
            arguments_ref: harness::BlobRef::default(),
            builtin: None,
            workflow_tool: None,
            promise_control: None,
            remote_mcp: None,
            commands: Vec::new(),
        },
        sibling_tool_ids: vec![],
        execution: Default::default(),
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal and PostgreSQL"]
async fn concurrent_notes_and_lost_acknowledgements_land_once() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    require_storage_live_env()?;
    run_with_scripted_subagent_live_worker(|client, parent, api, _, sessions, model| async move {
        let profile = create_child_profile(&api).await?;
        let run = start_subagent_parent(
            &api,
            &parent,
            &model,
            &profile,
            2,
            &format!("AGENT_RUN {profile} 2"),
        )
        .await?;
        let result = wait_for_terminal_run(&api, &parent, &run).await?;
        assert_eq!(result.status, api::RunStatus::Completed);
        let children = wait_for_reusable_children(&sessions, &parent, 2).await?;
        let child = &children[0].session_id;
        let sibling = &children[1].session_id;
        let runtime = AgentApiSubagentRuntime::new(api.clone());
        let first = call(child, "note-1");
        let second = call(child, "note-2");
        let deliver = |call, text| runtime.send_message(call, "parent", text);
        let (one, retry, two) = tokio::try_join!(
            deliver(&first, "One"),
            deliver(&first, "One"),
            deliver(&second, "Two")
        )?;
        for receipt in [one, retry, two] {
            assert_eq!(receipt.session_id, parent.to_string());
            assert_eq!(
                receipt.delivery,
                tools::agent_message::AgentMessageDelivery::NextModelStep
            );
        }
        let peer_call = call(child, "peer-note");
        assert_eq!(
            runtime
                .send_message(&peer_call, sibling.as_str(), "Check the index")
                .await?
                .session_id,
            sibling.to_string()
        );
        let peer_state = api
            .read_session(SessionReadParams {
                session_id: sibling.to_string(),
                run_limit: None,
            })
            .await?
            .session;
        assert_eq!(peer_state.runs.len(), 1);
        assert!(
            peer_state
                .active_context
                .entries
                .iter()
                .any(|e| e.text.as_deref().is_some_and(
                    |text| text.contains(child.as_str()) && text.ends_with("Check the index")
                ))
        );
        assert_eq!(
            deliver(&first, "Changed").await.unwrap_err().kind,
            api::AgentApiErrorKind::Conflict
        );

        let read_parent = || {
            api.read_session(SessionReadParams {
                session_id: parent.to_string(),
                run_limit: None,
            })
        };
        let before = read_parent().await?.session;
        let notes: Vec<_> = before
            .active_context
            .entries
            .iter()
            .filter(|entry| {
                entry
                    .key
                    .as_deref()
                    .is_some_and(|key| key.starts_with("runtime.agent_message."))
            })
            .collect();
        assert_eq!(notes.len(), 2);
        let key = notes
            .iter()
            .find(|entry| {
                entry
                    .text
                    .as_deref()
                    .is_some_and(|text| text.ends_with("\nOne"))
            })
            .expect("first note")
            .key
            .clone()
            .unwrap();
        assert_eq!(before.runs.len(), 1);
        // Drop the active entry with the trusted workflow command. A timeout
        // after commit must stay acknowledged even after the active note is gone.
        live_workflow_handle(&client, &parent)?
            .signal(
                AgentSessionWorkflow::submit_admissions,
                vec![temporal_workflow::AgentAdmission {
                    command: harness::CoreAgentCommand::RemoveContext {
                        expected_revision: None,
                        key: harness::ContextEntryKey::new(&key),
                    },
                    correlation_token: None,
                }],
                WorkflowSignalOptions::default(),
            )
            .await?;
        wait_until(
            "note to leave active context",
            Duration::from_secs(20),
            async || {
                Ok(!read_parent()
                    .await?
                    .session
                    .active_context
                    .entries
                    .iter()
                    .any(|e| e.key.as_ref() == Some(&key)))
            },
        )
        .await?;
        let after = sessions.head(&parent).await?;
        assert_eq!(deliver(&first, "One").await?.session_id, parent.to_string());
        assert_eq!(
            deliver(&first, "Changed").await.unwrap_err().kind,
            api::AgentApiErrorKind::Conflict
        );
        assert_eq!(
            sessions.head(&parent).await?,
            after,
            "a retry recreated a removed message"
        );
        // Upward delivery uses the parent alias. Self-addresses and ungranted children are rejected.
        for (call, to) in [
            (&first, parent.as_str()),
            (&first, child.as_str()),
            (&call(&parent, "root-note"), "parent"),
            (&call(&parent, "ungranted"), child.as_str()),
        ] {
            assert_eq!(
                runtime
                    .send_message(call, to, "Denied")
                    .await
                    .unwrap_err()
                    .kind,
                api::AgentApiErrorKind::Rejected
            );
        }
        api.put_session_config(api::SessionConfigPutParams {
            session_id: parent.to_string(),
            profile: None,
            config: Some(AgentConfig {
                model: Some(model_to_api(&model).into()),
                ..Default::default()
            }),
            environment: None,
            expected_config_revision: None,
        })
        .await?;
        // A change counts from the next run.
        let run = support::live::start_text_run(&api, &parent, "CHILD_TASK 9").await?;
        wait_for_terminal_run(&api, &parent, &run.id).await?;
        let mut stale_grant = call(&parent, "old-grant");
        stale_grant.subagents_policy = Some(harness::SubagentsConfig {
            agents: vec![profile.to_string()],
            ..Default::default()
        });
        for (call, to) in [
            (&stale_grant, child.as_str()),
            (&call(child, "revoked"), "parent"),
            (&call(child, "revoked-peer"), sibling.as_str()),
        ] {
            assert_eq!(
                runtime
                    .send_message(call, to, "Denied")
                    .await
                    .unwrap_err()
                    .kind,
                api::AgentApiErrorKind::Rejected
            );
        }
        assert_eq!(
            deliver(&first, "One").await?.session_id,
            parent.to_string(),
            "retry of a committed note only acknowledges the receipt"
        );
        cleanup_subagent_test(
            &client,
            &api,
            profile,
            &[parent, child.clone(), sibling.clone()],
        )
        .await;
        Ok(())
    })
    .await
}
