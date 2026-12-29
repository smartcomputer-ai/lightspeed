//! A fake model whose answers the test releases one by one.
use std::{sync::Arc, time::Duration};

use harness::{
    CoreAgentIoError, CoreAgentLlm, LlmGenerationRequest, LlmGenerationResult, SessionId,
};
use temporal_runtime::{
    pg_store_from_env,
    worker::{ActivityState, FakeLlm, FakeTools, WorkerActivities},
};
use temporalio_client::Client;
use tokio::sync::{mpsc, oneshot};

use crate::support::live::{live_universe_id, run_with_live_worker, terminate_live_session};

// Hold each generation after the worker has received its input. The test can
// now choose which side of a queue promotion a request reaches the gateway on.
type Generation = (LlmGenerationRequest, oneshot::Sender<()>);

struct GatedModel {
    model: FakeLlm,
    started: mpsc::UnboundedSender<Generation>,
}

#[async_trait::async_trait]
impl CoreAgentLlm for GatedModel {
    async fn generate(
        &self,
        request: LlmGenerationRequest,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let (release, wait) = oneshot::channel();
        if self.started.send((request.clone(), release)).is_ok() {
            let _ = wait.await;
        }
        self.model.generate(request).await
    }
}

pub struct Generations(mpsc::UnboundedReceiver<Generation>);

impl Generations {
    pub async fn next(&mut self, expected: &str) -> anyhow::Result<oneshot::Sender<()>> {
        Ok(self.next_request(expected).await?.1)
    }

    pub async fn next_request(&mut self, expected: &str) -> anyhow::Result<Generation> {
        let (request, release) = tokio::time::timeout(Duration::from_secs(30), self.0.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("worker stopped before generation for {expected}"))?;
        assert_eq!(api_projection::api_run_id(request.run_id), expected);
        Ok((request, release))
    }
}

/// `test` starts the session itself. Its workflow is terminated afterwards.
pub async fn with_gated_model(
    test: impl AsyncFnOnce(Client, String, &SessionId, &mut Generations) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let (started, generations) = mpsc::unbounded_channel();
    let model = Arc::new(GatedModel {
        model: FakeLlm::new(store.clone()).with_tool_rounds(0),
        started,
    });
    let tools = Arc::new(FakeTools::new(store.clone()));
    let activities = WorkerActivities::for_universe(
        live_universe_id()?,
        ActivityState::from_pg_store(store, model, tools),
    );
    run_with_live_worker(activities, move |client, queue, session_id| async move {
        let result = test(
            client.clone(),
            queue,
            &session_id,
            &mut Generations(generations),
        )
        .await;
        terminate_live_session(&client, &session_id, "gated model test complete").await;
        result
    })
    .await
}
