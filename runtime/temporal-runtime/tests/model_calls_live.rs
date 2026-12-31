//! Direct model calls over local Temporal, PostgreSQL and object storage: through the tool,
//! from scripts and through the API. The model that runs the agent is scripted, and the
//! called ones answer from a small provider server. Two tests use real providers.

#[path = "support/code_media.rs"]
mod code_media;
#[path = "support/scripted.rs"]
mod scripted;
mod support;

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use api::{AgentApiErrorKind, AgentApiService, DeploymentApiService, VaultApiService as _};
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use harness::{BlobRef, SessionId, storage::BlobStore};
use scripted::{Killable, SETTLE, Say, Script, WorkersSetup, call, start_workers};
use serde_json::{Value, json};
use store_pg::PgStore;
use support::live::{
    LIVE_TEST_LOCK, SessionsWorkers, bounded_live_test, config_with_model, final_assistant_text,
    local_request_context_for, openai_live_model, provider_put_from_env, remove_universe_rows,
    require_storage_live_env, seed_agent_default, start_text_run, upload_snapshot,
    wait_for_terminal_run_with_timeout, wait_until,
};
use temporal_runtime::{
    DeploymentStores, UniverseRuntime,
    environments::gateway::EnvironmentGatewayClientConfig,
    gateway::{
        GatewayAgentApi, GatewayDeploymentApi, GatewayRoutes, GatewayState, gateway_router,
        request_context::with_request_context,
    },
    worker::{CodeWorkerActivities, WorkerActivities, code_worker, worker_runtime},
};
use temporal_workflow::{TemporalConnectionConfig, connect_temporal};
use uuid::Uuid;

const BUDGET: Duration = Duration::from_secs(180);
const RUN_BUDGET: Duration = Duration::from_secs(120);

/// A provider whose models behave as their names say.
#[derive(Default)]
struct Provider {
    /// Path and body of every request, in the order they came.
    requests: Mutex<Vec<(String, Value)>>,
    /// Requests that were dropped before their answer.
    abandoned: Mutex<usize>,
    /// Lets the model `slow` answer.
    release: tokio::sync::Notify,
}

impl Provider {
    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn last(&self) -> (String, Value) {
        self.requests.lock().unwrap().last().cloned().unwrap()
    }

    async fn start(self: &Arc<Self>) -> anyhow::Result<(String, tokio::task::AbortHandle)> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/v1", listener.local_addr()?);
        let router = Router::new()
            .route("/v1/models", get(list_models))
            .route("/v1/{*path}", post(answer))
            .with_state(self.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        Ok((url, server.abort_handle()))
    }
}

async fn list_models() -> Json<Value> {
    let models = [
        "writer", "refuser", "cutter", "slow", "flaky", "broken", "router", "painter", "listener",
    ];
    Json(json!({
        "object": "list",
        "data": models.map(|id| json!({ "id": id, "object": "model", "created": 1, "owned_by": "lab" })),
    }))
}

struct Pending<'a>(&'a Provider, bool);
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if !self.1 {
            *self.0.abandoned.lock().unwrap() += 1;
        }
    }
}

