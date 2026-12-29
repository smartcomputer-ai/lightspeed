//! Commands on machines behind a data route. Most machines here are scripted, because
//! what matters is when they are dialed and asked; one is a real daemon.

use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use environments::{
    BeginCloseEnvironment, EnvironmentCloseReason, InMemoryEnvironmentRegistryStore,
    ObservedTarget, PowerState, RecordTargetObservation, TargetPhase,
};
use futures_util::{SinkExt as _, StreamExt as _};
use harness::{BlobRef, PromiseId, ToolName, storage::InMemoryBlobStore};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{
    self,
    handshake::server::{ErrorResponse, Request as Upgrade, Response as Upgraded},
};

use super::{
    super::tests::{
        granted, machine, open_test_environment, per_call_request,
        register_test_environment_provider, test_resolver, visible_tool_result_ref,
    },
    *,
};
use crate::environments::gateway::{EnvironmentGatewayClientConfig, NO_WAKE_HEADER};

const MACHINE: &str = "machine";
const PATIENT: Duration = Duration::from_secs(30);

/// One request as a machine got it.
#[derive(Clone, Debug)]
struct Asked {
    environment: String,
    /// Counts the connections of the whole route, from 1.
    connection: usize,
    method: String,
    params: Value,
}

enum Reply {
    Ok(Value),
    Error(ProtocolError),
    /// The connection ends without an answer.
    HangUp,
}

/// The data routes of scripted machines.
#[derive(Default)]
struct Route {
    /// A dial that may wake a machine wakes all of them.
    asleep: AtomicBool,
    connections: Mutex<usize>,
    asked: Mutex<Vec<Asked>>,
}

impl Route {
    fn connections(&self) -> usize {
        *self.connections.lock().unwrap()
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }

    fn asked_for(&self, method: &str) -> Vec<Asked> {
        let mut asked = self.asked();
        asked.retain(|request| request.method == method);
        asked
    }

    #[allow(clippy::result_large_err)]
    async fn serve_connection(
        &self,
        socket: tokio::net::TcpStream,
        script: impl Fn(&Asked) -> Reply,
    ) {
        use environment_protocol::jsonrpc;
        let mut environment = String::new();
        let accepted = tokio_tungstenite::accept_hdr_async(
            socket,
            |upgrade: &Upgrade, response: Upgraded| -> Result<Upgraded, ErrorResponse> {
                let path = upgrade.uri().path();
                environment = path.rsplit('/').next().unwrap_or_default().to_owned();
                if upgrade.headers().contains_key(NO_WAKE_HEADER)
                    && self.asleep.load(Ordering::SeqCst)
                {
                    let mut refused = ErrorResponse::new(None);
                    *refused.status_mut() = http::StatusCode::PRECONDITION_FAILED;
                    return Err(refused);
                }
                self.asleep.store(false, Ordering::SeqCst);
                Ok(response)
            },
        )
        .await;
        let Ok(mut socket) = accepted else {
            return;
        };
        let connection = {
            let mut connections = self.connections.lock().unwrap();
            *connections += 1;
            *connections
        };
        while let Some(Ok(message)) = socket.next().await {
            let Ok(jsonrpc::Message::Request(request)) = message
                .to_text()
                .map_or_else(|_| jsonrpc::parse(""), jsonrpc::parse)
            else {
                continue;
            };
            let result = if request.method == "initialize" {
                Ok(handshake())
            } else {
                let asked = Asked {
                    environment: environment.clone(),
                    connection,
                    method: request.method,
                    params: request.params,
                };
                self.asked.lock().unwrap().push(asked.clone());
                match script(&asked) {
                    Reply::Ok(value) => Ok(value),
                    Reply::Error(error) => Err(error),
                    Reply::HangUp => return,
                }
            };
            let response = jsonrpc::Response::from_result(request.id, result);
            let text = tungstenite::Message::Text(response.to_text().into());
            if socket.send(text).await.is_err() {
                return;
            }
        }
    }
}

fn handshake() -> Value {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../../environments/environment-protocol/fixtures/data/initialize.json"
    ))
    .expect("the fixture");
    fixture["response"].clone()
}

