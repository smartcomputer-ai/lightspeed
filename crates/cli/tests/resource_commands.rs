//! Drive the real command tree against a stateful, isolated runtime fixture.
#[path = "../src/test_http.rs"]
mod test_http;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    process::{Command, Output},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

struct Runtime {
    endpoint: String,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    directory: tempfile::TempDir,
}
impl Runtime {
    fn start(mut handler: impl FnMut(&str, &Value) -> Value + Send + 'static) -> Self {
        Self::start_api(move |method, params| Ok(handler(method, params)))
    }
    fn start_api(
        mut handler: impl FnMut(&str, &Value) -> Result<Value, Value> + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("local fixture must bind");
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/api/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let worker = thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let (mut socket, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buf = [0; 8192];
                let request: Value = loop {
                    let count = socket.read(&mut buf).unwrap();
                    assert!(count > 0, "request ended before its body");
                    bytes.extend_from_slice(&buf[..count]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..end]);
                        let size: usize = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length: "))
                            .unwrap_or("0")
                            .parse()
                            .unwrap();
                        if bytes.len() >= end + 4 + size {
                            break test_http::decode(&headers, &bytes[end + 4..end + 4 + size]);
                        }
                    }
                };
                recorded.lock().unwrap().push(request.clone());
                let method = request["method"].as_str().unwrap();
                if method == api::METHOD_SESSION_READ {
                    let params: api::SessionReadParams =
                        serde_json::from_value(request["params"].clone()).unwrap();
                    assert_ne!(params.run_limit, Some(0), "runLimit must be positive");
                }
                let result = if method == "initialize" {
                    json!({"runtime":"runtime","contractRevision":"1","defaultUniverse":"00000000-0000-0000-0000-000000000001","serverInfo":{"name":"fixture","version":"test","gitSha":"test","envd":{"version":"test","gitSha":"test","protocolVersion":1,"targets":[]}}, "caller":{"single":false,"tokenName":"fixture"}})
                } else {
                    Value::Null
                };
                let outcome = if method == "initialize" {
                    Ok(result)
                } else {
                    handler(method, &request["params"])
                };
                let (status, response) = match outcome {
                    Ok(result) => (200, result),
                    Err(error) => {
                        let detail = error["message"].as_str().unwrap_or("fixture error");
                        let kind = error["kind"].as_str().unwrap_or("internal");
                        let status = if kind == "notFound" {
                            404
                        } else if kind == "conflict" {
                            409
                        } else {
                            400
                        };
                        (
                            status,
                            json!({"type":"about:blank","title":"Request failed","status":status,"detail":detail,"kind":kind}),
                        )
                    }
                };
                let response = response.to_string();
                write!(socket,"HTTP/1.1 {status} Response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",response.len()).unwrap();
            }
        });
        Self {
            endpoint,
            requests,
            stop,
            worker: Some(worker),
            directory: tempfile::tempdir().unwrap(),
        }
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_lightspeed"))
            .current_dir(self.directory.path())
            .args(args)
            .env(
                "LIGHTSPEED_CONFIG_DIR",
                self.directory.path().join("config"),
            )
            .env("LIGHTSPEED_API_URL", &self.endpoint)
            .env("LIGHTSPEED_API_TOKEN", "lsr_fixture")
            .env(
                "LIGHTSPEED_UNIVERSE",
                "00000000-0000-0000-0000-000000000001",
            )
            .output()
            .unwrap()
    }
    fn success(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.success(args)).expect("stdout must be one JSON document")
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let result = self.worker.take().unwrap().join();
        if !thread::panicking() {
            result.unwrap();
        }
    }
}
fn session(config: Value) -> Value {
    json!({"id":"s1","lifecycleStatus":"open","activity":"idle","retention":{"rootSessionId":"s1"},"lifecycleControlled":false,"configRevision":7,"contextRevision":0,"createdAtMs":1,"updatedAtMs":1,"access":{"visibility":"restricted"},"activeContext":{"revision":0},"config":config})
}

fn session_summary(id: &str) -> Value {
    json!({"id":id,"displayName":"Review changes","lifecycleStatus":"open","activity":"idle","retention":{"rootSessionId":id},"lifecycleControlled":false,"access":{"visibility":"restricted"},"createdAtMs":1,"updatedAtMs":1})
}

#[test]
fn environment_agent_catalog_supports_human_and_json_output() {
    let runtime = Runtime::start(|method, params| {
        assert_eq!(method, api::METHOD_ENVIRONMENTS_AGENTS_LIST);
        let agents = match params["environmentId"].as_str().unwrap() {
            "devbox" => json!([{"agentId":"codex","displayName":"Codex CLI","driver":"acp"}]),
            "empty" => json!([]),
            id => panic!("unexpected environment {id}"),
        };
        json!({"agents": agents})
    });
    let table = runtime.success(&["env", "agents", "devbox"]);
    for value in ["ID", "NAME", "DRIVER", "codex", "Codex CLI", "acp"] {
        assert!(table.contains(value), "{table}");
    }
    assert_eq!(
        runtime.json(&["env", "agents", "devbox", "--json"])["agents"][0]["agentId"],
        "codex"
    );
    assert!(
        runtime
            .success(&["env", "agents", "empty"])
            .contains("advertises no agents")
    );
}

#[test]
fn session_and_chat_launch_the_selected_agent_and_chat_projects_its_answer() {
    let mut answered = false;
    let runtime = Runtime::start(move |method, params| {
        let summary = json!({"id":"run_1","status":"completed","acceptedAtMs":1,"source":{"type":"input","preview":"hello"}});
        match method {
            "session/start" => {
                assert_eq!(
                    params["engine"],
                    json!({"type":"external","environmentId":"devbox","agentId":"codex","cwd":"/work"})
                );
                assert!(params.get("config").is_none() && params.get("profile").is_none());
                json!({"session":{"id":params["sessionId"],"lifecycleStatus":"open","activity":"idle","configRevision":0,"contextRevision":0}})
            }
            "session/read" => {
                let mut view = session(Value::Null);
                view["engine"] = json!("external");
                view["runs"] = if answered {
                    json!([summary])
                } else {
                    json!([])
                };
                json!({"session":view,"hasOlderRuns":false})
            }
            "session/events/read" => json!({"events":[],"complete":true}),
            "session/runs/start" => {
                assert!(params.get("config").is_none());
                assert_eq!(params["source"]["items"][0]["text"], "hello");
                answered = true;
                json!({"run":summary})
            }
            "session/runs/read" => {
                json!({"run":{"id":"run_1","status":"completed","source":{"type":"input","items":[{"type":"text","text":"hello"}]},"outputText":"agent reply","entries":[]}})
            }
            _ => panic!("unexpected {method}"),
        }
    });
    let target = ["--env", "devbox", "--agent", "codex", "--cwd", "/work"];
    let result =
        runtime.json(&[&["session", "start", "--id", "s1", "--json"][..], &target].concat());
    assert_eq!(result["session"]["id"], "s1");
    let turns = runtime.json(
        &[
            &["chat", "--session", "s1", "--json"][..],
            &target,
            &["hello"],
        ]
        .concat(),
    );
    assert_eq!(turns[0]["assistant"]["content"], "agent reply");
}

#[test]
fn explicit_external_selection_preserves_conflicts_and_rejects_incompatible_flags() {
    let runtime = Runtime::start_api(|method, _| {
        assert_eq!(
            method, "session/start",
            "an explicit engine conflict must not resume another session"
        );
        Err(json!({"kind":"conflict","message":"different agent"}))
    });
    let result = runtime.run(&[
        "chat",
        "--session",
        "s1",
        "--env",
        "devbox",
        "--agent",
        "codex",
        "--json",
    ]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("different agent"));
    for args in [
        vec!["session", "start", "--agent", "codex"],
        vec!["session", "start", "--env", "devbox"],
        vec!["session", "start", "--cwd", "/work"],
        vec![
            "session",
            "start",
            "--env",
            "devbox",
            "--agent",
            "codex",
            "--profile",
            "default",
        ],
        vec!["chat", "--env", "devbox", "--agent", "codex", "--resume"],
        vec!["chat", "--env", "devbox", "--agent", "codex", "--bare"],
        vec![
            "chat", "--env", "devbox", "--agent", "codex", "--effort", "high",
        ],
    ] {
        assert_eq!(runtime.run(&args).status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn session_delete_is_permanent_unless_soft_delete_is_requested() {
    for soft_delete in [false, true] {
        let runtime = Runtime::start(move |method, params| {
            assert_eq!(method, "session/delete");
            assert_eq!(params["sessionId"], "s1");
            assert_eq!(params["cascade"], true);
            assert_eq!(
                params
                    .get("softDelete")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                soft_delete
            );
            let mut summary = session_summary("s1");
            summary["lifecycleStatus"] = json!("closed");
            json!({"session": summary, "deletedSessionCount": 1})
        });
        let mut args = vec!["session", "delete", "s1", "--cascade"];
        if soft_delete {
            args.push("--soft-delete");
        }
        runtime.success(&args);
    }
}

#[test]
fn chat_list_requests_only_ten_uncontrolled_roots_and_shows_status_without_starting_chat() {
    let runtime = Runtime::start(|method, params| {
        assert_eq!(method, "session/list");
        assert_eq!(params["limit"], 10);
        assert_eq!(params["lifecycleControlled"], false);
        assert_eq!(params["subagent"], false);
        assert!(params.get("closed").is_none());
        assert!(params.get("cursor").is_none());
        let mut sessions: Vec<_> = (0..10)
            .map(|i| session_summary(&format!("chat-{i}")))
            .collect();
        sessions[0]["lifecycleStatus"] = json!("closed");
        sessions[1]["activity"] = json!("working");
        sessions[2]["activity"] = json!("waiting");
        json!({"sessions":sessions,"nextCursor":"more-sessions"})
    });
    let text = runtime.success(&["chat", "--list"]);
    for expected in [
        "SESSION",
        "STATUS",
        "ACTIVITY",
        "UPDATED",
        "closed",
        "working",
        "waiting",
        "Review changes",
        "chat-9",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    let rows = runtime.json(&["chat", "--list", "--json"]);
    assert_eq!(rows.as_array().unwrap().len(), 10);
    assert_eq!(rows[0]["id"], "chat-0");
    assert_eq!(rows[9]["id"], "chat-9");
}

#[test]
fn chat_resume_aliases_select_the_latest_open_uncontrolled_root_without_starting_a_session() {
    let runtime = Runtime::start(|method, params| match method {
        "session/list" => {
            assert_eq!(params["limit"], 1);
            assert_eq!(params["lifecycleControlled"], false);
            assert_eq!(params["subagent"], false);
            assert_eq!(params["closed"], false);
            json!({"sessions":[session_summary("s1")]})
        }
        "session/read" => {
            assert_eq!(params["sessionId"], "s1");
            json!({"session":session(json!({"model":{"providerId":"fixture","apiKind":"openai:responses","model":"fixture"}})),"hasOlderRuns":false})
        }
        "session/events/read" => {
            assert_eq!(params["sessionId"], "s1");
            json!({"events":[],"complete":true})
        }
        _ => panic!("resume must not create or mutate sessions: {method}"),
    });
    for flag in ["--resume", "--continue"] {
        assert_eq!(runtime.json(&["chat", flag, "--json"]), json!([]));
    }
}

#[test]
fn chat_resume_reports_empty_closed_or_deleted_sessions_without_creating_replacements() {
    for state in ["empty", "closed", "deleted"] {
        let runtime = Runtime::start_api(move |method, _| match method {
            "session/list" => Ok(
                json!({"sessions":if state == "empty" {vec![]} else {vec![session_summary("s1")]}}),
            ),
            "session/read" if state == "closed" => {
                let mut session = session(json!({}));
                session["lifecycleStatus"] = json!("closed");
                Ok(json!({"session":session,"hasOlderRuns":false}))
            }
            "session/read" if state == "deleted" => {
                Err(json!({"kind":"notFound","message":"session deleted"}))
            }
            _ => panic!("resume must not create a replacement: {method}"),
        });
        let output = runtime.run(&["chat", "--resume", "--json"]);
        assert!(!output.status.success());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            error.contains(match state {
                "empty" => "No resumable",
                "closed" => "closed before",
                _ => "session deleted",
            }),
            "{error}"
        );
        if state == "empty" {
            assert!(
                runtime
                    .success(&["chat", "--list"])
                    .contains("No chat sessions")
            );
            assert_eq!(runtime.json(&["chat", "--list", "--json"]), json!([]));
        }
    }
}

#[test]
fn session_read_accepts_a_name_and_renders_human_and_json_output() {
    let runtime = Runtime::start(|method, params| {
        assert_eq!(method, api::METHOD_SESSION_READ);
        assert_eq!(params["sessionId"], "test1");
        json!({"session":session(json!({})),"hasOlderRuns":false})
    });
    let output = runtime.success(&["session", "read", "test1"]);
    assert!(output.contains("s1"));
    assert!(output.contains("idle"));
    let output = runtime.json(&["session", "read", "test1", "--json"]);
    assert_eq!(output["id"], "s1");
    assert_eq!(output["lifecycleStatus"], "open");
}

#[test]
fn chat_upload_and_workspace_flags_preserve_other_attachments_and_plain_resume() {
    let original = json!({"path":"/existing","workspaceId":"existing","access":"read"});
    let state = Arc::new(Mutex::new(session(json!({
        "model":{"providerId":"fixture","apiKind":"openai:responses","model":"fixture"},
        "limits":{"maxTurns":7},
        "features":{"vfs":{"version":api::CURRENT_FEATURE_VERSION,"workspaces":[original]}}
    }))));
    let stored = state.clone();
    let runtime = Runtime::start_api(move |method, params| {
        Ok(match method {
            "session/start" => {
                return Err(json!({"kind":"conflict","message":"exists"}));
            }
            "session/read" => {
                json!({"session":stored.lock().unwrap().clone(),"hasOlderRuns":false})
            }
            "session/events/read" => json!({"events":[],"complete":true}),
            "session/config/put" => {
                assert_eq!(params["expectedConfigRevision"], 7);
                let mut current = stored.lock().unwrap();
                current["config"] = params["config"].clone();
                json!({"session":current.clone()})
            }
            "vfs/snapshots/commit" => json!({"snapshotRef":"sha256:fixture","files":0,"bytes":0}),
            "vfs/workspaces/create" => {
                assert_eq!(params["snapshotRef"], "sha256:fixture");
                json!({"workspace":{"workspaceId":"uploaded","headSnapshotRef":"sha256:fixture","files":0,"bytes":0,"revision":0,"createdAtMs":1,"updatedAtMs":1}})
            }
            _ => panic!("unexpected method: {method}"),
        })
    });
    let directory = tempfile::tempdir().unwrap();
    assert_eq!(
        runtime.json(&[
            "chat",
            "-s",
            "s1",
            "--json",
            "--upload",
            directory.path().to_str().unwrap()
        ]),
        json!([])
    );
    {
        let current = state.lock().unwrap();
        assert_eq!(current["config"]["limits"]["maxTurns"], 7);
        assert_eq!(
            current["config"]["features"]["vfs"]["workspaces"],
            json!([
                original,
                {"path":"/workspace","workspaceId":"uploaded","access":"edit"}
            ])
        );
    }
    runtime.json(&[
        "chat",
        "-s",
        "s1",
        "--json",
        "--workspace",
        "reused",
        "--workspace-path",
        "/workspace",
        "--workspace-access",
        "read",
    ]);
    let before_resume = state.lock().unwrap().clone();
    assert_eq!(
        before_resume["config"]["features"]["vfs"]["workspaces"],
        json!([
            original,
            {"path":"/workspace","workspaceId":"reused","access":"read"}
        ])
    );
    runtime.requests.lock().unwrap().clear();
    runtime.json(&["chat", "-s", "s1", "--json"]);
    assert_eq!(*state.lock().unwrap(), before_resume);
    assert!(
        !runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| matches!(
                request["method"].as_str(),
                Some("session/config/put" | "vfs/workspaces/create" | "vfs/snapshots/commit")
            ))
    );
}

/// The universe every fixture command addresses, whose own vault has its id.
const UNIVERSE: &str = "00000000-0000-0000-0000-000000000001";

fn provider(id: &str, kind: &str, config: Value) -> Value {
    json!({"providerId":id,"vault":UNIVERSE,"providerKind":kind,"config":config,"hasSecret":true,"bindable":true,"status":"active","createdAtMs":0,"updatedAtMs":0})
}
#[test]
fn github_commands_filter_providers_and_refuse_to_delete_model_connections() {
    let github = provider(
        "github",
        "gitHubApp",
        json!({"type":"githubApp","appId":"1","apiBaseUrl":"https://api.github.com"}),
    );
    let model = provider("model:openai", "modelApiKey", json!({"type":"modelApiKey"}));
    let runtime = Runtime::start(move |method, _| match method {
        "providers/list" => json!({"providers":[github,model]}),
        "providers/read" => json!({"provider":model}),
        _ => panic!("unexpected request: {method}"),
    });
    let listed = runtime.json(&["credentials", "github", "app", "list", "--json"]);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["providerId"], "github");
    assert!(
        !runtime
            .run(&["credential", "github", "app", "delete", "model:openai"])
            .status
            .success()
    );
    assert!(
        !runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "providers/delete")
    );
    assert_eq!(
        runtime.json(&["models", "providers", "list", "--json"])[0]["providerId"],
        "model:openai"
    );
}

