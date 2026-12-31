//! Commands that outlive the call that started them, on a registered daemon and with
//! the workers of a runtime. Only the model is scripted.
//!
//! ```bash
//! source scripts/dev/env.sh
//! cargo test -p temporal-runtime --test commands_live -- --ignored --test-threads=1
//! ```
#![cfg(unix)]

#[path = "support/scripted.rs"]
mod scripted;
mod support;

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use api::{AgentApiService, DeploymentApiService as _, SessionEventKindView as Event};
use harness::SessionId;
use scripted::{
    Killable, Machine, SETTLE, Say, Script, WorkersSetup, call, registered_machine, start_workers,
};
use serde_json::{Value, json};
use support::live::{
    LIVE_TEST_LOCK, bounded_live_test, local_request_context_for, openai_live_model,
    remove_universe_rows, require_storage_live_env, seed_agent_default, start_text_run,
    wait_for_terminal_run_with_timeout, wait_until,
};
use temporal_runtime::{
    DeploymentStores, GatewayAuthMode, UniverseRuntime,
    environments::gateway::EnvironmentGatewayClientConfig,
    gateway::{
        DEFAULT_MAX_REQUEST_BODY_BYTES, GatewayAgentApi, GatewayDeploymentApi, GatewayRoutes,
        GatewayState, gateway_router, request_context::with_request_context,
    },
};
use temporal_workflow::{AgentSessionWorkflow, TemporalConnectionConfig, connect_temporal};
use temporalio_client::{Client, WorkflowTerminateOptions};
use uuid::Uuid;

const BUDGET: Duration = Duration::from_secs(180);
const RUN_BUDGET: Duration = Duration::from_secs(90);

fn is_alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

async fn wait_for_end(pid: i32) -> anyhow::Result<()> {
    wait_until("the process to end", SETTLE, async || Ok(!is_alive(pid))).await
}

/// A session with one machine, its model scripted.
struct Stack {
    api: Arc<GatewayAgentApi>,
    client: Client,
    universe: Uuid,
    session: SessionId,
    script: Arc<Script>,
    machine: Machine,
    setup: WorkersSetup,
    workers: Mutex<Option<Killable>>,
}

impl Stack {
    async fn start_session(&self, tools: Value) -> anyhow::Result<()> {
        self.api
            .start_session(api::SessionStartParams {
                session_id: Some(self.session.to_string()),
                config: Some(serde_json::from_value(
                    json!({"environmentUse": {"access": "exec"}, "tools": tools}),
                )?),
                environment: Some(serde_json::from_value(json!({
                    "environmentId": self.machine.environment_id,
                    "directory": self.machine.root,
                }))?),
                ..Default::default()
            })
            .await?;
        Ok(())
    }

    async fn run(&self, text: &str) -> anyhow::Result<api::RunView> {
        let run = start_text_run(&self.api, &self.session, text).await?;
        self.completed(&run.id).await
    }

    async fn completed(&self, run_id: &str) -> anyhow::Result<api::RunView> {
        let run = wait_for_terminal_run_with_timeout(&self.api, &self.session, run_id, RUN_BUDGET)
            .await?;
        anyhow::ensure!(run.status == api::RunStatus::Completed, "{run:#?}");
        Ok(run)
    }

    async fn events(&self) -> anyhow::Result<Vec<Event>> {
        let page = self
            .api
            .read_session_events(api::SessionEventsReadParams {
                session_id: self.session.to_string(),
                direction: Default::default(),
                before: None,
                after: None,
                limit: Some(500),
                wait_ms: None,
            })
            .await?;
        anyhow::ensure!(page.complete, "more events than one page holds");
        Ok(page.events.into_iter().map(|event| event.kind).collect())
    }

    async fn wait_for_event(
        &self,
        what: &str,
        matches: impl Fn(&Event) -> bool,
    ) -> anyhow::Result<()> {
        wait_until(what, SETTLE, async || {
            Ok(self.events().await?.iter().any(&matches))
        })
        .await
    }