/// The tools of a session, with everything they use replaced by something local.
struct Bench {
    blobs: Arc<InMemoryBlobStore>,
    registry: Arc<InMemoryEnvironmentRegistryStore>,
    tools: SessionTools,
}

impl Bench {
    /// Tools whose environments are all behind `base_url`.
    async fn new(base_url: String, environments: &[&str]) -> Self {
        let registry = Arc::new(InMemoryEnvironmentRegistryStore::new());
        register_test_environment_provider(&registry, "allowed").await;
        for environment in environments {
            open_test_environment(&registry, environment, "allowed", 10).await;
        }
        let blobs = Arc::new(InMemoryBlobStore::new());
        let tools = SessionTools::new(
            blobs.clone(),
            Arc::new(vfs::InMemoryWorkspaceStore::default()),
        )
        .with_environment_resolver(test_resolver(registry.clone()))
        .with_environment_gateway(EnvironmentGatewayClientConfig::new(base_url, "test"));
        Self {
            blobs,
            registry,
            tools,
        }
    }

    async fn scripted(
        environments: &[&str],
        script: impl Fn(&Asked) -> Reply + Clone + Send + Sync + 'static,
    ) -> (Self, Arc<Route>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let route = Arc::new(Route::default());
        let served = route.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (route, script) = (served.clone(), script.clone());
                tokio::spawn(async move { route.serve_connection(socket, script).await });
            }
        });
        (Self::new(base_url, environments).await, route)
    }

    async fn watch(&self, commands: &[u64], window: Duration) -> WatchCommandsActivityResult {
        self.tools
            .watch_commands(
                WatchCommandsActivityRequest {
                    environment_id: MACHINE.to_owned(),
                    commands: commands.iter().copied().map(watched).collect(),
                },
                window,
            )
            .await
            .expect("watch commands")
    }

    async fn stop(&self, command: u64) -> Result<(), CoreAgentIoError> {
        self.stop_because(command, CommandStop::Cancelled).await
    }

    async fn stop_because(
        &self,
        command: u64,
        reason: CommandStop,
    ) -> Result<(), CoreAgentIoError> {
        self.tools
            .stop_command(StopCommandActivityRequest {
                environment_id: MACHINE.to_owned(),
                process_id: format!("cmd-{command}"),
                reason,
            })
            .await
    }

    async fn text(&self, reference: &BlobRef) -> String {
        self.blobs.read_text(reference).await.expect("stored text")
    }

    /// What the model sees of a result.
    async fn visible(&self, result: &ToolInvocationResult) -> String {
        self.text(&visible_tool_result_ref(result)).await
    }

    /// The reason a command failed for, after checking that it reads as a failure.
    async fn lost_because(&self, ended: &EndedCommand) -> String {
        let PromiseResolution::Failed {
            error_ref: Some(error_ref),
            summary: Some(summary),
        } = &ended.resolution
        else {
            panic!("a lost result never counts as a success: {ended:?}");
        };
        let reason = summary
            .strip_prefix("ended without a result: ")
            .expect("the summary says that there is no result");
        assert_eq!(
            self.text(error_ref).await,
            format!("The result of this command is lost: {reason}.")
        );
        reason.to_owned()
    }

    /// A call of one of the command tools, with the facts about the session's commands.
    async fn command_call(
        &self,
        tool: &str,
        arguments: Value,
        commands: Vec<SessionCommand>,
    ) -> harness::ToolInvocationCallRequest {
        let arguments = serde_json::to_vec(&arguments).unwrap();
        let id = match tool {
            "exec_command" => "env.run_process",
            _ => harness::CONTINUE_PROCESS_TOOL_ID,
        };
        let mut request = per_call_request(id, &arguments, &[]);
        request.call.tool_name = ToolName::new(tool);
        request.call.arguments_ref = self.blobs.put_bytes(arguments).await.unwrap();
        request.call.commands = commands;
        request.environment = machine(MACHINE);
        request.environment_use = granted(harness::EnvironmentAccess::Exec);
        request
    }

    async fn close_machine(&self) {
        self.registry
            .begin_close_environment(BeginCloseEnvironment {
                environment_id: EnvironmentId::new(MACHINE),
                reason: EnvironmentCloseReason::Requested,
                at_ms: 20,
            })
            .await
            .expect("close the environment");
    }

    async fn observe_power(&self, power: PowerState, at_ms: i64) {
        self.registry
            .record_target_observation(RecordTargetObservation {
                environment_id: EnvironmentId::new(MACHINE),
                provider_target_id: None,
                observed: ObservedTarget {
                    phase: TargetPhase::Active,
                    power: Some(power),
                    message: None,
                    mounts: Vec::new(),
                    network: None,
                    observed_at_ms: at_ms,
                },
                public_endpoint: None,
                ingress_access: None,
                observed_at_ms: at_ms,
            })
            .await
            .expect("record the power");
    }
}