#[test]
fn environment_provider_put_only_changes_availability_when_requested() {
    let runtime = Runtime::start(|method, params| {
        assert_eq!(method, "deployment/environment-providers/put");
        json!({"provider": {
            "providerId": params["providerId"],
            "controllerEndpoint": params["controllerEndpoint"],
            "hasCredential": false,
            "availableToAllUniverses": false,
            "createdAtMs": 1,
            "updatedAtMs": 2
        }})
    });
    let base = [
        "environment",
        "provider",
        "put",
        "incus",
        "--controller-endpoint",
        "wss://provider.example/control",
        "--json",
    ];
    for (flag, expected) in [
        (None, None),
        (Some("--selected-universes"), Some(json!(false))),
        (Some("--all-universes"), Some(json!(true))),
    ] {
        let mut args = base.to_vec();
        args.extend(flag);
        runtime.success(&args);
        let requests = runtime.requests.lock().unwrap();
        let params = &requests.last().unwrap()["params"];
        assert_eq!(params.get("availableToAllUniverses"), expected.as_ref());
    }
    let mut conflicting = base.to_vec();
    conflicting.extend(["--selected-universes", "--all-universes"]);
    assert!(!runtime.run(&conflicting).status.success());
}

#[test]
fn model_provider_put_sends_each_header_with_its_value_source() {
    let runtime = Runtime::start(|method, params| {
        assert_eq!(method, "providers/put");
        assert_eq!(params["providerId"], "model:router");
        assert_eq!(params["config"]["type"], "modelEndpoint");
        assert_eq!(
            params["config"]["endpoint"]["headers"],
            json!({
                "X-Api-Key": { "type": "credential", "credentialId": "gateway-key" },
                "X-Title": { "type": "literal", "value": "Lightspeed" },
            })
        );
        // The runtime answers with the names it stored.
        let stored = json!({
            "type": "modelEndpoint",
            "endpoint": {
                "baseUrl": "https://router.example/v1",
                "apiKinds": ["openai:completions"],
                "headers": {
                    "x-api-key": { "type": "credential", "credentialId": "gateway-key" },
                    "x-title": { "type": "literal", "value": "Lightspeed" },
                },
            },
        });
        let mut provider = provider("model:router", "modelEndpoint", stored);
        provider["hasSecret"] = json!(false);
        json!({"provider": provider, "created": true, "secretReplaced": false})
    });
    let put = runtime.json(&[
        "model",
        "provider",
        "put",
        "router",
        "--no-auth",
        "--base-url",
        "https://router.example/v1",
        "--api-kind",
        "openai:completions",
        "--header",
        "X-Title=Lightspeed",
        "--header-credential",
        "X-Api-Key=gateway-key",
        "--json",
    ]);
    assert_eq!(
        put["provider"]["config"]["endpoint"]["headers"]["x-api-key"],
        json!({ "type": "credential", "credentialId": "gateway-key" })
    );
}

#[test]
fn model_provider_put_keeps_the_key_unless_told_to_clear_it() {
    let runtime = Runtime::start(|method, params| {
        assert_eq!(method, "providers/put");
        assert_eq!(params["config"]["type"], "modelApiKey");
        let mut provider = provider("model:openai", "modelApiKey", json!({"type":"modelApiKey"}));
        provider["hasSecret"] = json!(params["clearSecret"] != json!(true));
        json!({"provider": provider, "created": false, "secretReplaced": params["clearSecret"] == json!(true)})
    });
    let sent = |args: &[&str]| {
        runtime.success(args);
        let requests = runtime.requests.lock().unwrap();
        requests.last().unwrap()["params"].clone()
    };

    // No key source: no secret is sent, so the stored key is kept.
    let params = sent(&["models", "provider", "put", "openai"]);
    assert_eq!(params["providerId"], "model:openai");
    assert!(params.get("secret").is_none(), "{params}");
    assert!(params.get("clearSecret").is_none(), "{params}");

    // --clear-secret removes it, and the output says the provider has
    // no key now.
    let output = runtime.success(&["models", "provider", "put", "openai", "--clear-secret"]);
    let params = runtime.requests.lock().unwrap().last().unwrap()["params"].clone();
    assert_eq!(params["clearSecret"], true);
    assert!(params.get("secret").is_none(), "{params}");
    assert!(
        output.contains("the stored API key was removed"),
        "{output}"
    );
    assert!(output.contains("No API key yet"), "{output}");

    // A key and its removal at once are refused before anything is sent.
    let before = runtime.requests.lock().unwrap().len();
    assert!(
        !runtime
            .run(&[
                "models",
                "provider",
                "put",
                "openai",
                "--clear-secret",
                "--api-key-env",
                "OPENAI_API_KEY",
            ])
            .status
            .success()
    );
    assert_eq!(runtime.requests.lock().unwrap().len(), before);
}

#[test]
fn sign_in_commands_point_to_the_platform_without_any_request() {
    let runtime = Runtime::start(|method, _| panic!("unexpected request {method}"));
    let mcp =
        "Sign-in happens in the Platform: open the MCP server in the web app and choose Connect.";
    let credential = "Sign-in happens in the Platform: open Credentials in the web app.";
    for (args, pointer) in [
        (vec!["mcp", "login", "crm"], mcp),
        (
            vec!["mcp", "login", "crm", "--scope", "read", "--json"],
            mcp,
        ),
        (
            vec!["credential", "login", "client1", "--no-wait", "--json"],
            credential,
        ),
        (
            vec![
                "credential",
                "login",
                "mcp:crm",
                "--vault",
                "research-shared",
            ],
            credential,
        ),
    ] {
        let output = runtime.run(&args);
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(pointer), "{args:?}: {error}");
    }
    // Not even the connection handshake was sent.
    assert!(runtime.requests.lock().unwrap().is_empty());
}

#[test]
fn empty_lists_have_useful_output() {
    let runtime = Runtime::start(|method, _| match method {
        "vfs/workspaces/list" => json!({"workspaces":[]}),
        "mcp/servers/list" => json!({"servers":[]}),
        "profiles/list" => json!({"profiles":[]}),
        _ => panic!("unexpected request: {method}"),
    });
    assert!(
        runtime
            .success(&["workspaces", "list"])
            .contains("No workspaces")
    );
    assert!(
        runtime
            .success(&["mcps", "list"])
            .contains("No MCP servers")
    );
    assert!(
        runtime
            .success(&["profiles", "list"])
            .contains("No profiles")
    );
}

#[test]
fn provisioning_and_template_commands_send_current_typed_requests() {
    let runtime = Runtime::start(|method, params| match method {
        "environments/templates/list" => {
            assert_eq!(params["providerId"], "incus");
            json!({"templates":[{"templateId":"linux-v1","providerId":"incus","displayName":"Linux","powerStates":["running","paused"],"publicIngress":false,"deprecated":false}]})
        }
        "environments/create" | "environments/external/create" => {
            let (source, state, status) = if method == "environments/create" {
                assert_eq!(params["templateId"], "linux-v1");
                assert_eq!(params["providerId"], "incus");
                assert_eq!(params["metadata"], json!({"project":"audit"}));
                (
                    json!({"type":"provisioned","providerId":"incus","templateId":"linux-v1"}),
                    "provisioning",
                    "provisioning",
                )
            } else {
                assert_eq!(params["endpoint"], "wss://env.example/ws");
                assert!(params.get("connection").is_none(), "{params}");
                (
                    json!({"type":"external","endpoint":params["endpoint"]}),
                    "open",
                    "ready",
                )
            };
            assert_eq!(params["requestId"], "retry-1");
            json!({"environment":{"environmentId":"env1","requestId":params["requestId"],"source":source,"state":state,"status":status,"stateChangedAtMs":0,"createdAtMs":0,"updatedAtMs":0}})
        }
        "environments/list" => {
            assert_eq!(params["includeClosed"], true);
            assert_eq!(params["after"], "env0");
            json!({"environments":[{"environmentId":"env1","source":{"type":"external","endpoint":"wss://env.example/ws"},"state":"closed","status":"closed","closeReason":"requested","stateChangedAtMs":0,"closedAtMs":0,"createdAtMs":0,"updatedAtMs":0}],"nextAfter":"env1"})
        }
        "environments/update" => {
            assert_eq!(params["environmentId"], "env1");
            assert_eq!(params["displayName"], "Build box");
            assert_eq!(params["metadata"], json!({"team":"platform"}));
            json!({"environment":{"environmentId":"env1","displayName":"Build box","metadata":{"team":"platform"},"source":{"type":"external","endpoint":"wss://env.example/ws"},"state":"open","status":"ready","stateChangedAtMs":0,"createdAtMs":0,"updatedAtMs":1}})
        }
        "deployment/environment-providers/list" => json!({"providers":[]}),
        "environments/providers/list" => json!({"providers":[]}),
        _ => panic!("unexpected request {method}"),
    });
    let templates = runtime.json(&[
        "environments",
        "templates",
        "list",
        "--provider",
        "incus",
        "--json",
    ]);
    assert_eq!(templates["templates"][0]["templateId"], "linux-v1");
    let created = runtime.json(&[
        "environment",
        "create",
        "--provider",
        "incus",
        "--template",
        "linux-v1",
        "--request-id",
        "retry-1",
        "--metadata",
        "project=audit",
        "--json",
    ]);
    assert_eq!(created["status"], "provisioning");
    assert_eq!(
        runtime.json(&[
            "environment",
            "register",
            "wss://env.example/ws",
            "--request-id",
            "retry-1",
            "--json"
        ])["environmentId"],
        "env1"
    );
    assert!(
        runtime
            .success(&["environment", "provider", "list"])
            .contains("No environment provider controllers")
    );
    assert!(
        runtime
            .success(&["environment", "provider", "available"])
            .contains("No environment providers are available to this universe")
    );
    let page = runtime.success(&["environment", "list", "--include-closed", "--after", "env0"]);
    assert!(page.contains("STATE"), "{page}");
    assert!(page.contains("--after env1"), "{page}");
    let updated = runtime.json(&[
        "environment",
        "update",
        "env1",
        "--display-name",
        "Build box",
        "--metadata",
        "team=platform",
        "--json",
    ]);
    assert_eq!(updated["displayName"], "Build box");
}