    async fn run_count(&self) -> anyhow::Result<usize> {
        Ok(support::live::read_session_view(&self.api, &self.session)
            .await?
            .runs
            .len())
    }

    async fn close_session(&self) -> anyhow::Result<()> {
        self.api
            .close_session(api::SessionCloseParams {
                session_id: self.session.to_string(),
                force: true,
            })
            .await?;
        Ok(())
    }

    async fn terminate_workflow(&self) -> anyhow::Result<()> {
        let id = temporal_workflow::compose_workflow_id(self.universe, &self.session);
        self.client
            .get_workflow_handle::<AgentSessionWorkflow>(id)
            .terminate(
                WorkflowTerminateOptions::builder()
                    .reason("commands live test")
                    .build(),
            )
            .await?;
        Ok(())
    }

    async fn restart_session(&self) -> anyhow::Result<()> {
        let restarted = self
            .api
            .restart_session(api::SessionRestartParams {
                session_id: self.session.to_string(),
            })
            .await?;
        anyhow::ensure!(restarted.restarted, "the session was still running");
        Ok(())
    }
}

fn summaries(events: &[Event]) -> Vec<(&str, &str)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::PromiseResolved {
                promise_id,
                summary: Some(summary),
                ..
            }
            | Event::PromiseFailed {
                promise_id,
                summary: Some(summary),
                ..
            } => Some((promise_id.as_str(), summary.as_str())),
            _ => None,
        })
        .collect()
}

fn output(run: &api::RunView) -> &str {
    run.output_text.as_deref().unwrap_or_default()
}