fn watched(number: u64) -> WatchedCommand {
    WatchedCommand {
        promise_id: PromiseId::from_number(number),
        process_id: format!("cmd-{number}"),
    }
}

fn command(number: u64, environment: &str, status: PromiseStatus) -> SessionCommand {
    SessionCommand {
        promise_id: PromiseId::from_number(number),
        environment_id: EnvironmentId::new(environment),
        process_id: format!("cmd-{number}"),
        command: format!("make target-{number}"),
        status,
        payload_ref: None,
        error_ref: None,
        summary: None,
    }
}

/// A page with all of `stdout`, from a command that ended with `code` or still runs.
fn page(stdout: &str, code: Option<i32>) -> Value {
    let mut page = json!({
        "output": {
            "chunks": [{"offset": 0, "stream": "stdout", "data": BASE64.encode(stdout)}],
            "next": stdout.len(),
            "end": stdout.len(),
        },
        "state": "running",
        "pid": 4242,
    });
    if let Some(code) = code {
        page["state"] = json!("exited");
        page["exit"] = json!({"kind": "code", "code": code});
    }
    page
}

fn exited(process_id: &str) -> Value {
    json!({"kind": "exited", "processId": process_id, "exit": {"kind": "code", "code": 0}})
}

/// `process/wait` answered with `entry` for every command that it names.
fn answer_wait(asked: &Asked, entry: impl Fn(&str) -> Value) -> Reply {
    let entries = asked.params["processIds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| entry(id.as_str().unwrap()))
        .collect::<Vec<_>>();
    Reply::Ok(json!({ "processes": entries }))
}

/// Pass the pauses between two looks at a machine without sitting through them.
async fn hurry<T>(work: impl std::future::Future<Output = T>) -> T {
    tokio::pin!(work);
    loop {
        tokio::select! {
            done = &mut work => return done,
            () = tokio::time::sleep(Duration::from_millis(50)) => {
                tokio::time::pause();
                tokio::time::advance(UNREACHABLE_PAUSE).await;
                tokio::time::resume();
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test(flavor = "current_thread")]
async fn the_end_of_one_command_is_stored_and_its_output_stays_for_the_next_reader() {
    use environment_daemon::{DaemonRuntime, config::DaemonConfig, server::serve_stream};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let daemon = DaemonRuntime::new(DaemonConfig {
        listen: None,
        cwd: root.clone(),
        fs_root: root.clone(),
        state_dir: root.join("state"),
        read_only_fs: false,
        registration: None,
        scrubbed_env: Vec::new(),
    })
    .expect("a daemon");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve_stream(daemon.clone(), socket));
        }
    });
    let bench = Bench::new(base_url, &[MACHINE]).await;
    let machine = bench
        .tools
        .connect_to_command(&EnvironmentId::new(MACHINE), DialPower::Wake)
        .await
        .unwrap()
        .expect("a connection");
    for (process_id, script) in [
        ("cmd-1", "printf out; printf err >&2; exit 3"),
        ("cmd-2", "exec sleep 60"),
    ] {
        let start = serde_json::from_value(json!({
            "processId": process_id,
            "command": {"argv": ["/bin/sh", "-c", script], "input": {"kind": "none"}},
        }))
        .unwrap();
        machine.client().start_process(&start).await.unwrap();
    }

    let ended = bench.watch(&[1, 2], PATIENT).await.ended;

    assert_eq!(ended.len(), 1, "the other one still runs: {ended:?}");
    assert_eq!(ended[0].promise_id, PromiseId::from_number(1));
    let PromiseResolution::Resolved {
        payload_ref: Some(payload_ref),
        summary: Some(summary),
    } = &ended[0].resolution
    else {
        panic!("an exit code is a result: {ended:?}");
    };
    assert_eq!(summary, "finished with exit code 3");
    let payload = bench.blobs.read_bytes(payload_ref).await.unwrap();
    let stored = command_payload_text(&payload).expect("the result of a command");
    for part in ["out", "err", "[exited with code 3]"] {
        assert!(stored.contains(part), "{stored}");
    }

    // Asking again finds the same end, and a call of the model still gets the output.
    assert_eq!(bench.watch(&[1], PATIENT).await.ended, ended);
    let call = bench
        .command_call(
            "write_stdin",
            json!({"promise": "promise_1"}),
            vec![command(1, MACHINE, PromiseStatus::Pending)],
        )
        .await;
    let read = bench.tools.invoke_call(call).await.unwrap();
    let visible = bench.visible(&read).await;
    assert!(
        visible.contains("out") && visible.contains("err"),
        "{visible}"
    );
    assert_eq!(
        read.effects.len(),
        1,
        "this call settles the promise as well"
    );

    assert_eq!(
        bench.watch(&[2], Duration::from_millis(200)).await,
        WatchCommandsActivityResult::default()
    );
    bench.stop(2).await.unwrap();
    let stopped = bench.watch(&[2], PATIENT).await.ended;
    assert!(
        matches!(&stopped[0].resolution, PromiseResolution::Resolved { summary: Some(summary), .. }
            if summary == "was stopped"),
        "{stopped:?}"
    );
    bench.stop(2).await.expect("stopping twice does nothing");
}