#[test]
fn a_fixed_machine_is_declared_released_and_given_a_chosen_id() {
    let runtime = Runtime::start(|method, params| {
        let waiting = |daemon: Option<&str>| {
            let mut source = json!({"type":"registered","registrationKeyId":"runners","name":"lightspeed-runner-0","identityMode":"persistent","connected":false,"connectionChangedAtMs":1,"lastSeenAtMs":1});
            if let Some(daemon) = daemon {
                source["daemonId"] = json!(daemon);
            }
            json!({"environmentId":"build-box","displayName":"Build box","source":source,"state":"open","status":"away","stateChangedAtMs":1,"createdAtMs":1,"updatedAtMs":1})
        };
        match method {
            "environments/registration-keys/create" => {
                assert_eq!(
                    *params,
                    json!({
                        "registrationKeyId": "runners",
                        "displayName": "Runners",
                        "identityMode": "persistent",
                        "declaredOnly": true,
                    })
                );
                json!({"registrationKey":{"registrationKeyId":"runners","displayName":"Runners","keyPrefix":"lsrk_fixture","identityMode":"persistent","ephemeralDisconnectGraceMs":300000,"declaredOnly":true,"status":"active","registeredEnvironmentCount":0,"activeEnvironmentCount":0,"createdAtMs":1,"updatedAtMs":1},"secret":"lsrk_fixture-secret"})
            }
            "environments/registered/put" => {
                assert_eq!(
                    *params,
                    json!({
                        "environmentId": "build-box",
                        "registrationKeyId": "runners",
                        "name": "lightspeed-runner-0",
                        "displayName": "Build box",
                        "metadata": {"team": "build"},
                    })
                );
                json!({"environment": waiting(None), "created": true})
            }
            "environments/registered/release" => {
                assert_eq!(*params, json!({"environmentId": "build-box"}));
                json!({"environment": waiting(None), "released": true})
            }
            "environments/external/create" => {
                assert_eq!(params["environmentId"], "ext-box");
                json!({"environment":{"environmentId":"ext-box","requestId":params["requestId"],"source":{"type":"external","endpoint":params["endpoint"]},"state":"open","status":"ready","stateChangedAtMs":0,"createdAtMs":0,"updatedAtMs":0}})
            }
            "environments/create" => {
                assert_eq!(params["environmentId"], "sandbox-1");
                json!({"environment":{"environmentId":"sandbox-1","requestId":params["requestId"],"source":{"type":"provisioned","providerId":"incus","templateId":"linux-v1"},"state":"provisioning","status":"provisioning","stateChangedAtMs":0,"createdAtMs":0,"updatedAtMs":0}})
            }
            _ => panic!("unexpected request {method}"),
        }
    });

    let key = runtime.json(&[
        "environment",
        "registration-key",
        "create",
        "--id",
        "runners",
        "--display-name",
        "Runners",
        "--declared-only",
        "--json",
    ]);
    assert_eq!(key["registrationKey"]["declaredOnly"], true);

    let declared = runtime.success(&[
        "environment",
        "declare",
        "build-box",
        "--key",
        "runners",
        "--registration-name",
        "lightspeed-runner-0",
        "--display-name",
        "Build box",
        "--metadata",
        "team=build",
    ]);
    assert!(declared.contains("build-box"), "{declared}");
    assert!(
        declared.contains("It is away until its daemon registers."),
        "{declared}"
    );
    // A declaration names its key and the daemon's registration name.
    assert!(
        !runtime
            .run(&["environment", "declare", "build-box"])
            .status
            .success()
    );

    let released = runtime.json(&["environment", "release", "build-box", "--json"]);
    assert_eq!(released["released"], true);
    assert!(released["environment"]["source"].get("daemonId").is_none());

    assert_eq!(
        runtime.json(&[
            "environment",
            "register",
            "wss://env.example/ws",
            "--id",
            "ext-box",
            "--request-id",
            "retry-1",
            "--json"
        ])["environmentId"],
        "ext-box"
    );
    assert_eq!(
        runtime.json(&[
            "environment",
            "create",
            "--id",
            "sandbox-1",
            "--provider",
            "incus",
            "--template",
            "linux-v1",
            "--request-id",
            "retry-1",
            "--json",
        ])["environmentId"],
        "sandbox-1"
    );
}

#[test]
fn config_replacement_checks_the_requested_revision_and_outputs_one_document() {
    for replacement in [
        json!({"limits":{"maxTurns":11}}),
        json!({"type":"external","options":{"custom.model":"local","preview":false}}),
    ] {
        let expected = replacement.clone();
        let runtime = Runtime::start(move |method, params| match method {
            "session/read" => {
                let mut view = session(expected.clone());
                if expected.get("type").is_some() {
                    view["engine"] = json!("external");
                }
                json!({"session":view,"hasOlderRuns":false})
            }
            "session/config/put" => {
                assert_eq!(params["config"], expected);
                assert_eq!(params["expectedConfigRevision"], 42);
                json!({"session":{"id":"s1","lifecycleStatus":"open","activity":"idle","configRevision":43,"contextRevision":9}})
            }
            _ => panic!("unexpected request {method}"),
        });
        let file = runtime.directory.path().join("config.json");
        std::fs::write(&file, serde_json::to_vec(&replacement).unwrap()).unwrap();
        let output = runtime.json(&[
            "session",
            "config",
            "put",
            "s1",
            "--file",
            file.to_str().unwrap(),
            "--expected-revision",
            "42",
            "--json",
        ]);
        assert_eq!(output["session"]["configRevision"], 43);
    }
}

#[test]
fn model_defaults_commands_round_trip_routes_clear_explicitly_and_guard_revisions() {
    let mut defaults = json!({"revision":0, "agentRun":null, "speechToText":null});
    let runtime = Runtime::start(move |method, params| {
        match method {
            "models/defaults/read" => {}
            "models/defaults/put" => {
                // A revision is sent only when the caller gave one; otherwise
                // the write is unconditional.
                if params["slot"] == "speechToText" {
                    assert_eq!(params["expectedRevision"], defaults["revision"]);
                } else {
                    assert!(params.get("expectedRevision").is_none());
                }
                let slot = params["slot"].as_str().unwrap();
                assert!(
                    params.get("model").is_some(),
                    "clearing must send explicit null"
                );
                defaults[slot] = params["model"].clone();
                defaults["revision"] = json!(defaults["revision"].as_u64().unwrap() + 1);
            }
            other => panic!("unexpected method {other}"),
        }
        json!({"defaults":defaults})
    });
    let agent = runtime.json(&[
        "model",
        "defaults",
        "set",
        "agent-run",
        "--provider",
        "anthropic",
        "--api-kind",
        "anthropic:messages",
        "--model",
        "chosen",
        "--json",
    ]);
    assert_eq!(agent["agentRun"]["apiKind"], "anthropic:messages");
    assert_eq!(agent["revision"], 1);
    let speech = runtime.json(&[
        "model",
        "defaults",
        "set",
        "speech-to-text",
        "--provider",
        "custom-speech",
        "--api-kind",
        "openai:audio-transcriptions",
        "--model",
        "transcriber",
        "--expected-revision",
        "1",
        "--json",
    ]);
    assert_eq!(speech["agentRun"], agent["agentRun"]);
    let cleared = runtime.json(&["model", "defaults", "clear", "agent-run", "--json"]);
    assert_eq!(cleared["agentRun"], Value::Null);
    assert_eq!(cleared["speechToText"], speech["speechToText"]);
    assert_eq!(
        runtime.json(&["model", "defaults", "read", "--json"]),
        cleared
    );
    // Writing never reads first: only the explicit read did.
    let requests = runtime.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["method"] == "models/defaults/read")
            .count(),
        1
    );
}

#[test]
fn model_defaults_conflict_is_not_retried_with_a_new_revision() {
    let runtime = Runtime::start_api(|method, _params| {
        assert_eq!(method, "models/defaults/put");
        Err(json!({"kind":"conflict","message":"defaults changed"}))
    });
    let output = runtime.run(&[
        "model",
        "defaults",
        "clear",
        "agent-run",
        "--expected-revision",
        "4",
    ]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("defaults changed"));
    assert_eq!(
        runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r["method"] == "models/defaults/put")
            .count(),
        1
    );
}

#[test]
fn a_credential_is_declared_and_its_value_replaced_with_its_settings_kept() {
    let credential_view = |token_marker: &str| json!({"credentialId":"tracker-token","vault":UNIVERSE,"providerId":"static","providerKind":"staticToken","exposure":"brokered","createdBy":{"kind":"local"},"displayName":"Tracker","subjectHint":"ci","scopes":["read"],"audience":"https://tracker.example.com/mcp","hasSecret":true,"hasRefreshToken":false,"expiresAtMs":99,"status":"active","metadata":{"owner":token_marker},"leaseCount":0,"createdAtMs":1,"updatedAtMs":2});
    let runtime = Runtime::start(move |method, params| match method {
        "credentials/read" => {
            assert_eq!(
                *params,
                json!({"vault":UNIVERSE,"credentialId":"tracker-token"})
            );
            json!({"credential": credential_view("ops")})
        }
        "credentials/put" => {
            if params["dryRun"] == true {
                // A declaration: exactly the settings given, nothing carried over.
                assert_eq!(
                    *params,
                    json!({
                        "vault": UNIVERSE,
                        "credentialId": "tracker-token",
                        "exposure": "brokered",
                        "secret": "declared-token",
                        "displayName": "Tracker",
                        "audience": "https://tracker.example.com/mcp",
                        "dryRun": true,
                    })
                );
                json!({"credential": credential_view("ops"), "created": false, "secretReplaced": true})
            } else {
                // A replacement: the settings the credential has, the new
                // token, and not the old token's expiry.
                assert_eq!(
                    *params,
                    json!({
                        "vault": UNIVERSE,
                        "credentialId": "tracker-token",
                        "providerId": "static",
                        "exposure": "brokered",
                        "secret": "replaced-token",
                        "displayName": "Tracker",
                        "subjectHint": "ci",
                        "scopes": ["read"],
                        "audience": "https://tracker.example.com/mcp",
                        "metadata": {"owner": "ops"},
                    })
                );
                json!({"credential": credential_view("ops"), "created": false, "secretReplaced": true})
            }
        }
        _ => panic!("unexpected request {method}"),
    });
    let with_token = |args: &[&str], token: &str| {
        Command::new(env!("CARGO_BIN_EXE_lightspeed"))
            .current_dir(runtime.directory.path())
            .args(args)
            .env(
                "LIGHTSPEED_CONFIG_DIR",
                runtime.directory.path().join("config"),
            )
            .env("LIGHTSPEED_API_URL", &runtime.endpoint)
            .env("LIGHTSPEED_API_TOKEN", "lsr_fixture")
            .env(
                "LIGHTSPEED_UNIVERSE",
                "00000000-0000-0000-0000-000000000001",
            )
            .env("TRACKER_TOKEN", token)
            .output()
            .unwrap()
    };

    let declared = with_token(
        &[
            "credential",
            "put",
            "tracker-token",
            "--secret-env",
            "TRACKER_TOKEN",
            "--display-name",
            "Tracker",
            "--audience",
            "https://tracker.example.com/mcp",
            "--dry-run",
        ],
        "declared-token",
    );
    assert!(
        declared.status.success(),
        "{}",
        String::from_utf8_lossy(&declared.stderr)
    );
    let stdout = String::from_utf8(declared.stdout).unwrap();
    assert!(stdout.contains("Would replace the credential's secret."));
    assert!(!stdout.contains("declared-token"));

    let replaced = with_token(
        &[
            "credential",
            "replace",
            "tracker-token",
            "--secret-env",
            "TRACKER_TOKEN",
        ],
        "replaced-token",
    );
    assert!(
        replaced.status.success(),
        "{}",
        String::from_utf8_lossy(&replaced.stderr)
    );
    assert!(
        !String::from_utf8(replaced.stdout)
            .unwrap()
            .contains("replaced-token")
    );
    let methods: Vec<String> = runtime
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request["method"].as_str().unwrap().to_owned())
        .filter(|method| method.starts_with("credentials/"))
        .collect();
    assert_eq!(
        methods,
        ["credentials/put", "credentials/read", "credentials/put"]
    );
}

