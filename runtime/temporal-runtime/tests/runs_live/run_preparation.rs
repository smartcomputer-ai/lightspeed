//! What a run needs is looked up when it starts, not when it is submitted.
use harness::{LlmGenerationRequest, event_kind};

use super::queued_steering::with_gated_model;
use super::*;

const PREPARE_RUN: &str = temporal_workflow::ACTIVITY_PREPARE_RUN;
const APPEND: &str = temporal_workflow::ACTIVITY_APPEND_EVENTS;
const GENERATE: &str = temporal_workflow::ACTIVITY_LLM_GENERATE;

async fn put_server(
    api: &GatewayAgentApi,
    server_id: &str,
    status: api::McpServerStatus,
) -> anyhow::Result<()> {
    api.put_mcp_server(api::McpServerPutParams {
        server: api::McpServerInput {
            server_id: server_id.to_owned(),
            display_name: None,
            server_url: "https://mcp.example.test/mcp".to_owned(),
            default_server_label: server_id.to_owned(),
            description: None,
            allowed_tools: None,
            execution: api::RemoteMcpExecution::Provider,
            exposure: api::RemoteMcpExposure::Inject,
            approval: api::RemoteMcpApprovalPolicy::Never,
            defer_loading: None,
            allow_private_network: false,
            auth_policy: api::McpServerAuthPolicy::None,
            credential: None,
            headers: Default::default(),
            status,
        },
        expected_revision: None,
    })
    .await?;
    Ok(())
}

fn has_server(request: &LlmGenerationRequest, server_id: &str) -> bool {
    request.request.tools.iter().any(|tool| {
        matches!(&tool.kind, harness::ToolKind::RemoteMcp(server) if server.server_id == server_id)
    })
}

/// The kinds of a session's events, each with the transaction that stored it.
async fn stored_events(session: &SessionId) -> anyhow::Result<Vec<(String, String)>> {
    let store = pg_store_from_env().await?;
    Ok(sqlx::query_as(
        "SELECT event_kind, xmin::text FROM session_events
         WHERE universe_id = $1 AND session_id = $2 ORDER BY seq",
    )
    .bind(store.config().universe_id)
    .bind(session.as_str())
    .fetch_all(store.pool())
    .await?)
}

/// The activities that a session has scheduled, in order.
async fn scheduled(session: &SessionId) -> anyhow::Result<Vec<String>> {
    let client = temporal_workflow::connect_temporal(
        &temporal_workflow::TemporalConnectionConfig::from_env()?,
    )
    .await?;
    let events = live_workflow_handle(&client, session)?
        .fetch_history(Default::default())
        .into_events()
        .await?;
    Ok(events
        .into_iter()
        .filter_map(|event| match event.attributes? {
            temporalio_common::protos::temporal::api::history::v1::history_event::Attributes::ActivityTaskScheduledEventAttributes(activity) => {
                Some(activity.activity_type?.name)
            }
            _ => None,
        })
        .collect())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_a_queued_run_sees_what_changed_while_it_waited() -> anyhow::Result<()> {
    with_gated_model(async |api, session, generations| {
        let server_id = format!("queued-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        put_server(api, &server_id, api::McpServerStatus::Active).await?;
        api.put_session_config(api::SessionConfigPutParams {
            session_id: session.as_str().to_owned(),
            profile: None,
            config: Some(api::AgentConfig {
                mcp_servers: vec![server_id.clone()],
                ..config_with_model(&support::live::openai_live_model())
            }),
            environment: None,
            expected_config_revision: Some(1),
        })
        .await?;
        let before = scheduled(session).await?.len();

        let first = start_text_run(api, session, "first").await?;
        let (request, finish) = generations.next_request(&first.id).await?;
        assert!(has_server(&request, &server_id));
        // An idle session looks everything up in one step, between storing that the run
        // was accepted and started, and storing the start of its first turn.
        assert_eq!(
            scheduled(session).await?[before..],
            [APPEND, APPEND, PREPARE_RUN, APPEND, GENERATE]
        );

        let second = start_text_run(api, session, "second").await?;
        let third = start_text_run(api, session, "third").await?;
        assert_eq!(third.status, api::RunStatus::Queued);
        // Queueing looks nothing up.
        assert_eq!(
            scheduled(session).await?[before..]
                .iter()
                .filter(|name| *name == PREPARE_RUN)
                .count(),
            1
        );
        finish.send(()).unwrap();
        let (request, finish) = generations.next_request(&second.id).await?;
        assert!(has_server(&request, &server_id));

        put_server(api, &server_id, api::McpServerStatus::Disabled).await?;
        finish.send(()).unwrap();
        let (request, finish) = generations.next_request(&third.id).await?;
        assert!(!has_server(&request, &server_id));
        assert!(request.request.context.entries.iter().any(|entry| {
            entry.key.as_ref().map(|key| key.as_str())
                == Some(temporal_workflow::MCP_CATALOG_CONTEXT_KEY)
        }));
        finish.send(()).unwrap();
        for run in [&first, &second, &third] {
            let run = wait_for_terminal_run(api, session, &run.id).await?;
            assert_eq!(run.status, api::RunStatus::Completed);
        }

        // The removed tool, the notice about it, and the run's preparation are one append.
        let events = stored_events(session).await?;
        let (_, prepared) = events
            .iter()
            .rfind(|(kind, _)| kind == event_kind::RUN_PREPARED)
            .expect("the third run was prepared");
        let kinds = events
            .iter()
            .filter(|(_, transaction)| transaction == prepared)
            .map(|(kind, _)| kind.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            kinds[..4],
            [
                event_kind::TOOL_CONFIG_TOOLS_PATCHED,
                event_kind::CONTEXT_ENTRIES_APPLIED,
                event_kind::RUN_PREPARED,
                event_kind::CONTEXT_ENTRIES_APPLIED,
            ]
        );
        assert_eq!(kinds.last(), Some(&event_kind::TURN_GENERATION_REQUESTED));
        Ok(())
    })
    .await
}
