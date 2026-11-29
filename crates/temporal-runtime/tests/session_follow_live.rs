//! A scripted Responses server parks mid-message while two separate HTTP
//! connections follow the same real Temporal-run session.
#[path = "support/follow.rs"]
mod follow;
mod support;
use follow::snapshot;

use std::{convert::Infallible, sync::Arc, time::Duration};

use anyhow::Context;
use api::AgentApiService;
use axum::{
    Json, Router,
    response::{Sse, sse::Event},
    routing::post,
};
use futures_util::{StreamExt, stream};
use harness::{ProviderApiKind, storage::SessionDraftStore};
use llm_clients::openai::responses as oai;
use llm_runtime::{LlmAdapterRegistry, LlmRuntime, OpenAiResponsesLlmAdapter};
use serde_json::{Value, json};
use support::live::*;
use temporal_runtime::{
    gateway::{GatewayAgentApi, GatewayRoutes, GatewayState, gateway_router},
    pg_store_from_env,
    worker::{ActivityState, FakeTools, WorkerActivities},
};
use tokio::{net::TcpListener, sync::Notify};

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL and Temporal; provider is a local HTTP fixture"]
async fn native_draft_survives_follow_reconnect_and_commits_once() -> anyhow::Result<()> {
    let _guard = LIVE_TEST_LOCK.lock().await;
    require_storage_live_env()?;
    let store = pg_store_from_env().await?;
    let finish = Arc::new(Notify::new());
    let release = finish.clone();
    let provider = TcpListener::bind("127.0.0.1:0").await?;
    let mut config = oai::Config::new("local-fixture");
    config.base_url = format!("http://{}/v1", provider.local_addr()?);
    let router = Router::new().route(
        "/v1/responses",
        post(move |Json(request): Json<Value>| {
            let release = release.clone();
            async move {
                assert_eq!(request["stream"], true);
                let update =
                    |frame: Value| Ok::<_, Infallible>(Event::default().data(frame.to_string()));
                let fragments = ["H", "é", "llo"].map(|delta| {
                    update(json!({
                        "type":"response.output_text.delta","item_id":"msg","delta":delta
                    }))
                });
                Sse::new(stream::iter(fragments).chain(stream::once(async move {
                    release.notified().await;
                    update(json!({"type":"response.completed","response":{
                        "id":"resp","status":"completed","output":[{
                            "id":"msg","type":"message","role":"assistant",
                            "content":[{"type":"output_text","text":"Héllo world"}]
                        }]
                    }}))
                })))
            }
        }),
    );
    let model_server = tokio::spawn(async move { axum::serve(provider, router).await });
    let adapter =
        OpenAiResponsesLlmAdapter::new(Arc::new(oai::Client::new(config)?), store.clone())
            .with_draft_store(store.clone());
    let registry = LlmAdapterRegistry::new()
        .with_generation_adapter(ProviderApiKind::OpenAiResponses, Arc::new(adapter));
    let activities = WorkerActivities::for_universe(
        live_universe_id()?,
        ActivityState::from_pg_store(
            store.clone(),
            Arc::new(LlmRuntime::new(registry)),
            Arc::new(FakeTools::new(store.clone())),
        ),
    );
    let result = run_with_live_worker(activities, move |client, queue, id| async move {
        let model = openai_live_model();
        seed_agent_default(&store, &model).await?;
        let gateway = Arc::new(
            GatewayAgentApi::builder(client, pg_store_from_env().await?)
                .with_task_queue(queue)
                .build(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!(
            "http://{}/api/v1/universes/{}/sessions/{}/follow",
            listener.local_addr()?,
            live_universe_id()?,
            id
        );
        let router = gateway_router(
            Arc::new(GatewayState::for_api(gateway.clone())),
            1024 * 1024,
            GatewayRoutes::ALL,
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        gateway
            .start_session(api::SessionStartParams {
                session_id: Some(id.to_string()),
                config: Some(
                    api::SessionConfig {
                        model: Some(api_projection::model_to_api(&model)),
                        ..Default::default()
                    }
                    .into(),
                ),
                ..Default::default()
            })
            .await?;
        let run = start_text_run(&gateway, &id, "Say hello").await?;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let snapshot = store.draft_snapshot(&id).await?;
                if snapshot.items.iter().any(|item| item.text == "Héllo") {
                    return anyhow::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("native draft was never published")??;
        let first = snapshot(&url, 0).await?;
        let second = snapshot(&url, first.head.seq).await?;
        assert_eq!(second, first);
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].text, "Héllo");
        finish.notify_one();
        let completed = wait_for_terminal_run(&gateway, &id, &run.id).await?;
        assert_eq!(final_assistant_text(&completed), Some("Héllo world"));
        assert_eq!(
            completed
                .entries
                .iter()
                .filter(|item| item.text.as_deref() == Some("Héllo world"))
                .count(),
            1
        );
        let final_snapshot = snapshot(&url, second.head.seq).await?;
        assert!(final_snapshot.items.is_empty());
        assert!(final_snapshot.head.seq > second.head.seq);
        gateway
            .close_session(api::SessionCloseParams {
                session_id: id.to_string(),
                force: false,
            })
            .await?;
        server.abort();
        Ok(())
    })
    .await;
    model_server.abort();
    result
}