/// A runtime that keeps what is put into it, for the document commands: a
/// universe that exists once created, token credentials whose token it
/// compares itself, MCP servers with revisions, and registration keys that
/// list the prefix of their secret.
fn universe_id(universe: &Option<Value>) -> Value {
    universe
        .as_ref()
        .map_or(Value::Null, |universe| universe["universeId"].clone())
}

fn document_runtime() -> Runtime {
    let mut universe: Option<Value> = None;
    let mut tokens = std::collections::BTreeMap::<String, (Value, String)>::new();
    let mut servers = std::collections::BTreeMap::<String, Value>::new();
    let mut keys = std::collections::BTreeMap::<String, (Value, String)>::new();
    Runtime::start_api(move |method, params| {
        Ok(match method {
            "deployment/universes/read" => match &universe {
                Some(universe) => json!({ "universe": universe }),
                None => {
                    return Err(json!({"kind":"notFound","message":"unknown universe"}));
                }
            },
            "deployment/universes/create" => {
                assert_eq!(params["handle"], "research");
                universe = Some(
                    json!({"universeId":params["universeId"],"handle":"research","createdAtMs":1,"sessions":0,"workspaces":0,"profiles":0,"blobBytes":0}),
                );
                json!({ "universe": universe, "created": true })
            }
            "credentials/list" => json!({
                "credentials": tokens.values().map(|(view, _)| view.clone()).collect::<Vec<_>>()
            }),
            "credentials/put" => {
                let id = params["credentialId"].as_str().unwrap().to_owned();
                let token = params["secret"].as_str().unwrap().to_owned();
                assert!(!token.is_empty(), "a put carries the resolved token");
                let existing = tokens.get(&id).map(|(_, stored)| stored.clone());
                let view = json!({
                    "credentialId": id, "vault": universe_id(&universe), "providerId": "static", "providerKind": "staticToken",
                    "exposure": "brokered", "createdBy": {"kind": "local"},
                    "displayName": params["displayName"],
                    "hasSecret": true, "hasRefreshToken": false, "status": "active",
                    "leaseCount": 0, "createdAtMs": 1, "updatedAtMs": 1,
                });
                if params["dryRun"] != json!(true) {
                    tokens.insert(id, (view.clone(), token.clone()));
                }
                json!({
                    "credential": view,
                    "created": existing.is_none(),
                    "secretReplaced": existing.is_some_and(|stored| stored != token),
                })
            }
            "mcp/servers/list" => json!({ "servers": servers.values().collect::<Vec<_>>() }),
            "mcp/servers/put" => {
                let id = params["server"]["serverId"].as_str().unwrap().to_owned();
                let revision = servers
                    .get(&id)
                    .map_or(0, |server| server["revision"].as_u64().unwrap());
                // A replacement is guarded by the revision that was read.
                assert_eq!(
                    params.get("expectedRevision").and_then(Value::as_u64),
                    (revision > 0).then_some(revision)
                );
                let mut view = json!({
                    "execution": "hosted", "exposure": "upfront", "approval": "never",
                    "allowPrivateNetwork": false, "authPolicy": "none", "status": "active",
                    "headers": {},
                });
                for (field, value) in params["server"].as_object().unwrap() {
                    view[field] = value.clone();
                }
                view["revision"] = json!(revision + 1);
                view["createdAtMs"] = json!(1);
                view["updatedAtMs"] = json!(1);
                servers.insert(id, view.clone());
                json!({ "server": view })
            }
            "environments/registration-keys/list" => json!({
                "registrationKeys": keys.values().map(|(view, _)| view.clone()).collect::<Vec<_>>()
            }),
            "environments/registration-keys/put" => {
                let id = params["registrationKeyId"].as_str().unwrap().to_owned();
                let secret = params["secret"].as_str().unwrap().to_owned();
                let existing = keys.get(&id).map(|(_, stored)| stored.clone());
                let view = json!({
                    "registrationKeyId": id, "displayName": params["displayName"],
                    "keyPrefix": &secret[..12], "identityMode": params["identityMode"],
                    "maxActiveEnvironments": params["maxActiveEnvironments"],
                    "ephemeralDisconnectGraceMs": 300000, "status": "active",
                    "registeredEnvironmentCount": 0, "activeEnvironmentCount": 0,
                    "createdAtMs": 1, "updatedAtMs": 1,
                });
                keys.insert(id, (view.clone(), secret.clone()));
                json!({
                    "registrationKey": view,
                    "created": existing.is_none(),
                    "secretReplaced": existing.is_some_and(|stored| stored != secret),
                })
            }
            _ => panic!("unexpected request {method}"),
        })
    })
}

fn run_documents(runtime: &Runtime, args: &[&str], secrets: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lightspeed"));
    command
        .current_dir(runtime.directory.path())
        .args(args)
        .env(
            "LIGHTSPEED_CONFIG_DIR",
            runtime.directory.path().join("config"),
        )
        .env("LIGHTSPEED_API_URL", &runtime.endpoint)
        .env("LIGHTSPEED_API_TOKEN", "lsr_fixture")
        .env_remove("LIGHTSPEED_UNIVERSE")
        .env_remove("TRACKER_TOKEN")
        .env_remove("RUNNERS_KEY");
    for (name, value) in secrets {
        command.env(name, value);
    }
    command.output().unwrap()
}

#[test]
fn a_document_is_diffed_applied_and_applied_again_without_a_write() {
    let runtime = document_runtime();
    let directory = runtime.directory.path();
    std::fs::write(
        directory.join("research.yaml"),
        r#"
schemaVersion: 1
kind: universe
handle: research
credentials:
  - credentialId: tracker-token
    displayName: Issue tracker
    secretFrom: { env: TRACKER_TOKEN }
mcpServers:
  - serverId: tracker
    serverUrl: https://tracker.example.com/mcp
    defaultServerLabel: tracker
    headers:
      x-upstream-token: { type: credential, credentialId: tracker-token }
registrationKeys:
  - registrationKeyId: runners
    displayName: Runners
    identityMode: persistent
    secretFrom: { env: RUNNERS_KEY }
"#,
    )
    .unwrap();
    let first_secrets = [
        ("TRACKER_TOKEN", "tracker-secret-1"),
        ("RUNNERS_KEY", "lsrk_first-secret-of-the-runners-key"),
    ];
    let text = |output: &Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let writes = |runtime: &Runtime| {
        runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| {
                let method = request["method"].as_str().unwrap();
                (method.ends_with("/put") || method.ends_with("/create"))
                    && request["params"]["dryRun"] != json!(true)
            })
            .count()
    };

    // Requests other than the connection's own handshake.
    let calls = |runtime: &Runtime| {
        runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["method"] != "initialize")
            .count()
    };

    // A missing secret fails before anything is read or written.
    let missing = run_documents(&runtime, &["config", "apply", "-f", "research.yaml"], &[]);
    assert!(!missing.status.success());
    let message = text(&missing);
    assert!(message.contains("TRACKER_TOKEN is not set"), "{message}");
    assert!(message.contains("RUNNERS_KEY is not set"), "{message}");
    assert_eq!(calls(&runtime), 0);

    // diff reports the plan with status 2 and writes nothing.
    let planned = run_documents(
        &runtime,
        &["config", "diff", "-f", "research.yaml"],
        &first_secrets,
    );
    assert_eq!(planned.status.code(), Some(2), "{}", text(&planned));
    let plan = text(&planned);
    for line in [
        "create      universe/research",
        "create      credentials/tracker-token",
        "create      mcpServers/tracker",
        "create      registrationKeys/runners",
        "4 to change, 0 unchanged",
    ] {
        assert!(plan.contains(line), "missing {line:?} in:\n{plan}");
    }
    assert_eq!(writes(&runtime), 0);

    // apply writes each resource once, and no secret reaches the output.
    let applied = run_documents(
        &runtime,
        &["config", "apply", "-f", "research.yaml"],
        &first_secrets,
    );
    assert!(applied.status.success(), "{}", text(&applied));
    let report = text(&applied);
    assert!(
        report.contains("created     mcpServers/tracker"),
        "{report}"
    );
    assert!(report.contains("4 changed, 0 unchanged"), "{report}");
    assert!(!report.contains("tracker-secret-1") && !report.contains("lsrk_first"));
    assert_eq!(writes(&runtime), 4);

    // Applying the same document again changes nothing.
    let again = run_documents(
        &runtime,
        &["config", "apply", "-f", "research.yaml"],
        &first_secrets,
    );
    assert!(again.status.success(), "{}", text(&again));
    assert!(text(&again).contains("3 unchanged"), "{}", text(&again));
    assert_eq!(writes(&runtime), 4, "an unchanged document causes no write");
    let quiet = run_documents(
        &runtime,
        &["config", "diff", "-f", "research.yaml"],
        &first_secrets,
    );
    assert_eq!(quiet.status.code(), Some(0), "{}", text(&quiet));

    // A changed field and two changed secrets are found and written; the
    // server compares the token, the key is recognised by its prefix.
    let edited = std::fs::read_to_string(directory.join("research.yaml"))
        .unwrap()
        .replace("tracker.example.com/mcp", "tracker.example.com/v2/mcp");
    std::fs::write(directory.join("research.yaml"), edited).unwrap();
    let second_secrets = [
        ("TRACKER_TOKEN", "tracker-secret-2"),
        ("RUNNERS_KEY", "lsrk_second-secret-of-the-runners-key"),
    ];
    let changed = run_documents(
        &runtime,
        &["config", "diff", "-f", "research.yaml", "--json"],
        &second_secrets,
    );
    assert_eq!(changed.status.code(), Some(2));
    let steps: Value = serde_json::from_slice(&changed.stdout).unwrap();
    let step = |section: &str| {
        steps
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["section"] == section)
            .unwrap_or_else(|| panic!("no step for {section}"))
            .clone()
    };
    assert_eq!(step("credentials")["action"], "update");
    assert_eq!(step("credentials")["secretReplaced"], true);
    assert_eq!(step("mcpServers")["fields"], json!(["serverUrl"]));
    assert_eq!(step("registrationKeys")["secretReplaced"], true);
    let updated = run_documents(
        &runtime,
        &["config", "apply", "-f", "research.yaml"],
        &second_secrets,
    );
    assert!(updated.status.success(), "{}", text(&updated));
    assert_eq!(writes(&runtime), 7);

    // An unknown field is refused before any call.
    std::fs::write(
        directory.join("typo.yaml"),
        "schemaVersion: 1\nkind: universe\nhandle: other\nmcpServers:\n  - serverId: x\n    serverUrl: https://x.example.com/mcp\n    defaultServerLabel: x\n    serverURL: typo\n",
    )
    .unwrap();
    let before = calls(&runtime);
    let typo = run_documents(&runtime, &["config", "apply", "-f", "typo.yaml"], &[]);
    assert!(!typo.status.success());
    assert!(
        text(&typo).contains("unknown field `serverURL`"),
        "{}",
        text(&typo)
    );
    assert_eq!(calls(&runtime), before);
}

#[test]
fn the_document_schema_is_printed_without_a_connection() {
    let offline = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_lightspeed"))
        .current_dir(offline.path())
        .args(["config", "schema"])
        .env("LIGHTSPEED_CONFIG_DIR", offline.path().join("config"))
        .env_remove("LIGHTSPEED_API_URL")
        .env_remove("LIGHTSPEED_API_TOKEN")
        .env_remove("LIGHTSPEED_UNIVERSE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let schema: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(schema["title"], "Lightspeed configuration document");
    assert!(schema["definitions"]["UniverseDocument"].is_object());
}

/// A job in a container has no home directory and no saved connection: the
/// endpoint and key come from the environment alone.
#[test]
fn a_connection_from_the_environment_needs_no_home_directory() {
    let runtime = document_runtime();
    let directory = runtime.directory.path();
    std::fs::write(
        directory.join("research.yaml"),
        "schemaVersion: 1\nkind: universe\nhandle: research\nmcpServers:\n  - serverId: tracker\n    serverUrl: https://tracker.example.com/mcp\n    defaultServerLabel: tracker\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lightspeed"))
            .current_dir(directory)
            .args(args)
            .env_clear()
            .env("LIGHTSPEED_API_URL", &runtime.endpoint)
            .env("LIGHTSPEED_API_TOKEN", "lsr_fixture")
            .output()
            .unwrap()
    };
    let applied = run(&["config", "apply", "-f", "research.yaml"]);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert!(String::from_utf8_lossy(&applied.stdout).contains("created     mcpServers/tracker"));

    // A saved connection still needs somewhere to be saved.
    let named = run(&["--connection", "production", "universe", "list"]);
    assert!(!named.status.success());
    assert!(
        String::from_utf8_lossy(&named.stderr).contains("LIGHTSPEED_CONFIG_DIR or HOME"),
        "{}",
        String::from_utf8_lossy(&named.stderr)
    );
}