async fn answer(
    State(provider): State<Arc<Provider>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().trim_start_matches("/v1/").to_owned();
    let multipart = headers["content-type"]
        .to_str()
        .is_ok_and(|kind| kind.starts_with("multipart/"));
    let body = if multipart {
        json!({ "model": "painter", "multipart": String::from_utf8_lossy(&body) })
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    let model = body["model"].as_str().unwrap().to_owned();
    let same_model = {
        let mut requests = provider.requests.lock().unwrap();
        requests.push((path.clone(), body.clone()));
        requests
            .iter()
            .filter(|(_, body)| body["model"] == json!(model))
            .count()
    };
    let error = |status: StatusCode| {
        let body = json!({ "error": { "message": "try later", "type": "server_error" } });
        (status, [("retry-after", "1")], Json(body)).into_response()
    };
    match (path.as_str(), model.as_str()) {
        ("responses", "broken") => error(StatusCode::SERVICE_UNAVAILABLE),
        ("responses", "flaky") if same_model == 1 => error(StatusCode::SERVICE_UNAVAILABLE),
        ("responses", "slow") => {
            let mut pending = Pending(&provider, false);
            provider.release.notified().await;
            pending.1 = true;
            written("finally", "completed").into_response()
        }
        ("responses", "refuser") => {
            let mut response = written("", "completed").0;
            response["output"][0]["content"] =
                json!([{ "type": "refusal", "refusal": "I won't do that" }]);
            Json(response).into_response()
        }
        ("responses", "cutter") => {
            let mut response = written("The first half", "incomplete").0;
            response["incomplete_details"] = json!({ "reason": "max_output_tokens" });
            Json(response).into_response()
        }
        ("responses", _) if body["text"]["format"]["type"] == "json_schema" => {
            // The schema wants a number, and one of these is none.
            let text = body.to_string();
            let total = if text.contains("Lie") {
                "\"many\""
            } else {
                "3"
            };
            written(&format!("{{\"total\":{total}}}"), "completed").into_response()
        }
        ("responses", _) => written("It is red", "completed").into_response(),
        ("decisions", _) => {
            let answers = body["questions"].as_array().unwrap().iter().map(|question| {
                let name = &question["name"];
                match question["type"].as_str().unwrap() {
                    "predicate" => json!({ "type": "predicate", "name": name, "probability": 0.75 }),
                    "choice" => {
                        let value = &question["choices"][0]["value"];
                        json!({ "type": "choice", "name": name, "choice": value, "confidence": 1,
                            "probabilities": [{ "value": value, "probability": 1.0 }] })
                    }
                    _ => json!({ "type": "refusal", "name": name }),
                }
            });
            let answers: Vec<_> = answers.collect();
            Json(json!({ "id": "decision", "object": "decision", "model": model, "answers": answers, "usage": { "input_tokens": 7 } })).into_response()
        }
        ("images/generations" | "images/edits", _) => {
            let image = BASE64.encode(code_media::png(path.ends_with("edits")));
            Json(json!({ "created": 1, "output_format": "png", "data": [{ "b64_json": image }], "usage": { "total_tokens": 9 } })).into_response()
        }
        ("audio/transcriptions", _) if body["multipart"].as_str().unwrap().contains("deaf") => {
            let body = json!({ "error": { "message": "no such format", "type": "invalid_request_error" } });
            (StatusCode::BAD_REQUEST, Json(body)).into_response()
        }
        ("audio/transcriptions", _) => {
            Json(json!({ "text": " Hello there ", "usage": { "type": "duration", "seconds": 1 } }))
                .into_response()
        }
        other => panic!("unexpected request: {other:?}"),
    }
}

fn written(text: &str, status: &str) -> Json<Value> {
    Json(json!({
        "id": "resp_1", "object": "response", "created_at": 1, "status": status, "model": "writer",
        "output": [{ "type": "message", "id": "msg_1", "role": "assistant", "status": status,
            "content": [{ "type": "output_text", "text": text, "annotations": [] }] }],
        "usage": { "input_tokens": 5, "output_tokens": 2, "total_tokens": 7 },
    }))
}

const WRITER: &str = "lab/openai:responses/writer";
const ROUTER: &str = "lab/openai:decisions/router";
const PAINTER: &str = "lab/openai:images/painter";
const LISTENER: &str = "lab/openai:audio-transcriptions/listener";

struct Stack {
    api: Arc<GatewayAgentApi>,
    store: Arc<PgStore>,
    provider: Arc<Provider>,
    script: Arc<Script>,
    session: SessionId,
    setup: WorkersSetup,
    workers: Mutex<Option<Killable>>,
}

impl Stack {
    async fn start_session(&self, models: Value) -> anyhow::Result<()> {
        self.api
            .create_vfs_workspace(api::VfsWorkspaceCreateParams {
                workspace_id: Some("files".to_owned()),
                snapshot_ref: Some(
                    upload_snapshot(
                        self.api.as_ref(),
                        vec![vfs::InlineFile {
                            path: vfs::VfsPath::parse("/screen.png")?,
                            bytes: code_media::png(false),
                            media_type: None,
                            executable: false,
                        }],
                    )
                    .await?
                    .snapshot_ref,
                ),
                display_name: None,
            })
            .await?;
        self.api
            .start_session(api::SessionStartParams {
                session_id: Some(self.session.to_string()),
                config: Some(serde_json::from_value(json!({
                    "models": models,
                    "tools": { "codeMode": {} },
                    "workspaces": { "attached": [{ "path": "/files", "workspaceId": "files", "access": "edit" }] },
                }))?),
                ..Default::default()
            })
            .await?;
        Ok(())
    }

    async fn run(&self) -> anyhow::Result<api::RunView> {
        let run = start_text_run(&self.api, &self.session, "go").await?;
        self.completed(&run.id).await
    }

    async fn completed(&self, run_id: &str) -> anyhow::Result<api::RunView> {
        let run = wait_for_terminal_run_with_timeout(&self.api, &self.session, run_id, RUN_BUDGET)
            .await?;
        anyhow::ensure!(run.status == api::RunStatus::Completed, "{run:#?}");
        Ok(run)
    }

    /// The result that the main model reads after one direct call.
    async fn direct(&self, arguments: Value) -> anyhow::Result<Value> {
        self.shown("model_call", arguments).await
    }

    /// What one script returns.
    async fn scripted(&self, code: &str) -> anyhow::Result<Value> {
        let report = self.shown("code_execute", json!({ "code": code })).await?;
        anyhow::ensure!(report["status"] == "succeeded", "{report}");
        Ok(report["return_value"].clone())
    }

    async fn shown(&self, tool: &'static str, arguments: Value) -> anyhow::Result<Value> {
        let seen = Arc::new(Mutex::new(Value::Null));
        let result = seen.clone();
        self.script
            .then(move |_| call(tool, arguments))
            .then(move |shown| {
                let text = shown.last_result();
                *result.lock().unwrap() =
                    serde_json::from_str(text).unwrap_or_else(|_| Value::from(text));
                Say::Answer("done")
            });
        self.run().await?;
        let seen = seen.lock().unwrap().clone();
        Ok(seen)
    }

    async fn call_api(&self, params: Value) -> Result<Value, api::AgentApiError> {
        let params: api::ModelCallParams = serde_json::from_value(params).unwrap();
        self.api
            .call_model(params)
            .await
            .map(|response| serde_json::to_value(response).unwrap())
    }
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
    let queue = format!("model-calls-live-{}", universe.simple());
    let runtime = Arc::new(UniverseRuntime::new(
        client.clone(),
        queue.clone(),
        None,
        DeploymentStores::from_env().await?,
    )?);
    let deployment = GatewayDeploymentApi::new(runtime.clone());
    with_request_context(
        local_request_context_for(api::AccessScope::Deployment).await?,
        deployment.create_universe(api::DeploymentUniverseCreateParams {
            vaults: Vec::new(),
            handle: None,
            universe_id: universe.to_string(),
            metadata: Default::default(),
            protected: false,
            expires_at_ms: None,
        }),
    )
    .await?;
    let store = runtime.state_for(universe).await?.store.clone();
    let provider = Arc::new(Provider::default());
    let (base_url, server) = provider.start().await?;
    let caller = local_request_context_for(api::AccessScope::Universe {
        universe_id: universe,
    })
    .await?;
    let result = with_request_context(
        caller,
        bounded_live_test(
            "model_calls_live",
            BUDGET,
            Box::pin(async {
                seed_agent_default(&store, &openai_live_model()).await?;
                let gateway = EnvironmentGatewayClientConfig::new("http://127.0.0.1:1", "none");
                let api = Arc::new(
                    GatewayAgentApi::builder(client.clone(), store.clone())
                        .with_task_queue(queue.clone())
                        .with_code_task_queue(format!("{queue}-code"))
                        .build(),
                );
                api.put_credential_provider(serde_json::from_value(json!({
                    "vault": universe,
                    "providerId": "model:lab",
                    "config": { "type": "modelEndpoint", "endpoint": {
                        "baseUrl": base_url,
                        "apiKinds": ["openai:responses", "openai:decisions", "openai:images", "openai:audio-transcriptions"],
                    } },
                }))?)
                .await?;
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
                    store: store.clone(),
                    provider: provider.clone(),
                    script,
                    session: SessionId::new(format!("session_{}", universe.simple())),
                    setup,
                    workers: Mutex::new(Some(workers)),
                });
                let result = check(stack.clone()).await;
                let _ = stack
                    .api
                    .close_session(api::SessionCloseParams {
                        session_id: stack.session.to_string(),
                        force: true,
                    })
                    .await;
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
    server.abort();
    runtime.evict(universe).await;
    remove_universe_rows(&store, universe).await?;
    result
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_call_gives_the_same_directly_and_in_a_script() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!("all")).await?;
        for arguments in [
            json!({ "model": WRITER, "operation": "generate", "input": { "content": "What color is it?" } }),
            json!({ "model": WRITER, "operation": "generate", "input": {
                "content": ["Three", { "json": { "a": 1 } }],
                "schema": { "type": "object", "properties": { "total": { "type": "integer" } }, "required": ["total"], "additionalProperties": false },
            } }),
            json!({ "model": ROUTER, "operation": "decide", "input": { "content": "It is down", "questions": {
                "down": { "type": "yes_no", "question": "Is it down?" },
                "team": { "type": "choice", "question": "Who?", "choices": { "support": null, "other": "Anything else" } },
                "urgency": { "type": "score", "question": "How urgent?", "levels": ["later", "now"] },
            } } }),
            json!({ "model": PAINTER, "operation": "image", "input": { "prompt": "A red square" } }),
        ] {
            let direct = stack.direct(arguments.clone()).await?;
            let scripted = stack
                .scripted(&format!("return await tools.model_call({arguments});"))
                .await?;
            assert_eq!(direct, scripted, "{arguments}");
            assert!(direct["usage"].is_object(), "{direct}");
            match arguments["operation"].as_str().unwrap() {
                "decide" => {
                    let answers = &direct["answers"];
                    assert_eq!(answers["down"], json!({ "probability": 0.75 }));
                    assert_eq!(answers["team"]["choice"], "other");
                    // One question that the model declines leaves the others valid.
                    assert_eq!(answers["urgency"], json!({ "refused": true }));
                }
                "image" => {
                    let image = &direct["images"][0];
                    let red = code_media::png(false);
                    assert_eq!(image["ref"], support::live::named(&red, "image-1.png"));
                    let blob = support::live::referenced(stack.store.as_ref(), &image["ref"]).await?;
                    assert_eq!(stack.store.read_bytes(&blob).await?, red);
                    assert_eq!((&image["width"], &image["height"]), (&json!(32), &json!(32)));
                    assert_eq!(image["media_type"], "image/png");
                }
                _ if arguments["input"]["schema"].is_object() => {
                    assert_eq!(direct["json"], json!({ "total": 3 }));
                }
                _ => assert_eq!(direct["text"], "It is red"),
            }
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn what_cannot_work_is_refused_before_a_provider_hears_of_it() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!([WRITER, PAINTER, "no model"])).await?;
        let text = stack.store.put_bytes(b"no image".to_vec()).await?;
        let sound = stack.store.put_bytes(b"OggS\0\x02".to_vec()).await?;
        for (arguments, part) in [
            (json!({ "model": ROUTER, "operation": "decide", "input": {} }), WRITER),
            (json!({ "model": "no model", "operation": "generate", "input": { "content": "x" } }), "no model ID"),
            (json!({ "model": WRITER, "operation": "image", "input": { "prompt": "x" } }), "generate"),
            (json!({ "model": WRITER, "operation": "generate", "input": { "contents": "x" } }), "contents"),
            (json!({ "model": WRITER, "operation": "generate", "input": { "content": "x" }, "options": { "warmth": 1 } }), "warmth"),
            (json!({ "model": PAINTER, "operation": "image", "input": { "prompt": "x", "images": [{ "ref": text }] } }), "no image"),
            (json!({ "model": WRITER, "operation": "generate", "input": { "content": [{ "ref": sound }] } }), "audio"),
            (json!({ "model": WRITER, "operation": "generate", "input": { "content": [{ "ref": "ref:0000000000000000" }] } }), "nothing is stored"),
        ] {
            let result = stack.direct(arguments.clone()).await?;
            assert_eq!(result["kind"], "invalid_request", "{arguments}: {result}");
            let message = result["message"].as_str().unwrap();
            assert!(message.contains(part), "{arguments}: {message}");
        }
        let kind = stack
            .scripted(&format!(
                "try {{ await tools.model_call({{ model: \"{ROUTER}\", operation: \"decide\", input: {{}} }}); }} catch (error) {{ return [error.kind, error.value.kind, error.message]; }}"
            ))
            .await?;
        assert_eq!((&kind[0], &kind[1]), (&json!("invalid_request"), &json!("invalid_request")));
        assert!(kind[2].as_str().unwrap().contains(WRITER), "{kind}");
        assert_eq!(stack.provider.count(), 0);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn files_go_in_and_a_generated_image_is_stored_and_used_again() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!("all")).await?;
        let made = stack
            .scripted(&format!(
                r#"
                const screen = await tools.file_reference({{ path: "/files/screen.png" }});
                const {{ images: [image] }} = await tools.model_call({{ model: "{PAINTER}", operation: "image", input: {{ prompt: "Make it blue", images: [screen] }} }});
                await tools.write_file({{ path: "/files/blue.png", ref: image }});
                await tools.model_call({{ model: "{WRITER}", operation: "generate", input: {{ content: ["What is it?", screen, image] }} }});
                const written = await tools.file_reference({{ path: "/files/blue.png" }});
                return {{ image, written }};
                "#
            ))
            .await?;
        let requests = stack.provider.requests.lock().unwrap().clone();
        assert_eq!(requests[0].0, "images/edits");
        assert!(requests[0].1["multipart"].as_str().unwrap().contains("Make it blue"));
        let content = requests[1].1["input"].to_string();
        for blue in [false, true] {
            let image = BASE64.encode(code_media::png(blue));
            assert!(content.contains(&image), "blue: {blue}");
        }
        let (made, written) = (&made["image"], &made["written"]);
        // The same content, under the names that it has in the two places.
        let blue = code_media::png(true);
        assert_eq!(made["ref"], support::live::named(&blue, "image-1.png"));
        assert_eq!(written["ref"], support::live::named(&blue, "blue.png"));
        let reference = &made["ref"];
        let result = stack
            .direct(json!({ "model": WRITER, "operation": "generate", "input": { "content": [{ "ref": reference }] } }))
            .await?;
        assert_eq!(result["text"], "It is red");

        // The main model gets the reference of its image, and doesn't see it by itself.
        stack
            .script
            .then(|_| call("model_call", json!({ "model": PAINTER, "operation": "image", "input": { "prompt": "A red square" } })))
            .then(|shown| {
                assert_eq!(shown.mentions(" · image/png]"), 0, "{shown:?}");
                assert!(shown.mentions("/image-1.png") > 0, "{shown:?}");
                Say::Answer("done")
            });
        stack.run().await?;
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_script_runs_again_with_other_args_and_only_with_the_tools_of_its_session()
-> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!([PAINTER])).await?;
        let code = format!(
            r#"
            if (!args.prompts) throw new Error("args.prompts is missing");
            const made = await Promise.all(args.prompts.map((prompt) => tools.model_call({{
                model: "{PAINTER}", operation: "image", input: {{ prompt }} }})));
            return made.flatMap(({{ images }}) => images).length;
            "#
        );
        let run = |arguments: Value| stack.shown("code_execute", arguments);

        // Inline, then by the reference in the result, also when the run failed.
        let first = run(json!({ "code": code, "args": { "prompts": ["A cat"] } })).await?;
        assert_eq!(first["return_value"], 1, "{first}");
        let script = &first["script_ref"];
        assert_eq!(*script, support::live::named(code.as_bytes(), "script.js"));
        let failed = run(json!({ "ref": script })).await?;
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["error"]["message"], "args.prompts is missing");
        assert_eq!(failed["script_ref"], *script);
        let again =
            run(json!({ "ref": script, "args": { "prompts": ["A dog", "A fox"] } })).await?;
        assert_eq!(again["return_value"], 2, "{again}");
        let requests = stack.provider.requests.lock().unwrap().clone();
        let asked = requests.iter().map(|(_, body)| body["prompt"].clone());
        let mut asked: Vec<_> = asked
            .map(|prompt| prompt.as_str().unwrap().to_owned())
            .collect();
        asked.sort();
        assert_eq!(asked, ["A cat", "A dog", "A fox"]);

        // From a file. After an edit, the old reference still runs the old script.
        let write = |text: &str| {
            stack.shown(
                "write_file",
                json!({ "path": "/files/count.js", "content": text }),
            )
        };
        let refer = async || -> anyhow::Result<Value> {
            let shown = stack
                .shown("file_reference", json!({ "path": "/files/count.js" }))
                .await?;
            Ok(Value::from(scripted::shown_reference(
                shown.as_str().unwrap(),
            )))
        };
        write("return [1, args];").await?;
        let old = refer().await?;
        write("return [2, args];").await?;
        let new = refer().await?;
        for (reference, expected) in [
            (old.clone(), json!([1, null])),
            (new, json!([2, null])),
            (json!({ "ref": old }), json!([1, null])),
        ] {
            let result = run(json!({ "ref": reference, "args": null })).await?;
            assert_eq!(result["return_value"], expected, "{result}");
        }
        let stored = stack
            .shown(
                "blob_put",
                json!({ "text": "return args;", "name": "echo.js" }),
            )
            .await?;
        let result = run(json!({ "ref": stored["ref"] })).await?;
        assert_eq!(result["return_value"], json!({}), "{result}");

        // Refused before anything starts: the answer is an error and no report.
        for (arguments, part) in [
            (json!({}), "exactly one of code or ref"),
            (
                json!({ "code": "return 1;", "ref": script }),
                "exactly one of code or ref",
            ),
            (
                json!({ "ref": "ref:0000000000000000" }),
                "nothing is stored",
            ),
        ] {
            let refused = run(arguments).await?;
            assert!(refused.as_str().unwrap().contains(part), "{refused}");
        }

        // Another session has the reference, but not the tool.
        let other = SessionId::new(format!("{}-other", stack.session));
        stack
            .api
            .start_session(api::SessionStartParams {
                session_id: Some(other.to_string()),
                config: Some(serde_json::from_value(
                    json!({ "tools": { "codeMode": {} } }),
                )?),
                ..Default::default()
            })
            .await?;
        let arguments = json!({ "ref": script, "args": { "prompts": ["A bird"] } });
        stack
            .script
            .then(move |_| call("code_execute", arguments))
            .then(|shown| {
                let result: Value = serde_json::from_str(shown.last_result()).expect("a report");
                assert_eq!(result["status"], "failed", "{result}");
                assert!(
                    result["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("function")
                );
                Say::Answer("done")
            });
        let started = start_text_run(&stack.api, &other, "go").await?;
        let ended =
            wait_for_terminal_run_with_timeout(&stack.api, &other, &started.id, RUN_BUDGET).await?;
        assert_eq!(ended.status, api::RunStatus::Completed, "{ended:#?}");
        assert_eq!(stack.provider.count(), 3);
        stack
            .api
            .close_session(api::SessionCloseParams {
                session_id: other.to_string(),
                force: true,
            })
            .await?;
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn an_incomplete_answer_is_an_error_with_what_arrived() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!("all")).await?;
        let schema = json!({ "type": "object", "properties": { "total": { "type": "integer" } }, "required": ["total"], "additionalProperties": false });
        for (model, input, kind, text) in [
            ("refuser", json!({ "content": "x" }), "refused", None),
            ("cutter", json!({ "content": "x" }), "truncated", Some("The first half")),
            ("writer", json!({ "content": "Lie", "schema": schema }), "invalid_output", Some("{\"total\":\"many\"}")),
        ] {
            let arguments = json!({ "model": format!("lab/openai:responses/{model}"), "operation": "generate", "input": input });
            let direct = stack.direct(arguments.clone()).await?;
            assert_eq!(direct["kind"], kind, "{direct}");
            assert_eq!(direct["text"].as_str(), text, "{direct}");
            let scripted = stack
                .scripted(&format!(
                    "try {{ await tools.model_call({arguments}); }} catch (error) {{ return {{ kind: error.kind, value: error.value }}; }}"
                ))
                .await?;
            assert_eq!(scripted, json!({ "kind": kind, "value": direct }));
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_failure_that_passes_is_retried_and_one_that_stays_has_its_reason() -> anyhow::Result<()>
{
    scenario(|stack| async move {
        stack.start_session(json!("all")).await?;
        let ask = |model: &str| json!({ "model": format!("lab/openai:responses/{model}"), "operation": "generate", "input": { "content": "x" } });
        assert_eq!(stack.direct(ask("flaky")).await?["text"], "It is red");
        assert_eq!(stack.provider.count(), 2);
        let result = stack.direct(ask("broken")).await?;
        assert_eq!(result["kind"], "unavailable", "{result}");
        assert!(result["message"].as_str().unwrap().contains("try later"), "{result}");
        assert_eq!(stack.provider.count(), 5);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_worker_that_dies_during_a_call_leaves_one_result() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!("all")).await?;
        stack
            .script
            .then(|_| call("model_call", json!({ "model": "lab/openai:responses/slow", "operation": "generate", "input": { "content": "x" } })))
            .then(|shown| {
                assert_eq!(shown.mentions("finally"), 1, "{shown:?}");
                Say::Answer("done")
            });
        let run = start_text_run(&stack.api, &stack.session, "go").await?;
        wait_until("the request", SETTLE, async || Ok(stack.provider.count() == 1)).await?;
        let mut workers = stack.workers.lock().unwrap().take().expect("workers");
        workers.kill();
        *stack.workers.lock().unwrap() = Some(start_workers(stack.setup.clone()).await?);
        wait_until("the second request", RUN_BUDGET, async || {
            Ok(stack.provider.count() == 2)
        })
        .await?;
        stack.provider.release.notify_waiters();
        stack.completed(&run.id).await?;
        assert_eq!(stack.provider.count(), 2);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_cancelled_run_ends_the_requests_of_its_calls() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack.start_session(json!("all")).await?;
        let arguments = json!({ "model": "lab/openai:responses/slow", "operation": "generate", "input": { "content": "x" } });
        let code = format!("return await tools.model_call({arguments});");
        for (count, step) in [("model_call", arguments), ("code_execute", json!({ "code": code }))]
            .into_iter()
            .enumerate()
        {
            stack.script.then(move |_| call(step.0, step.1));
            let run = start_text_run(&stack.api, &stack.session, "go").await?;
            wait_until("the request", SETTLE, async || {
                Ok(stack.provider.count() == count + 1)
            })
            .await?;
            stack
                .api
                .cancel_run(api::RunCancelParams {
                    session_id: stack.session.to_string(),
                    run_id: run.id.clone(),
                })
                .await?;
            wait_until("the end of the request", SETTLE, async || {
                Ok(*stack.provider.abandoned.lock().unwrap() == count + 1)
            })
            .await?;
            let run =
                wait_for_terminal_run_with_timeout(&stack.api, &stack.session, &run.id, RUN_BUDGET)
                    .await?;
            assert_eq!(run.status, api::RunStatus::Cancelled);
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn the_api_has_every_operation_and_its_errors_can_be_told_apart() -> anyhow::Result<()> {
    scenario(|stack| async move {
        let route = |id: &str| {
            let parts: Vec<_> = id.splitn(3, '/').collect();
            json!({ "providerId": parts[0], "apiKind": parts[1], "model": parts[2] })
        };
        let photo = stack.store.put_bytes(code_media::png(false)).await?;
        let text = stack
            .call_api(json!({ "model": route(WRITER), "operation": "generate",
                "input": { "instructions": "Look", "content": [{ "text": "Which color?" }, { "blobRef": photo }] },
                "options": { "max_output_tokens": 50 } }))
            .await?;
        assert_eq!(text["text"], "It is red");
        assert_eq!(text["usage"]["total_tokens"], 7);
        let (_, sent) = stack.provider.last();
        assert_eq!(sent["max_output_tokens"], 50);
        assert!(sent.to_string().contains(&BASE64.encode(code_media::png(false))));

        let decided = stack
            .call_api(json!({ "model": route(ROUTER), "operation": "decide", "input": {
                "content": "It is down",
                "questions": { "down": { "type": "yesNo", "question": "Is it down?" } } } }))
            .await?;
        assert_eq!(decided["answers"], json!({ "down": { "probability": 0.75 } }));

        let made = stack
            .call_api(json!({ "model": route(PAINTER), "operation": "image", "input": { "prompt": "Blue", "images": [{ "blobRef": photo }] } }))
            .await?;
        let image = &made["images"][0];
        let blue = code_media::png(true);
        assert_eq!(image["bytes"], json!(blue.len()));
        assert_eq!((&image["mediaType"], &image["width"]), (&json!("image/png"), &json!(32)));
        let blob = BlobRef::parse(image["blobRef"].as_str().unwrap())?;
        assert_eq!(stack.store.read_bytes(&blob).await?, blue);

        // One second of silence.
        let mut sound = b"RIFF\x24\x3e\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\0\x3e\0\0".to_vec();
        sound.resize(44 + 16_000, 0);
        let sound = stack.store.put_bytes(sound).await?;
        let heard = stack
            .call_api(json!({ "model": route(LISTENER), "operation": "transcribe", "input": { "audio": { "blobRef": sound, "name": "voice.bin" }, "language": "en" } }))
            .await?;
        assert_eq!(heard, json!({ "text": "Hello there", "usage": { "type": "duration", "seconds": 1 } }));
        // The provider goes by the extension, so it says what the file is.
        let (_, sent) = stack.provider.last();
        assert!(sent["multipart"].as_str().unwrap().contains("filename=\"audio.wav\""));
        let unheard = stack
            .call_api(json!({ "model": route("lab/openai:audio-transcriptions/deaf"), "operation": "transcribe", "input": { "audio": { "blobRef": sound } } }))
            .await
            .unwrap_err();
        assert_eq!(unheard.kind, AgentApiErrorKind::InvalidRequest);
        assert!(unheard.message.contains("no such format"), "{unheard}");

        let ask = |model: &str| json!({ "model": route(&format!("lab/openai:responses/{model}")), "operation": "generate", "input": { "content": "x" } });
        let refused = stack.call_api(ask("refuser")).await.unwrap_err();
        assert_eq!(refused.kind, AgentApiErrorKind::ModelAnswerRefused);
        let cut = stack.call_api(ask("cutter")).await.unwrap_err();
        assert_eq!(cut.kind, AgentApiErrorKind::ModelAnswerTruncated);
        assert_eq!(cut.partial_text.as_deref(), Some("The first half"));
        let before = stack.provider.count();
        let broken = stack.call_api(ask("broken")).await.unwrap_err();
        assert_eq!(broken.kind, AgentApiErrorKind::ModelUnavailable);
        assert_eq!(stack.provider.count(), before + 3);
        let wrong = stack
            .call_api(json!({ "model": route(WRITER), "operation": "image", "input": { "prompt": "x" } }))
            .await
            .unwrap_err();
        assert_eq!(wrong.kind, AgentApiErrorKind::InvalidRequest);
        assert_eq!(stack.provider.count(), before + 3);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL, object storage and OPENAI_API_KEY; costs real money; run serially"]
async fn a_real_openai_agent_finds_a_decision_model_and_asks_it_about_an_image()
-> anyhow::Result<()> {
    real_agent(openai_live_model(), api::Selection::ALL).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL, object storage, OPENAI_API_KEY and ANTHROPIC_API_KEY; costs real money; run serially"]
async fn a_real_anthropic_agent_finds_a_decision_model_and_asks_it_about_an_image()
-> anyhow::Result<()> {
    let model = harness::ModelSelection {
        api_kind: harness::ProviderApiKind::AnthropicMessages,
        provider_id: "anthropic".to_owned(),
        model: "claude-opus-5-6".to_owned(),
    };
    let models = ["openai:images/gpt-image-2", "openai:decisions/gpt-6-luna"];
    let models = models.map(|model| format!("openai/{model}")).to_vec();
    real_agent(model, api::Selection::Listed(models)).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn an_agent_finds_the_models_that_it_may_ask() -> anyhow::Result<()> {
    scenario(|stack| async move {
        stack
            .start_session(json!([ROUTER, PAINTER, "lab/openai:decisions/gone"]))
            .await?;
        let found = stack
            .shown(
                "universe_list",
                json!({ "kind": "model", "operation": "decide" }),
            )
            .await?;
        let entries = found["entries"].as_array().unwrap();
        let entry = |id: &str| entries.iter().find(|entry| entry["id"] == id).unwrap();
        assert_eq!(entries.len(), 2, "{found}");
        entry(ROUTER);
        // One that its provider no longer has says so.
        assert!(
            entry("lab/openai:decisions/gone")["details"].is_string(),
            "{found}"
        );

        let read = stack
            .shown("universe_read", json!({ "kind": "model", "id": ROUTER }))
            .await?;
        assert_eq!(read["value"]["operation"], "decide");
        assert!(read["value"]["input"]["properties"]["questions"].is_object());
        assert_eq!(read["value"]["options"]["additionalProperties"], false);
        // The example works as it is.
        let answer = stack.direct(read["value"]["example"].clone()).await?;
        assert!(answer["answers"].is_object(), "{answer}");

        let refused = stack
            .shown("universe_read", json!({ "kind": "model", "id": WRITER }))
            .await?;
        assert!(
            refused.as_str().unwrap().contains("not on the list"),
            "{refused}"
        );
        let refused = stack
            .shown("universe_list", json!({ "kind": "model" }))
            .await?;
        assert!(refused.as_str().unwrap().contains("operation"), "{refused}");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_program_finds_models_reads_problems_and_ends_a_call_by_leaving() -> anyhow::Result<()> {
    scenario(|stack| async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let models = format!(
            "http://{}/api/v1/universes/{}/models",
            listener.local_addr()?,
            stack.setup.universe
        );
        let router = gateway_router(
            Arc::new(GatewayState::for_api(stack.api.clone())),
            1024 * 1024,
            GatewayRoutes::ALL,
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let http = reqwest::Client::new();

        let listed: Value = http
            .get(format!("{models}?operation=image"))
            .send()
            .await?
            .json()
            .await?;
        let listed = listed["models"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("no list: {listed}"))?;
        assert!(
            listed.iter().any(|model| model["model"] == "painter"),
            "{listed:?}"
        );
        assert!(
            listed.iter().all(|model| model["operation"] == "image"),
            "{listed:?}"
        );
        let read: Value = http
            .get(format!(
                "{models}/details?providerId=lab&apiKind=openai:images&model=painter"
            ))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(read["model"]["model"], "painter");
        assert!(
            read["optionsSchema"]["properties"]["size"].is_object(),
            "{read}"
        );

        let post = |model: &str| {
            http.post(format!("{models}/call")).json(&json!({
                "model": { "providerId": "lab", "apiKind": "openai:responses", "model": model },
                "operation": "generate",
                "input": { "content": "x" },
            }))
        };
        let answer = post("writer").send().await?;
        assert_eq!(answer.status(), 200);
        assert_eq!(answer.json::<Value>().await?["text"], "It is red");
        for (model, status, kind) in [
            ("cutter", 422, "modelAnswerTruncated"),
            ("refuser", 422, "modelAnswerRefused"),
            ("broken", 503, "modelUnavailable"),
        ] {
            let answer = post(model).send().await?;
            assert_eq!(answer.status(), status);
            let problem: Value = answer.json().await?;
            assert_eq!(problem["kind"], kind);
            if model == "cutter" {
                assert_eq!(problem["partialText"], "The first half");
            }
        }
        let wrong = http
            .post(format!("{models}/call"))
            .json(&json!({
                "model": { "providerId": "lab", "apiKind": "openai:responses", "model": "writer" },
                "operation": "generate",
                "input": { "content": "x" },
                "temperature": 1,
            }))
            .send()
            .await?;
        assert_eq!(wrong.status(), 400);
        assert!(wrong.text().await?.contains("temperature"));

        let left = tokio::time::timeout(Duration::from_secs(2), post("slow").send()).await;
        assert!(left.is_err(), "the model was too fast");
        wait_until("the end of the request", SETTLE, async || {
            Ok(*stack.provider.abandoned.lock().unwrap() == 1)
        })
        .await?;
        server.abort();
        Ok(())
    })
    .await
}

/// Everything is what a deployment runs. The prompt names no model and no arguments.
async fn real_agent(model: harness::ModelSelection, models: api::Selection) -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let universe = Uuid::new_v4();
    let queue = format!("model-calls-live-{}", universe.simple());
    let runtime = Arc::new(UniverseRuntime::new(
        client.clone(),
        queue.clone(),
        None,
        DeploymentStores::from_env().await?,
    )?);
    let code_queue = runtime.task_queues().code.clone();
    store_pg::create_universe(runtime.stores().pool(), universe).await?;
    let state = runtime.state_for(universe).await?;
    let worker_runtime = worker_runtime()?;
    let mut sessions = SessionsWorkers::new(
        &worker_runtime,
        client.clone(),
        queue.clone(),
        WorkerActivities::with_runtime(runtime.clone()),
    )?;
    let mut code = code_worker(
        &worker_runtime,
        client,
        code_queue,
        CodeWorkerActivities::with_runtime(runtime.clone(), 1)?,
    )?;
    let shutdowns = (sessions.shutdown_handle(), code.shutdown_handle());
    let caller = local_request_context_for(api::AccessScope::Universe {
        universe_id: universe,
    })
    .await?;
    let session = SessionId::new(format!("session_{}", universe.simple()));
    let body = with_request_context(
        caller,
        bounded_live_test(
            "real agent",
            BUDGET,
            Box::pin(async {
                let api = &state.api;
                for provider in ["openai", &model.provider_id] {
                    let vault = universe.to_string();
                    api.put_credential_provider(provider_put_from_env(&vault, provider)?)
                        .await?;
                }
                let snapshot = upload_snapshot(
                    api.as_ref(),
                    vec![vfs::InlineFile {
                        path: vfs::VfsPath::parse("/screen.png")?,
                        bytes: code_media::png(false),
                        media_type: None,
                        executable: false,
                    }],
                )
                .await?;
                api.create_vfs_workspace(api::VfsWorkspaceCreateParams {
                    workspace_id: Some("files".to_owned()),
                    snapshot_ref: Some(snapshot.snapshot_ref),
                    display_name: None,
                })
                .await?;
                let mut config = config_with_model(&model);
                config.models = models;
                config.tools.code_mode = Some(Default::default());
                config.workspaces = Some(serde_json::from_value(json!({
                    "attached": [{ "path": "/files", "workspaceId": "files", "access": "read" }],
                }))?);
                api.start_session(support::live::session_with(&session, config))
                    .await?;
                let run = start_text_run(
                api,
                &session,
                "The picture /files/screen.png has one color. Find a model that makes decisions, look up how to \
                 ask it, and let it choose between red, green and blue from a script. Don't open the picture \
                 yourself. Answer with COLOR=<the choice in capitals> and nothing else.",
            )
            .await?;
                let run =
                    wait_for_terminal_run_with_timeout(api, &session, &run.id, RUN_BUDGET).await?;
                let calls: Vec<_> = run
                    .tool_batches
                    .iter()
                    .flat_map(|batch| &batch.calls)
                    .map(|call| {
                        (
                            call.tool_name.as_str(),
                            &call.status,
                            call.arguments.as_deref(),
                            call.output.as_deref(),
                        )
                    })
                    .collect();
                let answer = final_assistant_text(&run).map(str::trim);
                anyhow::ensure!(answer == Some("COLOR=RED"), "{answer:?} after {calls:#?}");
                for tool in ["universe_list", "universe_read", "code_execute"] {
                    anyhow::ensure!(
                        calls.iter().any(|call| call.0 == tool),
                        "{tool} was not used"
                    );
                }
                anyhow::Ok(())
            }),
        ),
    );
    let body = async {
        let result = body.await;
        let _ = state
            .api
            .close_session(api::SessionCloseParams {
                session_id: session.to_string(),
                force: true,
            })
            .await;
        (shutdowns.0)();
        (shutdowns.1)();
        result
    };
    let (result, sessions, code) = tokio::join!(Box::pin(body), sessions.run(), code.run());
    runtime.evict(universe).await;
    remove_universe_rows(&state.store, universe).await?;
    sessions?;
    code?;
    result
}
