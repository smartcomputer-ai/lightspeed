use std::{
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use ::environments::{
    CreateExternalEnvironment, EnvironmentEndpoint, EnvironmentProvisionRequestId,
    EnvironmentStore as _, EnvironmentVariableDraft, EnvironmentVariableSource,
    EnvironmentVariableStore as _, InMemoryEnvironmentRegistryStore, PutEnvironmentVariables,
};
use environment_daemon::{DaemonRuntime, config::DaemonConfig, server};
use tokio::{
    io::AsyncWriteExt as _,
    net::{TcpListener, TcpStream},
};

use super::*;
use crate::{credential_vaults::testing::MemoryVaults, environments::gateway::NO_WAKE_HEADER};

const MACHINE: &str = "machine";

/// A daemon behind a route that can say that the machine is asleep.
struct Machine {
    temp: tempfile::TempDir,
    daemon: Mutex<DaemonRuntime>,
    /// A dial that may wake the machine wakes it.
    asleep: AtomicBool,
}

impl Machine {
    fn daemon_in(temp: &Path) -> DaemonRuntime {
        let root = temp.join("root");
        std::fs::create_dir_all(&root).unwrap();
        DaemonRuntime::new(DaemonConfig {
            listen: None,
            cwd: root.clone(),
            fs_root: root,
            state_dir: temp.join("state"),
            read_only_fs: false,
            registration: None,
            scrubbed_env: Vec::new(),
        })
        .unwrap()
    }

    fn root(&self) -> std::path::PathBuf {
        self.temp.path().join("root")
    }

    async fn serve(&self, mut socket: TcpStream) {
        let mut head = [0; 4096];
        let quiet = loop {
            let read = socket.peek(&mut head).await.unwrap();
            let text = String::from_utf8_lossy(&head[..read]).to_ascii_lowercase();
            if text.contains("\r\n\r\n") {
                break text.contains(NO_WAKE_HEADER);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        if quiet && self.asleep.load(Ordering::SeqCst) {
            let refused = b"HTTP/1.1 412 Precondition Failed\r\ncontent-length: 0\r\n\r\n";
            socket.write_all(refused).await.unwrap();
            return;
        }
        self.asleep.store(false, Ordering::SeqCst);
        let daemon = self.daemon.lock().unwrap().clone();
        let _ = server::serve_stream(daemon, socket).await;
    }
}

struct Bench {
    machine: Arc<Machine>,
    commands: EnvironmentCommands,
}

impl Bench {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let machine = Arc::new(Machine {
            daemon: Mutex::new(Machine::daemon_in(temp.path())),
            temp,
            asleep: AtomicBool::new(false),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let served = machine.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let served = served.clone();
                tokio::spawn(async move { served.serve(socket).await });
            }
        });
        let store = Arc::new(InMemoryEnvironmentRegistryStore::new());
        store
            .create_external_environment(CreateExternalEnvironment {
                request_id: EnvironmentProvisionRequestId::new("request"),
                environment_id: EnvironmentId::new(MACHINE),
                endpoint: EnvironmentEndpoint::parse("ws://127.0.0.1:1").unwrap(),
                display_name: None,
                metadata: BTreeMap::new(),
                created_at_ms: 1,
            })
            .await
            .unwrap();
        store
            .put_variables(PutEnvironmentVariables {
                environment_id: EnvironmentId::new(MACHINE),
                variables: BTreeMap::from([(
                    "REGION".to_owned(),
                    EnvironmentVariableDraft {
                        source: EnvironmentVariableSource::Value {
                            value: "eu".to_owned(),
                        },
                        delivery: Default::default(),
                        description: None,
                        metadata: BTreeMap::new(),
                    },
                )]),
                create_only: true,
                at_ms: 1,
            })
            .await
            .unwrap();
        Self {
            machine,
            commands: EnvironmentCommands {
                resolver: EnvironmentResolver::new(store.clone()),
                gateway: EnvironmentGatewayClientConfig::new(base_url, "test"),
                variables: EnvironmentVariableResolver::new(
                    store.clone(),
                    Arc::new(MemoryVaults::new()),
                ),
                folders: FolderGate::new(uuid::Uuid::nil(), store, Arc::default()),
            },
        }
    }

    async fn read(&self, command_id: &str, wait_ms: u64) -> EnvironmentCommandView {
        self.commands
            .read(read(command_id, wait_ms))
            .await
            .expect("a known command")
    }
}

fn shell(command_id: &str, script: &str) -> EnvironmentCommandStartParams {
    program(command_id, &["/bin/sh", "-c", script])
}

fn program(command_id: &str, argv: &[&str]) -> EnvironmentCommandStartParams {
    EnvironmentCommandStartParams {
        environment_id: MACHINE.to_owned(),
        command_id: command_id.to_owned(),
        argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: None,
        env: BTreeMap::new(),
        stdin: None,
        timeout_ms: None,
        secrets: None,
        wake: true,
        wait_ms: 20_000,
        max_bytes: None,
    }
}

fn read(command_id: &str, wait_ms: u64) -> EnvironmentCommandReadParams {
    EnvironmentCommandReadParams {
        environment_id: MACHINE.to_owned(),
        command_id: command_id.to_owned(),
        after: None,
        tail_bytes: None,
        max_bytes: None,
        wait_ms,
        wake: true,
    }
}

fn text(view: &EnvironmentCommandView) -> String {
    let chunks = &view.output.as_ref().expect("output").chunks;
    let bytes = chunks
        .iter()
        .flat_map(|chunk| BASE64.decode(&chunk.data_base64).unwrap());
    String::from_utf8(bytes.collect()).unwrap()
}

fn code(view: &EnvironmentCommandView) -> Option<i32> {
    match view.exit {
        Some(EnvironmentCommandExitView::Code { code }) => Some(code),
        _ => None,
    }
}

#[tokio::test]
async fn a_short_command_is_one_request_and_a_repeated_one_runs_once() {
    let bench = Bench::new().await;
    let mut start = shell("check", "echo x >> runs; cat; echo $REGION $OWN; exit 1");
    start.stdin = Some("in ".to_owned());
    start.env = BTreeMap::from([("OWN".to_owned(), "own".to_owned())]);
    for _ in 0..2 {
        let view = bench.commands.start(start.clone()).await.unwrap();
        assert_eq!(view.status, EnvironmentCommandStatusView::Exited);
        assert_eq!(code(&view), Some(1));
        assert_eq!(text(&view), "in eu own\n");
        assert!(view.missing_variables.is_empty() && view.workspace_notices.is_empty());
    }
    let runs = std::fs::read_to_string(bench.machine.root().join("runs")).unwrap();
    assert_eq!(runs, "x\n");

    let other = bench.commands.start(shell("check", "exit 0")).await;
    assert_eq!(other.unwrap_err().kind, AgentApiErrorKind::Conflict);
}

#[tokio::test]
async fn a_longer_command_is_waited_for_with_reads() {
    let bench = Bench::new().await;
    let mut start = shell(
        "long",
        "printf 0123456789; while [ ! -e go ]; do sleep 0.05; done",
    );
    start.wait_ms = 0;
    let view = bench.commands.start(start).await.unwrap();
    assert_eq!(view.status, EnvironmentCommandStatusView::Running);
    assert_eq!(view.exit, None);
    std::fs::write(bench.machine.root().join("go"), "").unwrap();
    let view = bench.read("long", 20_000).await;
    assert_eq!(
        (view.status, code(&view)),
        (EnvironmentCommandStatusView::Exited, Some(0))
    );

    // Whoever reads leaves no trace, so the same page comes again.
    for (after, tail_bytes, expected) in [
        (None, None, "0123"),
        (None, None, "0123"),
        (Some(4), None, "4567"),
        (None, Some(3), "789"),
    ] {
        let page = EnvironmentCommandReadParams {
            after,
            tail_bytes,
            max_bytes: Some(4),
            ..read("long", 0)
        };
        assert_eq!(text(&bench.commands.read(page).await.unwrap()), expected);
    }
    let both = EnvironmentCommandReadParams {
        after: Some(1),
        tail_bytes: Some(1),
        ..read("long", 0)
    };
    let too_long = read("long", MAX_COMMAND_WAIT_MS + 1);
    for refused in [both, too_long] {
        let error = bench.commands.read(refused).await.unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
    }
}

#[tokio::test]
async fn a_command_that_cannot_start_says_why() {
    use EnvironmentCommandReasonView::{CommandNotFound, NotExecutable, WorkingDirectory};
    let bench = Bench::new().await;
    let root = bench.machine.root().canonicalize().unwrap();
    std::fs::write(root.join("data"), "no program").unwrap();
    let in_folder = |name: &str| EnvironmentCommandStartParams {
        cwd: Some(root.join(name).to_str().unwrap().to_owned()),
        ..shell("check", "exit 0")
    };
    for (start, reason) in [
        (program("check", &["no-such-program"]), CommandNotFound),
        (
            program("check", &[root.join("none").to_str().unwrap()]),
            CommandNotFound,
        ),
        (
            program("check", &[root.join("data").to_str().unwrap()]),
            NotExecutable,
        ),
        (in_folder("missing"), WorkingDirectory),
        (in_folder("data"), WorkingDirectory),
    ] {
        let argv = start.argv.clone();
        let view = bench.commands.start(start).await.unwrap();
        assert_eq!(view.status, EnvironmentCommandStatusView::NotStarted);
        assert_eq!(view.reason, Some(reason), "{argv:?}: {view:?}");
        assert!(view.message.is_some() && view.exit.is_none());
    }
    // None of them has used the ID up.
    let view = bench.commands.start(shell("check", "exit 0")).await;
    assert_eq!(code(&view.unwrap()), Some(0));
}

#[tokio::test]
async fn what_nobody_knows_is_lost_and_never_an_exit() {
    let bench = Bench::new().await;
    let mut start = shell("setup", "sleep 60");
    start.wait_ms = 0;
    bench.commands.start(start.clone()).await.unwrap();
    // The next daemon can only take over once nothing uses the first.
    let temp = bench.machine.temp.path();
    let next = tokio::time::timeout(Duration::from_secs(10), async {
        let placeholder = tempfile::tempdir().unwrap();
        *bench.machine.daemon.lock().unwrap() = Machine::daemon_in(placeholder.path());
        loop {
            let state = temp.join("state").join("owner.lock");
            let lock = std::fs::File::open(state).unwrap();
            if lock.try_lock().is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Machine::daemon_in(temp)
    })
    .await
    .expect("the first daemon ends");
    *bench.machine.daemon.lock().unwrap() = next;

    let repeated = bench.commands.start(start).await.unwrap();
    for view in [repeated, bench.read("setup", 0).await] {
        assert_eq!(view.status, EnvironmentCommandStatusView::Lost);
        assert_eq!(
            view.reason,
            Some(EnvironmentCommandReasonView::DaemonRestarted)
        );
        assert!(view.exit.is_none() && view.output.is_none());
    }
    let unknown = bench.commands.read(read("never-started", 0)).await;
    assert_eq!(unknown.unwrap_err().kind, AgentApiErrorKind::NotFound);
}

#[tokio::test]
async fn a_sleeping_machine_is_left_alone_unless_it_may_wake() {
    let bench = Bench::new().await;
    bench.machine.asleep.store(true, Ordering::SeqCst);
    let mut start = shell("check", "touch ran");
    start.wake = false;
    let quiet = EnvironmentCommandReadParams {
        wake: false,
        ..read("check", 0)
    };
    for view in [
        bench.commands.start(start.clone()).await.unwrap(),
        bench.commands.read(quiet).await.unwrap(),
    ] {
        assert_eq!(view.status, EnvironmentCommandStatusView::Unavailable);
        assert_eq!(view.reason, Some(EnvironmentCommandReasonView::Asleep));
    }
    assert!(bench.machine.asleep.load(Ordering::SeqCst));
    assert!(!bench.machine.root().join("ran").exists());

    start.wake = true;
    assert_eq!(code(&bench.commands.start(start).await.unwrap()), Some(0));
    assert!(bench.machine.root().join("ran").exists());
}

#[tokio::test]
async fn a_command_ends_with_its_time_or_a_cancel() {
    use EnvironmentCommandStoppedByView::{Cancel, ForcedCancel, Timeout};
    let bench = Bench::new().await;
    let mut limited = shell("limited", "sleep 60");
    limited.timeout_ms = Some(100);
    let view = bench.commands.start(limited).await.unwrap();
    assert_eq!(view.stopped_by, Some(Timeout));
    assert_eq!(view.status, EnvironmentCommandStatusView::Exited);
    assert_eq!(code(&view), None, "{view:?}");

    for (command_id, force, stopped_by) in
        [("gentle", false, Cancel), ("forced", true, ForcedCancel)]
    {
        let mut start = shell(command_id, "sleep 60");
        start.wait_ms = 0;
        bench.commands.start(start).await.unwrap();
        let cancel = EnvironmentCommandCancelParams {
            environment_id: MACHINE.to_owned(),
            command_id: command_id.to_owned(),
            force,
        };
        bench.commands.cancel(cancel).await.unwrap();
        let view = bench.read(command_id, 20_000).await;
        assert_eq!(view.stopped_by, Some(stopped_by));
        assert_eq!(view.status, EnvironmentCommandStatusView::Exited);
    }
}

#[tokio::test]
async fn what_a_command_leaves_running_stays_and_is_said() {
    let bench = Bench::new().await;
    let view = bench
        .commands
        .start(shell("service", "sleep 5 >/dev/null 2>&1 & exit 0"))
        .await
        .unwrap();
    assert_eq!(code(&view), Some(0));
    assert!(view.left_running);
}

#[tokio::test]
async fn commands_of_agents_cannot_be_reached() {
    let bench = Bench::new().await;
    let Reached::Machine(client) = bench
        .commands
        .reach(&EnvironmentId::new(MACHINE), true)
        .await
        .unwrap()
    else {
        panic!("the machine is awake");
    };
    let command = command_spec(shell("x", "sleep 5")).unwrap();
    for process_id in ["cmd-1", "proc-1"] {
        client
            .start_process(&StartProcessParams {
                process_id: ProcessId::new(process_id).unwrap(),
                command: command.clone(),
                pty: None,
            })
            .await
            .unwrap();
        let error = bench.commands.read(read(process_id, 0)).await.unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::NotFound);
    }
}

#[test]
fn command_ids_follow_the_grammar_of_ids() {
    let longest = "x".repeat(MAX_COMMAND_ID_BYTES);
    for good in ["check-1", "portal.driver:3", &longest] {
        assert!(Named::parse(MACHINE, good).is_ok(), "{good}");
    }
    for bad in ["", "-lead", ":lead", "has space", &format!("{longest}x")] {
        let error = Named::parse(MACHINE, bad).err().expect(bad);
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
    }
}

#[test]
fn an_answer_that_got_lost_asks_for_the_same_command_id() {
    let named = Named::parse(MACHINE, "check").unwrap();
    for lost in [
        ClientError::Transport("reset".to_owned()),
        ClientError::DeadlineExceeded { elapsed_ms: 60_000 },
    ] {
        let error = named.failed_start(lost).unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::OperationPending);
    }
}