#[test]
fn configuration_resource_requests_stay_on_the_created_and_resolved_uuid() {
    let runtime = document_runtime();
    std::fs::write(
        runtime.directory.path().join("research.yaml"),
        "schemaVersion: 1\nkind: universe\nhandle: research\nmcpServers:\n  - serverId: tracker\n    serverUrl: https://tracker.example.com/mcp\n    defaultServerLabel: tracker\n",
    ).unwrap();
    for _ in 0..2 {
        let applied = run_documents(&runtime, &["config", "apply", "-f", "research.yaml"], &[]);
        assert!(
            applied.status.success(),
            "{}",
            String::from_utf8_lossy(&applied.stderr)
        );
    }
    let requests = runtime.requests.lock().unwrap();
    let created = requests
        .iter()
        .find(|request| request["method"] == "deployment/universes/create")
        .unwrap();
    let universe_id = &created["params"]["universeId"];
    let resources: Vec<_> = requests
        .iter()
        .filter(|request| {
            request["method"]
                .as_str()
                .unwrap()
                .starts_with("mcp/servers/")
        })
        .collect();
    assert!(
        resources
            .iter()
            .any(|request| request["method"] == "mcp/servers/list")
    );
    assert!(
        resources
            .iter()
            .any(|request| request["method"] == "mcp/servers/put")
    );
    for request in resources {
        assert_eq!(&request["universe"], universe_id, "{request}");
    }
}

#[test]
fn configuration_does_not_treat_a_malformed_successful_read_as_a_missing_universe() {
    let runtime = Runtime::start(|method, _| match method {
        "deployment/universes/read" => json!({"universe":{"handle":"research"}}),
        _ => panic!("unexpected request {method}"),
    });
    std::fs::write(
        runtime.directory.path().join("research.yaml"),
        "schemaVersion: 1\nkind: universe\nhandle: research\n",
    )
    .unwrap();
    let applied = run_documents(&runtime, &["config", "apply", "-f", "research.yaml"], &[]);
    assert!(!applied.status.success());
    assert!(
        String::from_utf8_lossy(&applied.stderr)
            .contains("server did not return the existing universe UUID")
    );
    assert!(
        runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| matches!(
                request["method"].as_str(),
                Some("initialize" | "deployment/universes/read")
            ))
    );
}

const SHARED_VAULT: &str = "00000000-0000-0000-0000-0000000000aa";

fn vault_view(handle: &str, universes: u64) -> Value {
    json!({"vaultId":SHARED_VAULT,"handle":handle,"displayName":"Research shared","metadata":{"team":"research"},"universes":universes,"createdAtMs":1,"updatedAtMs":2})
}

#[test]
fn vault_commands_manage_shared_vaults_by_handle() {
    let runtime = Runtime::start(|method, params| match method {
        "deployment/vaults/create" => {
            json!({"vault": vault_view(params["handle"].as_str().unwrap(), 0), "created": true})
        }
        "deployment/vaults/list" => json!({"vaults": [vault_view("research-shared", 2)]}),
        "deployment/vaults/read" => json!({"vault": vault_view("research-shared", 0)}),
        "deployment/vaults/put" => json!({"vault": vault_view("research-team", 0)}),
        "deployment/vaults/delete" => json!({"vaultId": SHARED_VAULT, "deleted": true}),
        _ => panic!("unexpected request {method}"),
    });
    let last = |runtime: &Runtime| runtime.requests.lock().unwrap().last().unwrap().clone();

    let created = runtime.json(&[
        "vault",
        "create",
        "research-shared",
        "--display-name",
        "Research shared",
        "--metadata",
        "team=research",
        "--json",
    ]);
    assert_eq!(created["vault"]["vaultId"], SHARED_VAULT);
    assert_eq!(
        last(&runtime)["params"],
        json!({"handle":"research-shared","displayName":"Research shared","metadata":{"team":"research"}})
    );

    let table = runtime.success(&["vaults", "list", "--metadata", "team=research"]);
    for value in ["HANDLE", "UNIVERSES", "research-shared", "2", SHARED_VAULT] {
        assert!(table.contains(value), "{table}");
    }
    assert_eq!(
        last(&runtime)["params"]["metadata"],
        json!({"team":"research"})
    );

    let read = runtime.json(&["vault", "read", "research-shared", "--json"]);
    assert_eq!(read["handle"], "research-shared");
    assert_eq!(last(&runtime)["params"], json!({"vault":"research-shared"}));

    runtime.success(&[
        "vault",
        "put",
        "research-shared",
        "--handle",
        "research-team",
    ]);
    assert_eq!(
        last(&runtime)["params"],
        json!({"vault":"research-shared","handle":"research-team"})
    );
    runtime.success(&["vault", "put", "research-team", "--clear-metadata"]);
    assert_eq!(last(&runtime)["params"]["metadata"], json!({}));

    // Deletion is confirmed by name unless --yes is given; without a
    // terminal it is refused before anything is deleted.
    assert!(
        !runtime
            .run(&["vault", "delete", "research-shared"])
            .status
            .success()
    );
    assert!(
        !runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request["method"] == "deployment/vaults/delete")
    );
    let deleted = runtime.success(&["vault", "delete", "research-shared", "--yes"]);
    assert!(
        deleted.contains("Deleted vault research-shared."),
        "{deleted}"
    );
    assert_eq!(last(&runtime)["params"], json!({"vault": SHARED_VAULT}));
}

#[test]
fn credential_and_model_provider_commands_address_a_shared_vault() {
    let runtime = Runtime::start(|method, params| match method {
        "credentials/put" => {
            json!({"credential": {"credentialId":params["credentialId"],"vault":SHARED_VAULT,"providerId":"static","providerKind":"staticToken","exposure":"brokered","createdBy":{"kind":"local"},"audience":params["audience"],"hasSecret":false,"hasRefreshToken":false,"status":"active","leaseCount":0,"createdAtMs":1,"updatedAtMs":1}, "created": true, "secretReplaced": false})
        }
        "providers/put" => {
            let mut provider =
                provider("model:openai", "modelApiKey", json!({"type":"modelApiKey"}));
            provider["vault"] = json!(SHARED_VAULT);
            provider["hasSecret"] = json!(false);
            provider["bindable"] = params.get("bindable").cloned().unwrap_or(json!(false));
            json!({"provider": provider, "created": true, "secretReplaced": false})
        }
        "providers/list" => json!({"providers": []}),
        // The universe's vaults, each with what it holds.
        "vaults/list" => {
            let credential_view = |id: &str, vault: &str| json!({"credentialId":id,"vault":vault,"providerId":"static","providerKind":"staticToken","exposure":"brokered","createdBy":{"kind":"local"},"hasSecret":true,"hasRefreshToken":false,"status":"active","leaseCount":0,"createdAtMs":1,"updatedAtMs":1});
            json!({"vaults": [
                {"vaultId": UNIVERSE, "position": 0, "own": true, "credentials": [credential_view("own-token", UNIVERSE)], "providers": []},
                {"vaultId": SHARED_VAULT, "position": 1, "own": false, "handle": "research-shared", "credentials": [credential_view("tracker-token", SHARED_VAULT)], "providers": []},
            ]})
        }
        _ => panic!("unexpected request {method}"),
    });
    let last = |runtime: &Runtime| runtime.requests.lock().unwrap().last().unwrap().clone();

    // A credential put into a shared vault: the vault is the address, not
    // the selected universe, and the notice says how to set its value there.
    std::fs::write(runtime.directory.path().join("token"), "tracker-secret\n").unwrap();
    let declared = runtime.success(&[
        "credential",
        "put",
        "tracker-token",
        "--secret-file",
        "token",
        "--audience",
        "https://tracker.example.com",
        "--vault",
        "research-shared",
    ]);
    let request = last(&runtime);
    assert_eq!(request["method"], "credentials/put");
    assert_eq!(request["vault"], "research-shared");
    assert_eq!(request["universe"], Value::Null);
    assert_eq!(request["params"]["audience"], "https://tracker.example.com");
    assert!(
        declared.contains("`lightspeed credential replace tracker-token --vault research-shared`"),
        "{declared}"
    );

    // A model provider, with --vault anywhere in the command, and binding
    // allowed explicitly.
    let put = runtime.success(&[
        "models",
        "provider",
        "--vault",
        "research-shared",
        "put",
        "openai",
        "--bindable",
    ]);
    let request = last(&runtime);
    assert_eq!(request["method"], "providers/put");
    assert_eq!(request["params"]["vault"], "research-shared");
    assert_eq!(request["params"]["bindable"], true);
    assert!(
        put.contains("`lightspeed models provider put openai --vault research-shared`"),
        "{put}"
    );
    // Without a bindable flag the setting is left to the vault.
    runtime.success(&[
        "model",
        "provider",
        "put",
        "openai",
        "--vault",
        "research-shared",
    ]);
    assert!(last(&runtime)["params"].get("bindable").is_none());

    runtime.success(&["model", "provider", "list", "--vault", "research-shared"]);
    assert_eq!(last(&runtime)["method"], "providers/list");

    // A shared vault lists its own credentials; only a universe has
    // attached vaults. Refused before anything but the handshake is sent.
    let calls = |runtime: &Runtime| {
        runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["method"] != "initialize")
            .count()
    };
    let before = calls(&runtime);
    assert!(
        !runtime
            .run(&[
                "credential",
                "list",
                "--include-attached",
                "--vault",
                "research-shared"
            ])
            .status
            .success()
    );
    assert_eq!(calls(&runtime), before);

    // The universe's list includes its shared vaults' credentials, each
    // with its vault by name.
    let table = runtime.success(&["credential", "list", "--include-attached"]);
    assert!(table.contains("VAULT"), "{table}");
    let row = |id: &str| {
        table
            .lines()
            .find(|line| line.starts_with(id))
            .unwrap_or_else(|| panic!("no row {id} in {table}"))
            .to_owned()
    };
    assert!(row("own-token").contains("(own)"), "{table}");
    assert!(row("tracker-token").contains("research-shared"), "{table}");
}

/// The methods a shared vault takes that the commands use.
const VAULT_METHODS: [&str; 11] = [
    "providers/create",
    "providers/list",
    "providers/read",
    "providers/put",
    "providers/delete",
    "credentials/list",
    "credentials/read",
    "credentials/put",
    "credentials/revoke",
    "providers/installations/list",
    "providers/installations/connect",
];