#[tokio::test(flavor = "current_thread")]
async fn a_command_whose_result_the_machine_lost_fails_with_the_reason() {
    let (bench, route) = Bench::scripted(&[MACHINE], |asked| match asked.method.as_str() {
        "process/wait" => answer_wait(asked, |id| {
            let reason = match id {
                "cmd-1" => NotFoundReason::DaemonRestarted,
                "cmd-2" => NotFoundReason::Expired,
                // It is gone by the time somebody reads it.
                "cmd-4" => return exited(id),
                _ => {
                    return json!({"kind": "error", "processId": id,
                        "error": ProtocolError::not_found("unknown process")});
                }
            };
            json!({"kind": "error", "processId": id,
                "error": ProtocolError::not_found_because(reason, "gone")})
        }),
        "process/read" => Reply::Error(ProtocolError::not_found_because(
            NotFoundReason::Expired,
            "gone",
        )),
        other => panic!("unexpected {other}"),
    })
    .await;

    let ended = bench.watch(&[1, 2, 3, 4], PATIENT).await.ended;

    assert_eq!(
        ended
            .iter()
            .map(|ended| &ended.promise_id)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4]
            .map(PromiseId::from_number)
            .iter()
            .collect::<Vec<_>>()
    );
    for (ended, expected) in ended.iter().zip([
        "the environment restarted while it was running",
        "it ended long ago",
        "the environment does not know it",
        "it ended long ago",
    ]) {
        let reason = bench.lost_because(ended).await;
        assert!(reason.contains(expected), "{reason}");
    }
    assert_eq!(route.connections(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn commands_end_with_their_environment_and_nobody_dials_it() {
    let (bench, route) = Bench::scripted(&[MACHINE], |asked| panic!("unexpected {asked:?}")).await;
    bench.close_machine().await;
    let ended = bench.watch(&[1, 2], PATIENT).await.ended;
    assert_eq!(ended.len(), 2);
    for ended in &ended {
        assert_eq!(
            bench.lost_because(ended).await,
            "its environment was closed"
        );
    }
    bench.stop(1).await.expect("nothing runs there any more");
    assert_eq!(route.connections(), 0);

    let (bench, route) = Bench::scripted(&[], |asked| panic!("unexpected {asked:?}")).await;
    let ended = bench.watch(&[1], PATIENT).await.ended;
    assert_eq!(
        bench.lost_because(&ended[0]).await,
        "its environment no longer exists"
    );
    bench.stop(1).await.expect("nothing runs there any more");
    assert_eq!(route.connections(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn watching_leaves_a_sleeping_machine_asleep_and_notices_that_it_woke_up() {
    let (bench, route) = Bench::scripted(&[MACHINE], |asked| match asked.method.as_str() {
        "process/wait" => answer_wait(asked, exited),
        "process/read" => Reply::Ok(page("done", Some(0))),
        other => panic!("unexpected {other}"),
    })
    .await;
    route.asleep.store(true, Ordering::SeqCst);
    // What was last seen of the power lags behind in either direction.
    for power in [PowerState::Running, PowerState::Paused] {
        bench.observe_power(power, 20).await;
        assert_eq!(
            bench.watch(&[1], Duration::from_millis(100)).await,
            WatchCommandsActivityResult::default()
        );
        for reason in [CommandStop::Repeated, CommandStop::CallGivenUp] {
            bench
                .stop_because(1, reason)
                .await
                .expect("nothing runs on a machine that sleeps");
        }
        assert!(route.asleep.load(Ordering::SeqCst), "still asleep");
        assert_eq!(route.connections(), 0);
    }

    bench
        .tools
        .connect_to_command(&EnvironmentId::new(MACHINE), DialPower::Wake)
        .await
        .unwrap()
        .expect("a tool call wakes the machine");
    let ended = bench.watch(&[1], PATIENT).await.ended;
    assert_eq!(ended.len(), 1);
    assert_eq!(
        route.connections(),
        1,
        "the connection that woke it is shared"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_watch_that_loses_its_machine_asks_again_on_a_new_connection() {
    let (bench, route) = Bench::scripted(&[MACHINE], |asked| {
        match (asked.connection, asked.method.as_str()) {
            (2, "process/wait") | (3, "process/wait") => answer_wait(asked, exited),
            (3, "process/read") => Reply::Ok(page("done", Some(0))),
            // The first one is lost while waiting, the second one while reading.
            _ => Reply::HangUp,
        }
    })
    .await;

    let ended = hurry(bench.watch(&[1], PATIENT)).await.ended;

    assert!(
        matches!(ended[0].resolution, PromiseResolution::Resolved { .. }),
        "{ended:?}"
    );
    assert_eq!(route.connections(), 3);
}

#[tokio::test(flavor = "current_thread")]
async fn more_commands_than_one_request_can_name_are_all_looked_at() {
    let last = u64::from(MAX_WAIT_PROCESSES) + 1;
    let (bench, route) = Bench::scripted(&[MACHINE], move |asked| match asked.method.as_str() {
        "process/wait" => answer_wait(asked, |id| {
            if id == format!("cmd-{last}") {
                exited(id)
            } else {
                json!({"kind": "running", "processId": id})
            }
        }),
        "process/read" => Reply::Ok(page("done", Some(0))),
        other => panic!("unexpected {other}"),
    })
    .await;

    let ended = bench
        .watch(&(1..=last).collect::<Vec<_>>(), PATIENT)
        .await
        .ended;

    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].promise_id, PromiseId::from_number(last));
    let waits = route.asked_for("process/wait");
    assert_eq!(waits.len(), 2);
    for wait in waits {
        assert_eq!(
            wait.params["waitMs"], 0,
            "nobody waits for one part of them"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_stop_reaches_the_machine_or_is_tried_again() {
    let (bench, route) = Bench::scripted(&[MACHINE], |asked| {
        assert_eq!(asked.method, "process/terminate");
        match (asked.connection, asked.params["processId"].as_str()) {
            (1, Some("cmd-1")) => Reply::Error(ProtocolError::not_found("unknown process")),
            (1, _) => Reply::HangUp,
            _ => Reply::Ok(json!({})),
        }
    })
    .await;

    bench.stop(1).await.expect("an unknown command is stopped");
    assert!(matches!(
        bench.stop(2).await,
        Err(CoreAgentIoError::Retryable { .. })
    ));
    bench.stop(2).await.expect("the next attempt dials again");

    assert_eq!(route.connections(), 2);
    assert_eq!(
        route.asked()[2].params,
        json!({"processId": "cmd-2", "signal": "terminate"})
    );
}

/// The worker that makes a call hears late that it was given up.
#[tokio::test(flavor = "current_thread")]
async fn a_command_that_turns_up_after_its_call_was_given_up_is_stopped() {
    let (bench, route) = Bench::scripted(&[MACHINE], {
        let started = Arc::new(AtomicBool::new(false));
        move |_| {
            if started.swap(true, Ordering::SeqCst) {
                Reply::Ok(json!({}))
            } else {
                Reply::Error(ProtocolError::not_found("unknown process"))
            }
        }
    })
    .await;
    bench
        .stop_because(1, CommandStop::CallGivenUp)
        .await
        .expect("stopped");
    assert_eq!(route.asked_for("process/terminate").len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn a_command_can_only_be_continued_on_the_machine_of_the_session() {
    let (bench, route) =
        Bench::scripted(&[MACHINE, "other"], |asked| match asked.method.as_str() {
            "process/write" => Reply::Ok(json!({"acceptedBytes": 2})),
            "process/read" => Reply::Ok(page("answer", None)),
            other => panic!("unexpected {other}"),
        })
        .await;
    let mut call = bench
        .command_call(
            "write_stdin",
            json!({"promise": "promise_2", "chars": "y\n", "yield_time_ms": 0}),
            vec![
                command(1, "other", PromiseStatus::Pending),
                command(2, MACHINE, PromiseStatus::Pending),
            ],
        )
        .await;
    let result = bench.tools.invoke_call(call.clone()).await.unwrap();
    let visible = bench.visible(&result).await;
    assert_eq!(result.status, ToolCallStatus::Succeeded, "{visible}");
    assert!(
        visible.contains("answer") && visible.contains("promise_2"),
        "{visible}"
    );
    assert!(!visible.contains("cmd-2"), "{visible}");
    for asked in route.asked() {
        assert_eq!(asked.environment, MACHINE);
        assert_eq!(asked.params["processId"], "cmd-2");
    }

    let before = route.asked().len();
    let exec = granted(harness::EnvironmentAccess::Exec);
    for (moved_to, access, expected) in [
        (machine("other"), exec, "has moved"),
        (None, None, "has moved"),
        (
            machine(MACHINE),
            granted(harness::EnvironmentAccess::Edit),
            "requires exec access",
        ),
    ] {
        call.environment = moved_to;
        call.environment_use = access;
        let refused = bench.tools.invoke_call(call.clone()).await.unwrap();
        assert_eq!(refused.status, ToolCallStatus::Failed);
        let visible = bench.visible(&refused).await;
        assert!(visible.contains(expected), "{visible}");
    }
    assert_eq!(route.asked().len(), before);
}

#[tokio::test(flavor = "current_thread")]
async fn a_command_that_ended_is_answered_from_what_was_stored() {
    let (bench, route) = Bench::scripted(&[MACHINE], |asked| panic!("unexpected {asked:?}")).await;
    let payload_ref = bench
        .blobs
        .put_bytes(
            serde_json::to_vec(&json!({
                "status": "succeeded", "promise": null, "exit_code": 0,
                "stdout": "built\n", "stderr": "",
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let error_ref = bench
        .blobs
        .put_bytes(b"The result of this command is lost: it is.".to_vec())
        .await
        .unwrap();
    let commands = vec![
        SessionCommand {
            payload_ref: Some(payload_ref.clone()),
            summary: Some("finished with exit code 0".to_owned()),
            ..command(1, MACHINE, PromiseStatus::Resolved)
        },
        SessionCommand {
            error_ref: Some(error_ref.clone()),
            summary: Some("ended without a result: it is".to_owned()),
            ..command(2, MACHINE, PromiseStatus::Failed)
        },
        command(3, MACHINE, PromiseStatus::Cancelled),
        command(4, MACHINE, PromiseStatus::Pending),
    ];

    for (promise, status, text, effects) in [
        (
            "promise_1",
            ToolCallStatus::Succeeded,
            "built\n\n[exited with code 0]",
            vec![promise_settle_effect(
                &PromiseId::from_number(1),
                payload_ref,
                "finished with exit code 0".to_owned(),
            )],
        ),
        (
            "promise_2",
            ToolCallStatus::Failed,
            "The result of this command is lost: it is.",
            vec![promise_settle_effect(
                &PromiseId::from_number(2),
                error_ref,
                "ended without a result: it is".to_owned(),
            )],
        ),
        (
            "promise_3",
            ToolCallStatus::Failed,
            "promise_3 `make target-3` was stopped",
            Vec::new(),
        ),
        (
            "promise_9",
            ToolCallStatus::Failed,
            "promise_9 is not a command of this session. Running: promise_4 `make target-4`",
            Vec::new(),
        ),
    ] {
        let call = bench
            .command_call("write_stdin", json!({"promise": promise}), commands.clone())
            .await;
        let result = bench.tools.invoke_call(call).await.unwrap();
        assert_eq!(result.status, status, "{promise}");
        assert_eq!(bench.visible(&result).await.trim_end(), text);
        assert_eq!(result.effects, effects, "{promise}");
    }
    assert_eq!(route.connections(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn a_start_whose_answer_was_lost_is_repeated_once_with_the_same_name() {
    let (bench, route) = Bench::scripted(&[MACHINE], |asked| {
        assert_eq!(asked.method, "process/start");
        match asked.connection {
            2 => Reply::Ok(json!({"pid": 4242, "read": page("built", Some(0))})),
            _ => Reply::HangUp,
        }
    })
    .await;
    let call = bench
        .command_call("exec_command", json!({"cmd": "make"}), Vec::new())
        .await;

    let result = bench.tools.invoke_call(call.clone()).await.unwrap();

    assert_eq!(result.status, ToolCallStatus::Succeeded);
    assert!(bench.visible(&result).await.contains("built"));
    let starts = route.asked_for("process/start");
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0].params["processId"], starts[1].params["processId"]);

    // Another loss is left to the next attempt of the activity.
    bench.tools.connections.forget(MACHINE);
    let lost = bench.tools.invoke_call(call).await;
    assert!(
        matches!(lost, Err(CoreAgentIoError::Retryable { .. })),
        "{lost:?}"
    );
    assert_eq!(route.connections(), 4);
}

/// A result would end the search for a command that an earlier attempt may have
/// started, so it is left to the attempts that follow.
#[tokio::test(flavor = "current_thread")]
async fn a_start_that_reaches_nobody_is_no_result() {
    let gone = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", gone.local_addr().unwrap());
    drop(gone);
    let bench = Bench::new(base_url, &[MACHINE]).await;

    let start = bench
        .command_call("exec_command", json!({"cmd": "make"}), Vec::new())
        .await;
    let unreachable = bench.tools.invoke_call(start.clone()).await;
    assert!(
        matches!(unreachable, Err(CoreAgentIoError::Retryable { .. })),
        "{unreachable:?}"
    );

    // Reading on changes nothing, so the model decides what to do next.
    let read = bench
        .command_call(
            "write_stdin",
            json!({"promise": "promise_1"}),
            vec![command(1, MACHINE, PromiseStatus::Pending)],
        )
        .await;
    let failed = bench.tools.invoke_call(read).await.unwrap();
    assert_eq!(failed.status, ToolCallStatus::Failed);
    assert!(bench.visible(&failed).await.contains("is unavailable"));

    // Nobody can have started anything on an environment that is closed.
    bench.close_machine().await;
    let closed = bench.tools.invoke_call(start).await.unwrap();
    assert_eq!(closed.status, ToolCallStatus::Failed);
}

/// A session that reads a file on a real daemon, whose environment has a connected
/// folder.
pub(in crate::worker) struct FileReader {
    _files: tempfile::TempDir,
    pub(in crate::worker) folder: crate::environments::workspaces::testing::ConnectedFolder,
    pub(in crate::worker) blobs: Arc<InMemoryBlobStore>,
    pub(in crate::worker) tools: SessionTools,
    pub(in crate::worker) read: harness::ToolInvocationCallRequest,
}

impl FileReader {
    pub(in crate::worker) async fn new() -> Self {
        use environment_daemon::{DaemonRuntime, config::DaemonConfig, server::serve_stream};

        let files = tempfile::tempdir().unwrap();
        let root = files.path().canonicalize().unwrap();
        std::fs::write(root.join("notes.txt"), "some notes").unwrap();
        let daemon = DaemonRuntime::new(DaemonConfig {
            listen: None,
            cwd: root.clone(),
            fs_root: root.clone(),
            state_dir: root.join("state"),
            read_only_fs: false,
            registration: None,
            scrubbed_env: Vec::new(),
        })
        .expect("a daemon");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve_stream(daemon.clone(), socket));
            }
        });
        let folder = crate::environments::workspaces::testing::ConnectedFolder::new(MACHINE).await;
        folder.complete().await;
        let bench = Bench::new(base_url, &[MACHINE]).await;
        let arguments = serde_json::to_vec(&json!({"path": "notes.txt"})).unwrap();
        let mut read = per_call_request("env.read_file", &arguments, &[]);
        read.call.tool_name = ToolName::new("read_file");
        read.call.arguments_ref = bench.blobs.put_bytes(arguments).await.unwrap();
        read.environment = machine(MACHINE);
        read.environment_use = granted(harness::EnvironmentAccess::Exec);
        Self {
            _files: files,
            tools: bench.tools.with_folder_gate(folder.gate()),
            folder,
            blobs: bench.blobs,
            read,
        }
    }

    /// What the model sees when it reads the file.
    pub(in crate::worker) async fn text(&self) -> String {
        let result = self.tools.invoke_call(self.read.clone()).await.unwrap();
        let visible = visible_tool_result_ref(&result);
        let text = self.blobs.read_text(&visible).await.unwrap();
        assert!(text.contains("some notes"), "{text}");
        text
    }

    /// Somebody else's version of a file has replaced the one on the machine.
    pub(in crate::worker) async fn replace_a_file(&self) {
        let replaced = environments::ReplacedWorkspaceFile {
            path: "guide.md".to_owned(),
            because: environments::ReplacedBecause::Changed,
            kept_revision: Some(3),
        };
        self.folder.complete_with(Vec::new(), vec![replaced]).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_file_tool_says_what_an_agent_has_to_know_about_its_folders() {
    let reader = FileReader::new().await;
    let quiet = reader.text().await;
    assert!(!quiet.starts_with('['), "{quiet}");

    // The first use has made it a listener.
    reader.replace_a_file().await;
    assert!(reader.text().await.contains("guide.md\" was replaced"));
    assert_eq!(reader.text().await, quiet, "it is said once");
}

#[tokio::test(flavor = "current_thread")]
async fn files_and_commands_are_in_the_directory_of_the_session() {
    let reader = FileReader::new().await;
    let root = reader._files.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("shop")).unwrap();
    std::fs::write(root.join("shop/notes.txt"), "notes of the shop").unwrap();
    let call = async |directory: &str, tool: &str, arguments: Value| {
        let arguments = serde_json::to_vec(&arguments).unwrap();
        let mut request = reader.read.clone();
        let id = match tool {
            "exec_command" => "env.run_process".to_owned(),
            _ => format!("env.{tool}"),
        };
        request.call.tool_id = Some(harness::ToolId::new(id));
        request.call.tool_name = ToolName::new(tool);
        request.call.call_id = harness::ToolCallId::new(uuid::Uuid::new_v4().to_string());
        request.call.arguments_ref = reader.blobs.put_bytes(arguments).await.unwrap();
        request.environment.as_mut().unwrap().directory = Some(directory.to_owned());
        let result = reader.tools.invoke_call(request).await.unwrap();
        let visible = visible_tool_result_ref(&result);
        (
            result.status,
            reader.blobs.read_text(&visible).await.unwrap(),
        )
    };
    let absolute = root.join("shop");
    for directory in ["shop", absolute.to_str().unwrap()] {
        let (_, text) = call(directory, "read_file", json!({"path": "notes.txt"})).await;
        assert!(text.contains("notes of the shop"), "{text}");
        let run = json!({"cmd": "pwd -P"});
        let (_, text) = call(directory, "exec_command", run).await;
        assert!(text.contains("/shop"), "{text}");
    }
    let gone = root.join("gone");
    for (tool, arguments) in [
        ("read_file", json!({"path": "notes.txt"})),
        ("list_dir", json!({"path": "."})),
        ("write_file", json!({"path": "new.txt", "content": "new"})),
        ("exec_command", json!({"cmd": "pwd"})),
    ] {
        let (status, text) = call("gone", tool, arguments).await;
        assert_eq!(status, ToolCallStatus::Failed, "{tool}: {text}");
        assert!(
            text.contains(gone.to_str().unwrap()) && text.contains("does not exist"),
            "{tool}: {text}"
        );
    }
    assert!(!gone.exists(), "nothing has created it");
}