/// Run `check` against a universe of its own, which is removed afterwards.
async fn scenario<F, Fut>(check: F) -> anyhow::Result<()>
where
    F: FnOnce(Arc<Stack>) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let universe = Uuid::new_v4();
    let queue = format!("commands-live-{}", universe.simple());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let base_url = format!("http://{address}");
    let runtime = Arc::new(UniverseRuntime::new(
        client.clone(),
        queue.clone(),
        Some(base_url.clone()),
        DeploymentStores::from_env().await?,
    )?);
    with_request_context(
        local_request_context_for(api::AccessScope::Deployment).await?,
        GatewayDeploymentApi::new(runtime.clone()).create_universe(
            api::DeploymentUniverseCreateParams {
                vaults: Vec::new(),
                handle: None,
                universe_id: universe.to_string(),
                metadata: Default::default(),
                protected: false,
                expires_at_ms: None,
            },
        ),
    )
    .await?;
    let gateway = EnvironmentGatewayClientConfig::new(
        &base_url,
        runtime.environment_gateway().deployment_token(),
    );
    let gateway_state = Arc::new(GatewayState::multi(
        GatewayAuthMode::Single {
            universe_id: universe,
        },
        runtime.clone(),
        base_url,
    ));
    let gateway_task = tokio::spawn(async move {
        axum::serve(
            listener,
            gateway_router(
                gateway_state,
                DEFAULT_MAX_REQUEST_BODY_BYTES,
                GatewayRoutes::ALL,
            ),
        )
        .await
    });

    let directory = tempfile::tempdir()?;
    let store = runtime.state_for(universe).await?.store.clone();
    let caller = local_request_context_for(api::AccessScope::Universe {
        universe_id: universe,
    })
    .await?;
    let result = with_request_context(
        caller,
        bounded_live_test(
            "commands_live",
            BUDGET,
            Box::pin(async {
                seed_agent_default(&store, &openai_live_model()).await?;
                let api = Arc::new(
                    GatewayAgentApi::builder(client.clone(), store.clone())
                        .with_task_queue(queue.clone())
                        .with_code_task_queue(format!("{queue}-code"))
                        .with_environment_gateway(gateway.clone())
                        .build(),
                );
                let connect_url = format!(
                    "ws://{address}{}",
                    environment_protocol::routes::CONNECT_PATH
                );
                let machine = registered_machine(&api, directory.path(), connect_url).await?;
                let script = Arc::new(Script::default());
                let setup = WorkersSetup {
                    universe,
                    queue: queue.clone(),
                    code_queue: format!("{queue}-code"),
                    gateway,
                    script: script.clone(),
                    stop: Arc::default(),
                };
                let workers = start_workers(setup.clone()).await?;
                let stack = Arc::new(Stack {
                    api,
                    client: client.clone(),
                    universe,
                    session: SessionId::new(format!("session_{}", universe.simple())),
                    script,
                    machine,
                    setup,
                    workers: Mutex::new(Some(workers)),
                });
                let result = check(stack.clone()).await;
                let _ = stack.close_session().await;
                stack.machine.crash();
                drop(stack.workers.lock().unwrap().take());
                // A script that went another way explains most other failures.
                match (stack.script.finish(), result) {
                    (Err(script), Err(error)) => Err(error.context(script)),
                    (script, result) => script.and(result),
                }
            }),
        ),
    )
    .await;
    gateway_task.abort();
    runtime.evict(universe).await;
    remove_universe_rows(&store, universe).await?;
    result
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_command_that_outlives_its_call_is_awaited() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!({})).await?;
        stack
            .script
            .then(|_| {
                call(
                    "exec_command",
                    json!({"cmd": "sleep 2; echo built; exit 3", "yield_time_ms": 250}),
                )
            })
            .then(|shown| call("await", json!({"promises": [shown.promise()]})))
            .then(|shown| {
                let result = shown.last_result();
                assert!(result.contains("built"), "{result}");
                assert!(result.contains("exited with code 3"), "{result}");
                Say::Answer("the build failed")
            });

        let run = stack.run("build it").await?;

        assert_eq!(output(&run), "the build failed");
        assert_eq!(stack.script.model_calls(), 3, "waiting costs no model call");
        let events = stack.events().await?;
        let commands = events
            .iter()
            .filter_map(|event| match event {
                Event::PromiseCreated {
                    source: api::PromiseSourceKind::Command,
                    command,
                    ..
                } => command.as_deref(),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(commands, ["sleep 2; echo built; exit 3"]);
        assert_eq!(summaries(&events)[0].1, "finished with exit code 3");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn an_await_returns_with_the_first_command_and_the_run_stops_the_other() -> anyhow::Result<()>
{
    scenario(|stack| async move {
        stack.start_session(json!({})).await?;
        stack
            .script
            .then(|_| {
                Say::Calls(vec![
                    (
                        "exec_command",
                        json!({"cmd": "echo $$ > slow; exec sleep 300", "yield_time_ms": 0}),
                    ),
                    (
                        "exec_command",
                        json!({"cmd": "sleep 1; echo quick one", "yield_time_ms": 0}),
                    ),
                ])
            })
            .then(|shown| {
                call(
                    "await",
                    json!({"promises": shown.promises(2), "mode": "any"}),
                )
            })
            .then(|shown| {
                let result = shown.last_result();
                assert!(result.contains("quick one"), "{result}");
                Say::Answer("the quick one is done")
            })
            .then(|shown| {
                let question = shown.last_user();
                assert!(question.contains("still running"), "{question}");
                assert!(question.contains("echo $$ > slow"), "{question}");
                assert!(!question.contains("quick one"), "{question}");
                Say::Answer("nothing else")
            })
            .then(|shown| {
                let stopped = shown
                    .0
                    .iter()
                    .find(|(kind, text)| *kind == "user" && text.starts_with("[Stopped"))
                    .map(|(_, text)| text.clone())
                    .expect("the next run is told what was stopped");
                assert!(stopped.contains("echo $$ > slow"), "{stopped}");
                Say::Answer("understood")
            });

        let run = stack.run("start both").await?;

        assert_eq!(
            output(&run),
            "the quick one is done",
            "not the reply after it"
        );
        wait_for_end(stack.machine.process("slow").await?).await?;
        stack.run("and now?").await?;
        let events = stack.events().await?;
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::RunRunningCommandsRaised { .. }))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::PromiseCancelled { .. }))
                .count(),
            1
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_server_detached_without_notice_runs_on_until_the_session_closes() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!({})).await?;
        let server = |name: &str| {
            (
                "exec_command",
                json!({"cmd": format!("echo $$ > {name}; exec sleep 300"), "yield_time_ms": 0}),
            )
        };
        let both = vec![server("first"), server("second")];
        let servers = Arc::new(Mutex::new(Vec::new()));
        let started = servers.clone();
        stack
            .script
            .then(move |_| Say::Calls(both))
            .then(move |shown| {
                *started.lock().unwrap() = shown.promises(2);
                Say::Answer("both servers are running")
            })
            .then(move |shown| {
                let question = shown.last_user();
                assert!(question.contains("notify: false"), "{question}");
                let promises = servers.lock().unwrap().clone();
                call("detach", json!({"promises": promises, "notify": false}))
            });

        let run = stack.run("start two servers").await?;

        assert_eq!(output(&run), "both servers are running");
        assert_eq!(
            stack.script.model_calls(),
            3,
            "nothing is left to say after the decision"
        );
        let first = stack.machine.process("first").await?;
        let second = stack.machine.process("second").await?;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(
            is_alive(first) && is_alive(second),
            "the run did not stop them"
        );

        // One of them crashes at night.
        std::process::Command::new("kill")
            .arg(first.to_string())
            .status()?;
        wait_for_end(first).await?;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(stack.run_count().await?, 1, "nobody asked to hear about it");

        stack.close_session().await?;
        wait_for_end(second).await
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_detached_command_starts_a_run_with_its_result() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!({})).await?;
        stack
            .script
            .then(|_| {
                call(
                    "exec_command",
                    json!({"cmd": "sleep 3; echo the report", "yield_time_ms": 0}),
                )
            })
            .then(|shown| call("detach", json!({"promises": [shown.promise()]})))
            .then(|_| Say::Answer("I will report"))
            .then(|shown| {
                assert!(shown.mentions("Detached command `sleep 3; echo the report`") == 1);
                assert!(shown.last_user().contains("the report"), "{shown:?}");
                assert!(
                    shown.last_user().contains("exited with code 0"),
                    "{shown:?}"
                );
                Say::Answer("reported")
            });

        let run = stack.run("report later").await?;

        assert_eq!(
            output(&run),
            "I will report",
            "a detached command is no question"
        );
        wait_until("the follow-up run", SETTLE, async || {
            Ok(stack.run_count().await? == 2)
        })
        .await?;
        assert_eq!(output(&stack.completed("run_2").await?), "reported");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_command_that_finishes_meanwhile_is_noted_once() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!({})).await?;
        let promise = Arc::new(Mutex::new(String::new()));
        let started = promise.clone();
        stack
            .script
            .then(|_| {
                call(
                    "exec_command",
                    json!({"cmd": "sleep 1; echo checked", "yield_time_ms": 0}),
                )
            })
            .then(move |shown| {
                *started.lock().unwrap() = shown.promise();
                call(
                    "exec_command",
                    json!({"cmd": "sleep 4", "yield_time_ms": 20000}),
                )
            })
            .then(move |shown| {
                let note = shown.last_user();
                assert!(note.contains("`sleep 1; echo checked`"), "{note}");
                assert!(note.contains("finished with exit code 0"), "{note}");
                let promise = promise.lock().unwrap().clone();
                call("write_stdin", json!({"promise": promise}))
            })
            .then(|shown| {
                let result = shown.last_result();
                assert!(result.contains("checked"), "{result}");
                assert_eq!(shown.mentions("Await promise_"), 1, "{shown:?}");
                Say::Answer("all checked")
            });

        let run = stack.run("check it").await?;

        assert_eq!(output(&run), "all checked");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_worker_that_dies_during_a_command_does_not_start_it_again() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!({})).await?;
        stack
            .script
            .then(|_| {
                call(
                    "exec_command",
                    json!({
                        "cmd": "echo start >> starts; sleep 5; echo survived",
                        "yield_time_ms": 60000,
                    }),
                )
            })
            .then(|shown| {
                let result = shown.last_result();
                assert!(result.contains("survived"), "{result}");
                Say::Answer("it survived")
            });

        let run = start_text_run(&stack.api, &stack.session, "run it").await?;
        let starts = stack.machine.root.join("starts");
        wait_until(
            "the command to start",
            SETTLE,
            async || Ok(starts.is_file()),
        )
        .await?;
        let mut workers = stack.workers.lock().unwrap().take().expect("workers");
        workers.kill();
        let replacement = start_workers(stack.setup.clone()).await?;
        *stack.workers.lock().unwrap() = Some(replacement);

        let run = stack.completed(&run.id).await?;

        assert_eq!(output(&run), "it survived");
        assert_eq!(std::fs::read_to_string(starts)?, "start\n");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_worker_that_stops_hands_its_waits_over_at_once() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!({})).await?;
        stack
            .script
            .then(|_| {
                call(
                    "exec_command",
                    json!({
                        "cmd": "while [ ! -e go ]; do sleep 0.2; done; echo went",
                        "yield_time_ms": 0,
                    }),
                )
            })
            .then(|shown| call("await", json!({"promises": [shown.promise()]})))
            .then(|shown| {
                assert!(shown.last_result().contains("went"), "{shown:?}");
                Say::Answer("it went on")
            });
        let run = start_text_run(&stack.api, &stack.session, "start it").await?;
        stack
            .wait_for_event("the wait to begin", |event| {
                matches!(event, Event::ToolBatchParked { .. })
            })
            .await?;
        // The request to the machine follows the wait.
        tokio::time::sleep(Duration::from_secs(1)).await;

        let next = start_workers(WorkersSetup {
            stop: Arc::default(),
            ..stack.setup.clone()
        })
        .await?;
        let old = stack
            .workers
            .lock()
            .unwrap()
            .replace(next)
            .expect("workers");
        stack.setup.stop.notify_one();
        // A runtime that takes longer than ten seconds to stop reports a failure.
        wait_until(
            "the old workers to stop",
            Duration::from_secs(8),
            async || Ok(old.has_ended()),
        )
        .await?;

        std::fs::write(stack.machine.root.join("go"), b"")?;
        let released = std::time::Instant::now();
        assert_eq!(output(&stack.completed(&run.id).await?), "it went on");
        assert!(
            released.elapsed() < Duration::from_secs(10),
            "the new workers were already waiting"
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_restart_of_the_daemon_fails_the_promise_and_leaves_nothing_running() -> anyhow::Result<()>
{
    scenario(|stack| async move {
        stack.start_session(json!({})).await?;
        stack
            .script
            .then(|_| {
                call(
                    "exec_command",
                    json!({"cmd": "echo $$ > server; exec sleep 300", "yield_time_ms": 0}),
                )
            })
            .then(|shown| call("await", json!({"promises": [shown.promise()]})))
            .then(|shown| {
                let result = shown.last_result();
                assert!(
                    result.contains("restarted while it was running"),
                    "{result}"
                );
                call("exec_command", json!({"cmd": "echo again"}))
            })
            .then(|shown| {
                assert!(shown.last_result().contains("again"), "{shown:?}");
                Say::Answer("the machine is back")
            });

        let run = start_text_run(&stack.api, &stack.session, "start it").await?;
        let server = stack.machine.process("server").await?;
        stack
            .wait_for_event("the wait to begin", |event| {
                matches!(event, Event::ToolBatchParked { .. })
            })
            .await?;
        stack.machine.crash();
        assert!(
            is_alive(server),
            "it outlives a daemon that is gone at once"
        );
        stack.machine.start()?;

        let run = stack.completed(&run.id).await?;

        assert_eq!(output(&run), "the machine is back");
        wait_for_end(server).await?;
        let events = stack.events().await?;
        assert!(
            summaries(&events)[0]
                .1
                .starts_with("ended without a result"),
            "{:?}",
            summaries(&events)
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_wait_for_a_command_goes_on_after_a_restart_of_the_session() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!({})).await?;
        stack
            .script
            // A restart asks for a run that has finished.
            .then(|_| Say::Answer("ready"))
            .then(|_| {
                call(
                    "exec_command",
                    json!({
                        "cmd": "while [ ! -e go ]; do sleep 0.2; done; echo went",
                        "yield_time_ms": 0,
                    }),
                )
            })
            .then(|shown| call("await", json!({"promises": [shown.promise()]})))
            .then(|shown| {
                assert!(shown.last_result().contains("went"), "{shown:?}");
                Say::Answer("it went on")
            });

        stack.run("hello").await?;
        let run = start_text_run(&stack.api, &stack.session, "start it").await?;
        stack
            .wait_for_event("the wait to begin", |event| {
                matches!(event, Event::ToolBatchParked { .. })
            })
            .await?;
        stack.terminate_workflow().await?;
        stack.restart_session().await?;
        std::fs::write(stack.machine.root.join("go"), b"")?;

        assert_eq!(output(&stack.completed(&run.id).await?), "it went on");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_run_that_a_restart_ends_takes_its_commands_along_but_not_the_detached_ones()
-> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!({})).await?;
        stack
            .script
            .then(|_| Say::Answer("ready"))
            .then(|_| {
                Say::Calls(vec![
                    (
                        "exec_command",
                        json!({"cmd": "echo $$ > owned; exec sleep 300", "yield_time_ms": 0}),
                    ),
                    (
                        "exec_command",
                        json!({
                            "cmd": "while [ ! -e go ]; do sleep 0.2; done; echo went",
                            "yield_time_ms": 0,
                        }),
                    ),
                ])
            })
            .then(|shown| call("detach", json!({"promises": [shown.promises(2)[1]]})))
            .then(|_| {
                call(
                    "exec_command",
                    json!({"cmd": "echo $$ > waited; exec sleep 300", "yield_time_ms": 120000}),
                )
            })
            .then(|shown| {
                assert!(shown.last_user().contains("went"), "{shown:?}");
                Say::Answer("it went on")
            });

        stack.run("hello").await?;
        let run = start_text_run(&stack.api, &stack.session, "start them").await?;
        let owned = stack.machine.process("owned").await?;
        let waited = stack.machine.process("waited").await?;
        stack.terminate_workflow().await?;
        stack.restart_session().await?;

        let failed =
            wait_for_terminal_run_with_timeout(&stack.api, &stack.session, &run.id, RUN_BUDGET)
                .await?;
        assert_eq!(failed.status, api::RunStatus::Failed);
        wait_for_end(owned).await?;
        wait_for_end(waited).await?;

        std::fs::write(stack.machine.root.join("go"), b"")?;
        wait_until("the follow-up run", SETTLE, async || {
            Ok(stack.run_count().await? == 3)
        })
        .await?;
        assert_eq!(output(&stack.completed("run_3").await?), "it went on");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn closing_a_session_without_a_workflow_stops_its_commands() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!({})).await?;
        stack
            .script
            .then(|_| {
                call(
                    "exec_command",
                    json!({"cmd": "echo $$ > server; exec sleep 300", "yield_time_ms": 0}),
                )
            })
            .then(|shown| {
                call(
                    "detach",
                    json!({"promises": [shown.promise()], "notify": false}),
                )
            })
            .then(|_| Say::Answer("it runs"));
        stack.run("start a server").await?;
        let server = stack.machine.process("server").await?;

        stack.terminate_workflow().await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(is_alive(server), "nobody stopped it yet");
        stack.close_session().await?;

        wait_for_end(server).await
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_script_awaits_its_commands_and_hands_over_the_one_that_outlives_it() -> anyhow::Result<()>
{
    scenario(|stack| async move {
        stack
            .start_session(json!({"codeMode": {"timeoutMs": 60000}}))
            .await?;
        stack
            .script
            .then(|_| {
                call(
                    "code_execute",
                    json!({"code": r#"
                        const start = (cmd) => tools.exec_command({ cmd, yield_time_ms: 0 });
                        const started = await Promise.all(
                            ["one", "two", "three"].map((name) => start(`sleep 1; echo ${name}`)));
                        const waited = await tools.await({
                            promises: started.map((each) => each.promise), mode: "all" });
                        const longer = await start("sleep 6; echo longer");
                        return {
                            statuses: started.map((each) => each.status),
                            outputs: waited.results.map((each) => each.output.stdout),
                            promise: longer.promise,
                        };
                    "#}),
                )
            })
            .then(|shown| {
                let result: Value = serde_json::from_str(shown.last_result()).expect("a report");
                let value = &result["return_value"];
                assert_eq!(value["statuses"], json!(["running", "running", "running"]));
                assert_eq!(value["outputs"], json!(["one\n", "two\n", "three\n"]));
                call("await", json!({"promises": [value["promise"]]}))
            })
            .then(|shown| {
                assert!(shown.last_result().contains("longer"), "{shown:?}");
                Say::Answer("all four are done")
            });

        let run = stack.run("run them").await?;

        assert_eq!(output(&run), "all four are done");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_script_that_is_a_file_on_the_machine_runs() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!({"codeMode": {}})).await?;
        let path = format!("{}/count.js", stack.machine.root.display());
        let write = format!("echo 'return args.n + 1;' > '{path}'");
        stack
            .script
            .then(move |_| call("exec_command", json!({"cmd": write})))
            .then(move |_| call("file_reference", json!({"path": path})))
            .then(|shown| {
                let file = scripted::shown_reference(shown.last_result());
                call("code_execute", json!({"ref": file, "args": {"n": 41}}))
            })
            .then(|shown| {
                let result: Value = serde_json::from_str(shown.last_result()).expect("a report");
                assert_eq!(result["return_value"], 42, "{result}");
                Say::Answer("42")
            });
        let run = stack.run("count").await?;
        assert_eq!(output(&run), "42");
        Ok(())
    })
    .await
}

/// A call that is given up has no result, and so no promise: nothing but its name is
/// left of the command it started.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_command_ends_with_its_run_also_before_its_call_returned() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!({})).await?;
        stack.script.then(|_| {
            call(
                "exec_command",
                // It returns before the worker hears that the call was cancelled.
                json!({"cmd": "echo $$ > server; exec sleep 300", "yield_time_ms": 3000}),
            )
        });
        let run = start_text_run(&stack.api, &stack.session, "start a server").await?;
        let server = stack.machine.process("server").await?;

        stack
            .api
            .cancel_run(api::RunCancelParams {
                session_id: stack.session.to_string(),
                run_id: run.id.clone(),
            })
            .await?;

        wait_for_end(server).await?;
        let run =
            wait_for_terminal_run_with_timeout(&stack.api, &stack.session, &run.id, RUN_BUDGET)
                .await?;
        assert_eq!(run.status, api::RunStatus::Cancelled);
        assert!(summaries(&stack.events().await?).is_empty(), "no promise");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_command_that_its_script_did_not_wait_for_ends_with_the_script() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack
            .start_session(json!({"codeMode": {"timeoutMs": 60000}}))
            .await?;
        stack
            .script
            .then(|_| {
                call(
                    "code_execute",
                    json!({"code": r#"
                        tools.exec_command({
                            cmd: "echo $$ > left; exec sleep 300", yield_time_ms: 5000 });
                        await tools.exec_command({
                            cmd: "while [ ! -s left ]; do sleep 0.1; done" });
                        return "did not wait";
                    "#}),
                )
            })
            .then(|_| Say::Answer("done"));

        let run = stack.run("run it").await?;

        assert_eq!(output(&run), "done");
        wait_for_end(stack.machine.process("left").await?).await
    })
    .await
}