#[test]
fn every_command_a_shared_vault_supports_uses_its_vault_method() {
    let credential_view = |id: &Value| json!({"credentialId":id,"vault":SHARED_VAULT,"providerId":"static","providerKind":"staticToken","exposure":"brokered","createdBy":{"kind":"local"},"audience":"https://tracker.example.com","hasSecret":true,"hasRefreshToken":false,"status":"active","leaseCount":0,"createdAtMs":1,"updatedAtMs":1});
    let in_vault = |mut provider: Value| {
        provider["vault"] = json!(SHARED_VAULT);
        provider["bindable"] = json!(false);
        provider
    };
    let app = in_vault(provider(
        "github-app",
        "gitHubApp",
        json!({"type":"githubApp","appId":"12345","apiBaseUrl":"https://api.github.com"}),
    ));
    let model = in_vault(provider(
        "model:openai",
        "modelApiKey",
        json!({"type":"modelApiKey"}),
    ));
    let runtime = Runtime::start(move |method, params| {
        assert!(
            VAULT_METHODS.contains(&method),
            "unexpected request {method}"
        );
        assert_eq!(params["vault"], "research-shared", "{method}");
        let by_id = || {
            if params["providerId"] == "github-app" {
                app.clone()
            } else {
                model.clone()
            }
        };
        match method {
            "providers/list" => json!({"providers": [app, model]}),
            "providers/read" => json!({"provider": by_id()}),
            "providers/delete" => json!({"provider": by_id()}),
            "providers/put" => {
                json!({"provider": by_id(), "created": true, "secretReplaced": false})
            }
            "providers/create" => json!({"provider": by_id()}),
            "credentials/list" => {
                json!({"credentials": [credential_view(&json!("tracker-token"))]})
            }
            "credentials/read" | "credentials/revoke" | "providers/installations/connect" => {
                json!({"credential": credential_view(&params["credentialId"])})
            }
            "credentials/put" => {
                json!({"credential": credential_view(&params["credentialId"]), "created": false, "secretReplaced": true})
            }
            "providers/installations/list" => json!({"installations": [
                {"installationId": 7, "accountLogin": "research", "repositorySelection": "all"},
            ]}),
            _ => unreachable!(),
        }
    });
    let sent = |runtime: &Runtime, from: usize| -> Vec<String> {
        runtime.requests.lock().unwrap()[from..]
            .iter()
            .filter(|request| request["method"] != "initialize")
            .map(|request| {
                assert_eq!(request["vault"], "research-shared", "{request}");
                assert_eq!(request["universe"], Value::Null, "{request}");
                request["method"].as_str().unwrap().to_owned()
            })
            .collect()
    };
    std::fs::write(runtime.directory.path().join("token"), "tracker-secret\n").unwrap();
    std::fs::write(runtime.directory.path().join("app.pem"), "private-key\n").unwrap();
    let cases: Vec<(Vec<&str>, Vec<&str>)> = vec![
        (vec!["credential", "list"], vec!["credentials/list"]),
        (
            vec!["credential", "list", "--status", "active"],
            vec!["credentials/list"],
        ),
        (
            vec!["credential", "read", "tracker-token"],
            vec!["credentials/read"],
        ),
        (
            vec![
                "credential",
                "put",
                "tracker-token",
                "--secret-file",
                "token",
                "--audience",
                "https://tracker.example.com",
            ],
            vec!["credentials/put"],
        ),
        (
            vec![
                "credential",
                "replace",
                "tracker-token",
                "--secret-file",
                "token",
            ],
            vec!["credentials/read", "credentials/put"],
        ),
        (
            vec!["credential", "revoke", "tracker-token"],
            vec!["credentials/revoke"],
        ),
        (
            vec!["model", "provider", "put", "openai"],
            vec!["providers/put"],
        ),
        (vec!["model", "provider", "list"], vec!["providers/list"]),
        (
            vec!["model", "provider", "read", "openai"],
            vec!["providers/read"],
        ),
        (
            vec!["model", "provider", "delete", "openai"],
            vec!["providers/read", "providers/delete"],
        ),
        // A GitHub App is created in a shared vault as in a universe's.
        (
            vec![
                "credential",
                "github",
                "app",
                "create",
                "--id",
                "github-app",
                "--app-id",
                "12345",
                "--private-key-file",
                "app.pem",
            ],
            vec!["providers/create"],
        ),
        (
            vec!["credential", "github", "app", "list"],
            vec!["providers/list"],
        ),
        (
            vec!["credential", "github", "app", "read", "github-app"],
            vec!["providers/read", "providers/read"],
        ),
        (
            vec!["credential", "github", "app", "delete", "github-app"],
            vec!["providers/read", "providers/delete"],
        ),
        (
            vec![
                "credential",
                "github",
                "installation",
                "list",
                "--app",
                "github-app",
            ],
            vec!["providers/installations/list"],
        ),
        (
            vec![
                "credential",
                "github",
                "installation",
                "connect",
                "--app",
                "github-app",
                "--account",
                "research",
                "--credential-id",
                "research-repos",
            ],
            vec!["providers/installations/connect"],
        ),
    ];
    let mut used = std::collections::BTreeSet::new();
    for (args, methods) in cases {
        let from = runtime.requests.lock().unwrap().len();
        let mut command = args.clone();
        command.extend(["--vault", "research-shared"]);
        runtime.success(&command);
        let sent = sent(&runtime, from);
        assert_eq!(sent, methods, "{args:?}");
        used.extend(sent);
    }
    // Between them the commands reach every method a shared vault has.
    assert_eq!(
        used,
        VAULT_METHODS
            .iter()
            .map(|method| (*method).to_owned())
            .collect()
    );

    // The App is created whole: its id and the key in the body.
    let requests = runtime.requests.lock().unwrap();
    let declared = requests
        .iter()
        .find(|request| {
            request["method"] == "providers/create"
                && request["params"]["providerId"] == "github-app"
        })
        .expect("the GitHub App create");
    assert_eq!(
        declared["params"]["config"],
        json!({"type":"githubApp","appId":"12345"})
    );
    assert_eq!(declared["params"]["secret"], "private-key\n");
    let connected = requests
        .iter()
        .find(|request| request["method"] == "providers/installations/connect")
        .unwrap();
    assert_eq!(connected["params"]["providerId"], "github-app");
    assert_eq!(connected["params"]["account"], "research");
    assert!(connected["params"].get("installationId").is_none());
    assert_eq!(connected["params"]["credentialId"], "research-repos");
}

#[test]
fn what_a_shared_vault_lacks_is_refused_under_vault_before_any_request() {
    let runtime = Runtime::start(|method, _| panic!("unexpected request {method}"));
    let cases: Vec<(Vec<&str>, &str)> = vec![
        // A provider that takes its credential from a sign-in.
        (
            vec![
                "model",
                "provider",
                "put",
                "router",
                "--credential",
                "router-login",
            ],
            "a model provider in a shared vault takes an API key or no authentication",
        ),
    ];
    for (args, refusal) in cases {
        let mut command = args.clone();
        command.extend(["--vault", "research-shared"]);
        let output = runtime.run(&command);
        assert!(!output.status.success(), "{args:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(refusal), "{args:?}: {error}");
    }
    // Nothing but the handshake of each command was sent.
    assert!(
        runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request["method"] == "initialize")
    );
}

#[test]
fn a_universe_starts_with_and_changes_its_shared_vaults() {
    let runtime = Runtime::start(|method, params| match method {
        "deployment/universes/create" => {
            json!({"universe": {"universeId":params["universeId"],"handle":"research","createdAtMs":1,"sessions":0,"workspaces":0,"profiles":0,"blobBytes":0}, "created": true})
        }
        "deployment/universes/vaults/put" | "vaults/list" => {
            json!({"vaults": [
                {"vaultId": UNIVERSE, "position": 0, "own": true},
                {"vaultId": SHARED_VAULT, "position": 1, "own": false, "handle": "research-shared"},
            ]})
        }
        _ => panic!("unexpected request {method}"),
    });
    let last = |runtime: &Runtime| runtime.requests.lock().unwrap().last().unwrap().clone();
    runtime.success(&[
        "universe",
        "create",
        "--handle",
        "research",
        "--vault",
        "research-shared",
        "--vault",
        "other",
    ]);
    assert_eq!(
        last(&runtime)["params"]["vaults"],
        json!(["research-shared", "other"])
    );

    let table = runtime.success(&["universe", "vaults", "set", "research", "research-shared"]);
    assert!(
        table.contains("(own)") && table.contains("research-shared"),
        "{table}"
    );
    assert_eq!(
        last(&runtime)["params"],
        json!({"universe":"research","vaults":["research-shared"]})
    );
    // No vaults detaches every shared vault.
    runtime.success(&["universe", "vaults", "set", "research"]);
    assert_eq!(last(&runtime)["params"]["vaults"], json!([]));
    let read = runtime.json(&["universe", "vaults", "read", "research", "--json"]);
    assert_eq!(read["vaults"][1]["handle"], "research-shared");
    assert_eq!(last(&runtime)["universe"], "research");
}

#[test]
fn references_may_name_the_vault_that_holds_their_credential() {
    let runtime = Runtime::start(move |method, params| match method {
        "mcp/servers/put" => {
            let mut server = params["server"].clone();
            server["revision"] = json!(1);
            server["createdAtMs"] = json!(1);
            server["updatedAtMs"] = json!(1);
            json!({ "server": server })
        }
        "environments/credentials/bind" => {
            json!({"credential": {"environmentId":params["environmentId"],"envName":params["envName"],"source":params["source"],"createdAtMs":1,"updatedAtMs":1}})
        }
        _ => panic!("unexpected request {method}"),
    });
    let last = |runtime: &Runtime| runtime.requests.lock().unwrap().last().unwrap().clone();
    runtime.success(&[
        "mcp",
        "put",
        "tracker",
        "--label",
        "tracker",
        "--url",
        "https://tracker.example.com/mcp",
        "--auth-policy",
        "required-bearer",
        "--credential",
        "tracker-token",
        "--credential-vault",
        "research-shared",
    ]);
    assert_eq!(
        last(&runtime)["params"]["server"]["credential"],
        json!({"type":"credential","credentialId":"tracker-token","vault":"research-shared"})
    );
    runtime.success(&[
        "env",
        "credentials",
        "bind",
        "build-box",
        "--env-name",
        "OPENAI_API_KEY",
        "--provider-id",
        "model:openai",
        "--vault",
        "research-shared",
    ]);
    assert_eq!(
        last(&runtime)["params"]["source"],
        json!({"type":"providerKey","providerId":"model:openai","vault":"research-shared"})
    );
    // Left out, the runtime looks the source up through the universe's
    // vaults; nothing names a vault.
    runtime.success(&[
        "env",
        "credentials",
        "bind",
        "build-box",
        "--env-name",
        "TOKEN",
        "--credential",
        "repo-token",
    ]);
    assert_eq!(
        last(&runtime)["params"]["source"],
        json!({"type":"credential","credentialId":"repo-token"})
    );
}

/// A runtime with shared vaults, for the document commands: a vault with
/// its own credentials and providers, a universe that uses it, and MCP
/// servers whose header credentials are looked up through the universe's
/// vaults when they are written and read back with the vault they were
/// found in.
fn vault_runtime() -> Runtime {
    #[derive(Default)]
    struct State {
        universe: Option<Value>,
        shared: Vec<String>,
        vault: Option<Value>,
        credentials: std::collections::BTreeMap<String, (Value, String)>,
        providers: std::collections::BTreeMap<String, (Value, String)>,
        servers: std::collections::BTreeMap<String, Value>,
    }
    let mut state = State::default();
    let not_found =
        |what: &str| Err(json!({"kind":"notFound","message":format!("unknown {what}")}));
    Runtime::start_api(move |method, params| {
        let vault_named = |state: &State, name: &Value| {
            state
                .vault
                .as_ref()
                .is_some_and(|vault| vault["handle"] == *name || vault["vaultId"] == *name)
        };
        Ok(match method {
            "deployment/universes/read" => match &state.universe {
                Some(universe) => json!({ "universe": universe }),
                None => return not_found("universe"),
            },
            "deployment/universes/create" => {
                assert_eq!(params["handle"], "research");
                state.shared = params["vaults"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|name| {
                        assert!(vault_named(&state, name), "{name} is created first");
                        SHARED_VAULT.to_owned()
                    })
                    .collect();
                state.universe = Some(
                    json!({"universeId":params["universeId"],"handle":"research","createdAtMs":1,"sessions":0,"workspaces":0,"profiles":0,"blobBytes":0}),
                );
                json!({ "universe": state.universe, "created": true })
            }
            "vaults/list" => {
                let mut vaults = vec![
                    json!({"vaultId": universe_id(&state.universe), "position": 0, "own": true}),
                ];
                for (index, id) in state.shared.iter().enumerate() {
                    vaults.push(json!({"vaultId": id, "position": index + 1, "own": false, "handle": state.vault.as_ref().unwrap()["handle"]}));
                }
                json!({ "vaults": vaults })
            }
            "deployment/vaults/read" => {
                if !vault_named(&state, &params["vault"]) {
                    return not_found("vault");
                }
                json!({ "vault": state.vault })
            }
            "deployment/vaults/create" => {
                let mut vault = vault_view(params["handle"].as_str().unwrap(), 0);
                vault["displayName"] = params["displayName"].clone();
                vault["metadata"] = json!({});
                state.vault = Some(vault);
                json!({ "vault": state.vault, "created": true })
            }
            // The universe has nothing of its own.
            "credentials/list" if params["vault"] == universe_id(&state.universe) => {
                json!({ "credentials": [] })
            }
            "providers/list" if params["vault"] == universe_id(&state.universe) => {
                json!({ "providers": [] })
            }
            "credentials/list" | "providers/list" | "credentials/put" | "providers/put"
                if !vault_named(&state, &params["vault"]) =>
            {
                return not_found("vault");
            }
            "credentials/list" => json!({
                "credentials": state.credentials.values().map(|(view, _)| view.clone()).collect::<Vec<_>>()
            }),
            "credentials/put" => {
                // The runtime refuses a brokered credential without an
                // audience in a shared vault.
                assert!(params["audience"].is_string(), "{params}");
                let id = params["credentialId"].as_str().unwrap().to_owned();
                let token = params["secret"].as_str().unwrap().to_owned();
                let existing = state.credentials.get(&id).map(|(_, stored)| stored.clone());
                let view = json!({
                    "credentialId": id, "vault": SHARED_VAULT, "providerId": "static",
                    "providerKind": "staticToken", "exposure": "brokered",
                    "createdBy": {"kind": "local"}, "audience": params["audience"],
                    "hasSecret": true, "hasRefreshToken": false, "status": "active",
                    "leaseCount": 0, "createdAtMs": 1, "updatedAtMs": 1,
                });
                if params["dryRun"] != json!(true) {
                    state.credentials.insert(id, (view.clone(), token.clone()));
                }
                json!({"credential": view, "created": existing.is_none(), "secretReplaced": existing.is_some_and(|stored| stored != token)})
            }
            "providers/list" => json!({
                "providers": state.providers.values().map(|(view, _)| view.clone()).collect::<Vec<_>>()
            }),
            "providers/put" => {
                let id = params["providerId"].as_str().unwrap().to_owned();
                let key = params["secret"].as_str().unwrap().to_owned();
                let existing = state.providers.get(&id).map(|(_, stored)| stored.clone());
                let mut view = provider(&id, "modelApiKey", params["config"].clone());
                view["vault"] = json!(SHARED_VAULT);
                // A shared vault's provider is not bindable unless it says so.
                view["bindable"] = params.get("bindable").cloned().unwrap_or(json!(false));
                if params["dryRun"] != json!(true) {
                    state.providers.insert(id, (view.clone(), key.clone()));
                }
                json!({"provider": view, "created": existing.is_none(), "secretReplaced": existing.is_some_and(|stored| stored != key)})
            }
            "models/defaults/read" => json!({ "defaults": {} }),
            "environments/providers/list" => json!({ "providers": [] }),
            "environments/registration-keys/list" => json!({ "registrationKeys": [] }),
            "environments/list" => json!({ "environments": [] }),
            "profiles/list" => json!({ "profiles": [] }),
            "vfs/workspaces/list" => json!({ "workspaces": [] }),
            "mcp/servers/list" => json!({ "servers": state.servers.values().collect::<Vec<_>>() }),
            "mcp/servers/put" => {
                let id = params["server"]["serverId"].as_str().unwrap().to_owned();
                let revision = state
                    .servers
                    .get(&id)
                    .map_or(0, |server| server["revision"].as_u64().unwrap());
                let mut view = json!({
                    "execution": "runtime", "exposure": "inject", "approval": "never",
                    "allowPrivateNetwork": false, "authPolicy": "none", "status": "active",
                    "headers": {},
                });
                for (field, value) in params["server"].as_object().unwrap() {
                    view[field] = value.clone();
                }
                // Each header credential is looked up through the
                // universe's vaults and stored with the vault it is in.
                for header in view["headers"].as_object_mut().unwrap().values_mut() {
                    if header["type"] == "credential" && header.get("vault").is_none() {
                        let credential_id = header["credentialId"].as_str().unwrap();
                        assert!(
                            state.credentials.contains_key(credential_id),
                            "{credential_id} is not in a vault"
                        );
                        assert!(!state.shared.is_empty(), "the universe uses no vault");
                        header["vault"] = json!(SHARED_VAULT);
                    }
                }
                view["revision"] = json!(revision + 1);
                view["createdAtMs"] = json!(1);
                view["updatedAtMs"] = json!(1);
                state.servers.insert(id, view.clone());
                json!({ "server": view })
            }
            _ => panic!("unexpected request {method}"),
        })
    })
}

#[test]
fn a_vault_document_and_a_universe_that_uses_it_are_applied_and_applied_again_without_a_write() {
    let runtime = vault_runtime();
    let directory = runtime.directory.path();
    std::fs::write(
        directory.join("vault.yaml"),
        r#"
schemaVersion: 1
kind: vault
handle: research-shared
displayName: Research shared
providers:
  - providerId: openai
    config: { type: modelApiKey }
    secretFrom: { env: OPENAI_KEY }
credentials:
  - credentialId: tracker-token
    audience: https://tracker.example.com
    secretFrom: { env: TRACKER_TOKEN }
"#,
    )
    .unwrap();
    std::fs::write(
        directory.join("universe.yaml"),
        r#"
schemaVersion: 1
kind: universe
handle: research
vaults: [research-shared]
mcpServers:
  - serverId: tracker
    serverUrl: https://tracker.example.com/mcp
    defaultServerLabel: tracker
    headers:
      x-api-key: { type: credential, credentialId: tracker-token }
"#,
    )
    .unwrap();
    let secrets = [
        ("TRACKER_TOKEN", "tracker-secret"),
        ("OPENAI_KEY", "sk-secret"),
    ];
    let text = |output: &Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let writes = |runtime: &Runtime| {
        runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| {
                let method = request["method"].as_str().unwrap();
                (method.ends_with("/put") || method.ends_with("/create"))
                    && request["params"]["dryRun"] != json!(true)
            })
            .map(|request| request["method"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    // The universe document comes first on the command line; the vault
    // document is still planned and applied first.
    let documents = ["config", "apply", "-f", "universe.yaml", "-f", "vault.yaml"];

    let planned = run_documents(
        &runtime,
        &["config", "diff", "-f", "universe.yaml", "-f", "vault.yaml"],
        &secrets,
    );
    assert_eq!(planned.status.code(), Some(2), "{}", text(&planned));
    let plan = text(&planned);
    for line in [
        "vault research-shared",
        "create      vault/research-shared",
        "create      credentials/tracker-token",
        "create      providers/model:openai",
        "create      universe/research",
        "create      mcpServers/tracker: credentials/tracker-token from vault research-shared",
    ] {
        assert!(plan.contains(line), "missing {line:?} in:\n{plan}");
    }
    assert!(
        plan.find("vault research-shared").unwrap() < plan.find("universe research").unwrap(),
        "{plan}"
    );
    assert!(writes(&runtime).is_empty());

    let applied = run_documents(&runtime, &documents, &secrets);
    assert!(applied.status.success(), "{}", text(&applied));
    assert_eq!(
        writes(&runtime),
        [
            "deployment/vaults/create",
            "credentials/put",
            "providers/put",
            "deployment/universes/create",
            "mcp/servers/put",
        ]
    );
    // The vault's contents are written to the vault, by its UUID once it
    // exists. A document only ever lists and declares them.
    for request in runtime.requests.lock().unwrap().iter() {
        let method = request["method"].as_str().unwrap();
        if method.starts_with("vault/") {
            assert!(
                [
                    "credentials/list",
                    "credentials/put",
                    "providers/list",
                    "providers/put",
                ]
                .contains(&method),
                "{method}"
            );
        }
        if method.starts_with("vault/")
            && method.ends_with("/put")
            && request["params"]["dryRun"] != json!(true)
        {
            assert_eq!(request["vault"], SHARED_VAULT, "{request}");
            assert_eq!(request["universe"], Value::Null, "{request}");
        }
    }
    let report = text(&applied);
    assert!(!report.contains("tracker-secret") && !report.contains("sk-secret"));

    // Applying again changes nothing: the server's header took over the
    // vault the runtime found, and the vault provider keeps its default.
    let again = run_documents(&runtime, &documents, &secrets);
    assert!(again.status.success(), "{}", text(&again));
    assert_eq!(writes(&runtime).len(), 5, "{}", text(&again));
    let quiet = run_documents(
        &runtime,
        &["config", "diff", "-f", "universe.yaml", "-f", "vault.yaml"],
        &secrets,
    );
    assert_eq!(quiet.status.code(), Some(0), "{}", text(&quiet));

    // The exports name the vault by handle and leave the own vault out.
    let exported = run_documents(
        &runtime,
        &[
            "--universe",
            "research",
            "config",
            "export",
            "--format",
            "json",
        ],
        &[],
    );
    assert!(exported.status.success(), "{}", text(&exported));
    let exported: Value = serde_json::from_slice(&exported.stdout).unwrap();
    assert_eq!(exported["vaults"], json!(["research-shared"]));
    assert_eq!(
        exported["mcpServers"][0]["headers"]["x-api-key"],
        json!({"type":"credential","credentialId":"tracker-token","vault":"research-shared"})
    );
    let exported = run_documents(
        &runtime,
        &[
            "config",
            "export",
            "--kind",
            "vault",
            "--vault",
            "research-shared",
            "--format",
            "json",
        ],
        &[],
    );
    assert!(exported.status.success(), "{}", text(&exported));
    let exported: Value = serde_json::from_slice(&exported.stdout).unwrap();
    assert_eq!(exported["kind"], "vault");
    assert_eq!(exported["handle"], "research-shared");
    assert_eq!(exported["credentials"][0]["credentialId"], "tracker-token");
    assert_eq!(exported["providers"][0]["providerId"], "model:openai");
    assert!(
        exported["providers"][0].get("bindable").is_none(),
        "a shared vault's default is not written: {exported}"
    );
}

#[test]
fn a_vault_document_refuses_a_brokered_credential_without_an_audience_before_any_call() {
    let runtime = vault_runtime();
    std::fs::write(
        runtime.directory.path().join("vault.yaml"),
        "schemaVersion: 1\nkind: vault\nhandle: research-shared\ncredentials:\n  - credentialId: tracker-token\n",
    )
    .unwrap();
    let refused = run_documents(&runtime, &["config", "diff", "-f", "vault.yaml"], &[]);
    assert!(!refused.status.success());
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(message.contains("credentials/tracker-token"), "{message}");
    assert!(message.contains("`audience`"), "{message}");
    assert!(
        runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request["method"] == "initialize")
    );
}

const OTHER_VAULT: &str = "00000000-0000-0000-0000-0000000000bb";

/// A universe that uses shared vaults, both of which hold `tracker-token`,
/// and an MCP server whose header was stored with the first vault. The
/// runtime refuses to detach a vault a header still refers to, and to store
/// a reference to a vault the universe does not use.
fn two_vault_runtime(attached: &[&str]) -> Runtime {
    let vaults = [
        (SHARED_VAULT, "research-shared"),
        (OTHER_VAULT, "other-shared"),
    ];
    let vault_id = move |name: &Value| {
        vaults
            .iter()
            .find(|(id, handle)| name == id || name == handle)
            .map(|(id, _)| (*id).to_owned())
    };
    let handle_of = move |id: &str| vaults.iter().find(|(vault, _)| *vault == id).unwrap().1;
    let mut attached: Vec<String> = attached.iter().map(|id| (*id).to_owned()).collect();
    let mut server = json!({
        "serverId": "tracker", "serverUrl": "https://tracker.example.com/mcp",
        "defaultServerLabel": "tracker", "execution": "runtime", "exposure": "inject",
        "approval": "never", "allowPrivateNetwork": false, "authPolicy": {"type": "none"},
        "status": "active",
        "headers": {"x-api-key": {"type": "credential", "credentialId": "tracker-token", "vault": SHARED_VAULT}},
        "revision": 1, "createdAtMs": 1, "updatedAtMs": 1,
    });
    let credential_view = |vault: &str| json!({"credentialId":"tracker-token","vault":vault,"providerId":"static","providerKind":"staticToken","exposure":"brokered","createdBy":{"kind":"local"},"audience":"https://tracker.example.com","hasSecret":true,"hasRefreshToken":false,"status":"active","leaseCount":0,"createdAtMs":1,"updatedAtMs":1});
    Runtime::start_api(move |method, params| {
        Ok(match method {
            "deployment/universes/read" => {
                json!({"universe": {"universeId":UNIVERSE,"handle":"research","createdAtMs":1,"sessions":0,"workspaces":0,"profiles":0,"blobBytes":0}})
            }
            "vaults/list" => {
                let mut listed = vec![
                    json!({"vaultId": UNIVERSE, "position": 0, "own": true, "credentials": [], "providers": []}),
                ];
                for (index, id) in attached.iter().enumerate() {
                    listed.push(json!({"vaultId": id, "position": index + 1, "own": false, "handle": handle_of(id), "credentials": [credential_view(id)], "providers": []}));
                }
                json!({ "vaults": listed })
            }
            "deployment/universes/vaults/put" => {
                let wanted: Vec<String> = params["vaults"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|name| vault_id(name).expect("a known vault"))
                    .collect();
                let used = server["headers"]["x-api-key"]["vault"].as_str().unwrap();
                if used != UNIVERSE && !wanted.iter().any(|id| id == used) {
                    return Err(
                        json!({"kind":"conflict","message":format!("vault {used} is still referenced by MCP server tracker")}),
                    );
                }
                attached = wanted;
                json!({ "vaults": [] })
            }
            "deployment/vaults/read" => match vault_id(&params["vault"]) {
                Some(id) => {
                    json!({"vault": {"vaultId": id, "handle": handle_of(&id), "metadata": {}, "universes": 1, "createdAtMs": 1, "updatedAtMs": 1}})
                }
                None => return Err(json!({"kind":"notFound","message":"unknown vault"})),
            },
            // The universe has nothing of its own; each shared vault holds
            // the credential.
            "credentials/list" if params["vault"] == UNIVERSE => json!({ "credentials": [] }),
            "credentials/list" => {
                json!({"credentials": [credential_view(&vault_id(&params["vault"]).unwrap())]})
            }
            "providers/list" => json!({ "providers": [] }),
            "mcp/servers/list" => json!({ "servers": [server] }),
            "mcp/servers/put" => {
                let mut header = params["server"]["headers"]["x-api-key"].clone();
                let vault = match header.get("vault") {
                    Some(name) => vault_id(name).unwrap(),
                    None => attached.first().cloned().unwrap(),
                };
                if !attached.contains(&vault) {
                    return Err(
                        json!({"kind":"invalidRequest","message":format!("vault {vault} is not attached")}),
                    );
                }
                header["vault"] = json!(vault);
                server["headers"]["x-api-key"] = header;
                server["revision"] = json!(server["revision"].as_u64().unwrap() + 1);
                json!({ "server": server })
            }
            _ => panic!("unexpected request {method}"),
        })
    })
}

fn tracker_document(vaults: Option<&str>, header_vault: Option<&str>) -> String {
    let mut document = "schemaVersion: 1\nkind: universe\nhandle: research\n".to_owned();
    if let Some(vaults) = vaults {
        document.push_str(&format!("vaults: {vaults}\n"));
    }
    let vault = header_vault.map_or(String::new(), |vault| format!(", vault: {vault}"));
    document.push_str(&format!(
        "mcpServers:\n  - serverId: tracker\n    serverUrl: https://tracker.example.com/mcp\n    defaultServerLabel: tracker\n    headers:\n      x-api-key: {{ type: credential, credentialId: tracker-token{vault} }}\n"
    ));
    document
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn a_vault_is_dropped_together_with_moving_its_last_reference_elsewhere() {
    let runtime = two_vault_runtime(&[SHARED_VAULT]);
    std::fs::write(
        runtime.directory.path().join("universe.yaml"),
        tracker_document(Some("[other-shared]"), Some("other-shared")),
    )
    .unwrap();
    let writes = |runtime: &Runtime| {
        runtime
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["method"].as_str().unwrap().ends_with("/put"))
            .map(|request| (request["method"].clone(), request["params"].clone()))
            .collect::<Vec<_>>()
    };

    let planned = run_documents(&runtime, &["config", "diff", "-f", "universe.yaml"], &[]);
    assert_eq!(planned.status.code(), Some(2), "{}", output_text(&planned));
    let plan = output_text(&planned);
    let before = plan
        .find("update      universeVaults/research: other-shared, keeping research-shared")
        .unwrap_or_else(|| panic!("{plan}"));
    let server = plan
        .find("update      mcpServers/tracker")
        .unwrap_or_else(|| panic!("{plan}"));
    let after = plan
        .find("update      universeVaults/research: other-shared; detaches research-shared")
        .unwrap_or_else(|| panic!("{plan}"));
    assert!(before < server && server < after, "{plan}");

    // The new vault is attached before the header moves to it, and the old
    // one detached once nothing refers to it.
    let applied = run_documents(&runtime, &["config", "apply", "-f", "universe.yaml"], &[]);
    assert!(applied.status.success(), "{}", output_text(&applied));
    let written = writes(&runtime);
    assert_eq!(
        written
            .iter()
            .map(|(method, _)| method.as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "deployment/universes/vaults/put",
            "mcp/servers/put",
            "deployment/universes/vaults/put"
        ],
        "{written:?}"
    );
    assert_eq!(
        written[0].1["vaults"],
        json!(["other-shared", SHARED_VAULT])
    );
    assert_eq!(written[2].1["vaults"], json!(["other-shared"]));

    // Applied again, nothing changes.
    let quiet = run_documents(&runtime, &["config", "diff", "-f", "universe.yaml"], &[]);
    assert_eq!(quiet.status.code(), Some(0), "{}", output_text(&quiet));
}

#[test]
fn a_reference_that_keeps_its_stored_vault_is_shown_with_that_vault() {
    // Both vaults hold the credential, and the lookup order now finds it
    // in the other vault first. A header that leaves its vault out keeps the
    // one it was stored with until it is written again, and the plan says
    // which.
    let runtime = two_vault_runtime(&[OTHER_VAULT, SHARED_VAULT]);
    std::fs::write(
        runtime.directory.path().join("universe.yaml"),
        tracker_document(None, None),
    )
    .unwrap();
    let planned = run_documents(
        &runtime,
        &["config", "diff", "--json", "-f", "universe.yaml"],
        &[],
    );
    assert_eq!(planned.status.code(), Some(0), "{}", output_text(&planned));
    let steps: Value = serde_json::from_slice(&planned.stdout).unwrap();
    let server = steps
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["section"] == "mcpServers")
        .unwrap();
    assert_eq!(server["action"], "unchanged", "{steps}");
    assert_eq!(
        server["message"], "credentials/tracker-token from vault research-shared",
        "{steps}"
    );
}

#[test]
fn a_direct_runtime_connection_refuses_templates() {
    let runtime = document_runtime();
    let directory = runtime.directory.path();
    std::fs::write(
        directory.join("template.yaml"),
        "schemaVersion: 1\nkind: template\nhandle: analyst-tools\nmcpServers:\n  - { serverId: runbooks, serverUrl: \"https://runbooks.example.com/mcp\", defaultServerLabel: runbooks }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("research.yaml"),
        "schemaVersion: 1\nkind: universe\nhandle: research\ntemplates: [analyst-tools]\n",
    )
    .unwrap();
    for (file, expected) in [
        ("template.yaml", "templates exist only in the Platform"),
        (
            "research.yaml",
            "universe research: `templates` is Platform configuration",
        ),
    ] {
        let output = run_documents(&runtime, &["config", "diff", "-f", file], &[]);
        assert!(!output.status.success());
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(message.contains(expected), "{message}");
    }
    // Nothing of either document was read or written.
    let requests = runtime.requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|request| request["method"] == "initialize"),
        "{requests:?}"
    );
}

/// A workspace held by the workspace fixture: its view and the manifests
/// of its snapshots.
#[derive(Default)]
struct WorkspaceFixture {
    views: std::collections::BTreeMap<String, Value>,
    snapshots: std::collections::BTreeMap<String, Value>,
    blobs: std::collections::BTreeSet<String>,
    created: Vec<Value>,
    commits: usize,
    /// Moves of a head refused because another writer moved it first.
    conflicts: usize,
}

fn blob_ref(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

fn workspace_view(id: &str, name: &str, head: &str, revision: u64) -> Value {
    json!({
        "workspaceId": id, "displayName": name, "headSnapshotRef": head,
        "files": 0, "bytes": 0, "revision": revision, "createdAtMs": 1, "updatedAtMs": 1,
    })
}

/// A universe document declares workspaces: a missing one is created with
/// its files and an existing one keeps its name. A managed workspace's head
/// is replaced by its files, retried when another writer moved the head
/// first, and an existing open workspace is never touched.
#[test]
fn a_document_replaces_a_managed_workspace_and_seeds_an_open_one_once() {
    use base64::Engine as _;
    let outside = blob_ref(b"kept");
    let empty = blob_ref(b"empty manifest");
    let first_head = blob_ref(b"first head");
    let state = Arc::new(Mutex::new(WorkspaceFixture::default()));
    {
        let mut state = state.lock().unwrap();
        state.blobs.insert(outside.clone());
        state.snapshots.insert(
            empty.clone(),
            json!({ "schema_version": "lightspeed.vfs.snapshot.v1", "root": { "entries": {} }, "totals": { "files": 0, "bytes": 0 } }),
        );
        state.snapshots.insert(
            first_head.clone(),
            json!({
                "schema_version": "lightspeed.vfs.snapshot.v1",
                "root": { "entries": { "outside.md": { "kind": "file", "blob_ref": outside, "size_bytes": 4, "executable": false } } },
                "totals": { "files": 1, "bytes": 4 },
            }),
        );
        state.views.insert(
            "team-docs".to_owned(),
            workspace_view("team-docs", "Docs", &first_head, 3),
        );
        state.views.insert(
            "notes".to_owned(),
            workspace_view("notes", "Notes", &first_head, 7),
        );
    }
    let fixture = state.clone();
    let runtime = Runtime::start_api(move |method, params| {
        let mut guard = fixture.lock().unwrap();
        let state = &mut *guard;
        let workspace_id = params["workspaceId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        Ok(match method {
            "deployment/universes/read" => json!({
                "universe": {"universeId": "00000000-0000-0000-0000-000000000001", "handle": "research", "createdAtMs": 1, "sessions": 0, "workspaces": 1, "profiles": 0, "blobBytes": 0},
            }),
            "vfs/workspaces/read" => match state.views.get(&workspace_id) {
                Some(view) => json!({ "workspace": view }),
                None => {
                    return Err(json!({ "kind": "notFound", "message": "no such workspace" }));
                }
            },
            "vfs/workspaces/create" => {
                state.created.push(params.clone());
                let view = workspace_view(
                    &workspace_id,
                    params["displayName"].as_str().unwrap_or(&workspace_id),
                    params["snapshotRef"].as_str().unwrap_or(&empty),
                    0,
                );
                state.views.insert(workspace_id, view.clone());
                json!({ "workspace": view })
            }
            "vfs/snapshots/read" => {
                let reference = params["snapshotRef"].as_str().unwrap();
                let manifest = state.snapshots[reference].clone();
                json!({ "snapshotRef": reference, "manifest": manifest, "files": manifest["totals"]["files"], "bytes": manifest["totals"]["bytes"] })
            }
            "blobs/has" => {
                let refs: Vec<String> = match &params["blobRefs"] {
                    Value::Array(refs) => refs
                        .iter()
                        .map(|r| r.as_str().unwrap().to_owned())
                        .collect(),
                    Value::String(single) => vec![single.clone()],
                    other => panic!("blobRefs {other}"),
                };
                json!({ "blobs": refs.iter().map(|r| json!({ "blobRef": r, "exists": state.blobs.contains(r) })).collect::<Vec<_>>() })
            }
            "blobs/put" => {
                let mut stored = Vec::new();
                for blob in params["blobs"].as_array().unwrap() {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(blob["bytesBase64"].as_str().unwrap())
                        .unwrap();
                    let reference = blob_ref(&bytes);
                    state.blobs.insert(reference.clone());
                    stored.push(json!({ "blobRef": reference, "bytes": bytes.len() }));
                }
                json!({ "blobs": stored })
            }
            "vfs/snapshots/commit" => {
                let manifest = params["manifest"].clone();
                let text = manifest.to_string();
                // Every file's blob is uploaded before the commit.
                for (index, _) in text.match_indices("\"blob_ref\":\"") {
                    let reference = &text[index + 12..index + 12 + 71];
                    assert!(
                        state.blobs.contains(reference),
                        "{reference} is not uploaded"
                    );
                }
                state.commits += 1;
                let reference = blob_ref(text.as_bytes());
                state.snapshots.insert(reference.clone(), manifest.clone());
                json!({ "snapshotRef": reference, "files": manifest["totals"]["files"], "bytes": manifest["totals"]["bytes"] })
            }
            "vfs/workspaces/update" => {
                let view = state.views.get_mut(&workspace_id).unwrap();
                let revision = view["revision"].as_u64().unwrap();
                // Another writer moves the head first, once.
                if state.conflicts == 0 {
                    view["revision"] = json!(revision + 1);
                    state.conflicts += 1;
                    return Err(json!({ "kind": "conflict", "message": "the workspace moved" }));
                }
                assert_eq!(params["expectedRevision"], json!(revision));
                view["headSnapshotRef"] = params["snapshotRef"].clone();
                view["revision"] = json!(revision + 1);
                json!({ "workspace": view })
            }
            _ => panic!("unexpected request {method}"),
        })
    });
    let directory = runtime.directory.path();
    std::fs::create_dir_all(directory.join("guides")).unwrap();
    std::fs::write(directory.join("guides/start.md"), "hello\n").unwrap();
    std::fs::write(
        directory.join("research.yaml"),
        r#"
schemaVersion: 1
kind: universe
handle: research
workspaces:
  - workspaceId: team-docs
    displayName: Team docs
    contents: managed
    files:
      - { path: README.md, content: "hello\n" }
      - { path: docs/guides, from: guides }
  - workspaceId: notes
    files:
      - { path: README.md, content: "seed\n" }
  - workspaceId: fresh
    displayName: Fresh
    files:
      - { path: README.md, content: "seed\n" }
  - workspaceId: bare
"#,
    )
    .unwrap();
    let text = |output: &Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let diff = run_documents(&runtime, &["config", "diff", "-f", "research.yaml"], &[]);
    assert_eq!(diff.status.code(), Some(2), "{}", text(&diff));
    // An existing open workspace is unchanged, which the diff counts and does not list.
    for line in [
        "1 unchanged",
        "update      workspaces/team-docs (files)",
        "create      workspaces/fresh",
        "create      workspaces/bare",
    ] {
        assert!(text(&diff).contains(line), "{line}: {}", text(&diff));
    }
    assert!(!text(&diff).contains("workspaces/notes"), "{}", text(&diff));
    let applied = run_documents(&runtime, &["config", "apply", "-f", "research.yaml"], &[]);
    assert!(applied.status.success(), "{}", text(&applied));
    {
        let state = state.lock().unwrap();
        // A missing workspace is created with its seed files, or empty.
        assert_eq!(state.created.len(), 2, "{:?}", state.created);
        let fresh = &state.created[0];
        assert_eq!(
            (&fresh["workspaceId"], &fresh["displayName"]),
            (&json!("fresh"), &json!("Fresh"))
        );
        let seeded = fresh["snapshotRef"].as_str().unwrap();
        assert_eq!(
            state.snapshots[seeded]["root"]["entries"]["README.md"]["blob_ref"],
            json!(blob_ref(b"seed\n"))
        );
        assert_eq!(state.created[1], json!({ "workspaceId": "bare" }));
        // The open workspace keeps its head, and the managed one its name.
        assert_eq!(state.views["notes"]["headSnapshotRef"], json!(first_head));
        assert_eq!(state.views["team-docs"]["displayName"], "Docs");
        // One head replaced, read again after the conflict; two commits.
        assert_eq!((state.conflicts, state.commits), (1, 2));
        let head = state.views["team-docs"]["headSnapshotRef"]
            .as_str()
            .unwrap();
        let entries = &state.snapshots[head]["root"]["entries"];
        // The files are the whole workspace: what else it held is gone.
        assert!(entries.get("outside.md").is_none(), "{entries}");
        assert_eq!(
            entries["README.md"]["blob_ref"],
            json!(blob_ref(b"hello\n"))
        );
        assert_eq!(
            entries["docs"]["entries"]["guides"]["entries"]["start.md"]["size_bytes"],
            6
        );
        assert_eq!(state.snapshots[head]["totals"]["files"], 2);
    }
    // Applied again, nothing is written.
    let again = run_documents(&runtime, &["config", "diff", "-f", "research.yaml"], &[]);
    assert_eq!(again.status.code(), Some(0), "{}", text(&again));
    let again = run_documents(&runtime, &["config", "apply", "-f", "research.yaml"], &[]);
    assert!(again.status.success(), "{}", text(&again));
    assert_eq!(state.lock().unwrap().commits, 2);
}
