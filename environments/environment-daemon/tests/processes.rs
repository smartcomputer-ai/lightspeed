//! Commands through the public client and an isolated envd executable: many
//! callers on one connection, and what is left after the daemon stops.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use environment_client::{ClientError, ConnectOptions, DataClient};
use environment_protocol::{
    data::{
        exec::{CommandSpec, ExecInput, ExecState, ExitStatus, ReturnOn},
        process::{FirstRead, ProcessWaitEntry, StartProcessParams, WaitProcessesParams},
    },
    error::{ErrorData, NotFoundReason, ProtocolError},
    handshake::ImplementationInfo,
    ids::ProcessId,
};
use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use tokio::process::{Child, Command};

const DEADLINE: Duration = Duration::from_secs(15);

struct Daemon {
    child: Child,
    client: DataClient,
    directory: tempfile::TempDir,
}

impl Daemon {
    async fn new() -> Self {
        // Unix socket addresses have a small platform-specific length limit.
        let directory = tempfile::Builder::new()
            .prefix("ls-process-")
            .tempdir_in("/tmp")
            .unwrap();
        for name in ["work", "state"] {
            std::fs::create_dir(directory.path().join(name)).unwrap();
        }
        let (child, client) = Self::launch(directory.path()).await;
        Self {
            child,
            client,
            directory,
        }
    }

    async fn launch(base: &Path) -> (Child, DataClient) {
        let endpoint = format!("unix://{}", base.join("envd.sock").display());
        let mut command = Command::new(env!("CARGO_BIN_EXE_lightspeed-envd"));
        command
            .args(["--listen", &endpoint])
            .arg("--cwd")
            .arg(base.join("work"))
            .arg("--state-dir")
            .arg(base.join("state"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("LIGHTSPEED_ENVD_") {
                command.env_remove(name);
            }
        }
        let mut child = command.spawn().expect("spawn envd");
        let started = Instant::now();
        loop {
            assert!(
                child.try_wait().unwrap().is_none(),
                "envd exited during startup"
            );
            assert!(started.elapsed() < DEADLINE, "envd startup deadline");
            let options = ConnectOptions::new(ImplementationInfo::new("process-test").unwrap());
            match DataClient::connect_initialized(&endpoint, options).await {
                Ok((client, _)) => return (child, client),
                Err(ClientError::Connect { .. }) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(error) => panic!("envd handshake: {error}"),
            }
        }
    }

    async fn stop_with(&mut self, signal: Signal) {
        let pid = Pid::from_raw(self.child.id().expect("running envd") as i32).unwrap();
        kill_process(pid, signal).expect("signal envd");
        tokio::time::timeout(DEADLINE, self.child.wait())
            .await
            .expect("envd stops")
            .expect("wait for envd");
    }

    async fn start_again(&mut self) {
        (self.child, self.client) = Self::launch(self.directory.path()).await;
    }

    fn work(&self, name: &str) -> PathBuf {
        self.directory.path().join("work").join(name)
    }
}

fn shell(process_id: &str, script: &str) -> StartProcessParams {
    StartProcessParams {
        process_id: ProcessId::new(process_id).unwrap(),
        command: CommandSpec {
            argv: ["/bin/sh", "-c", script].map(str::to_owned).to_vec(),
            cwd: None,
            env: BTreeMap::new(),
            secret_env: BTreeMap::new(),
            secret_files: None,
            input: ExecInput::None {},
            timeout_ms: Some(60_000),
            folders: Vec::new(),
        },
        pty: None,
    }
}

fn read_for(wait_ms: u64) -> FirstRead {
    FirstRead {
        max_bytes: 65_536,
        wait_ms,
        return_on: ReturnOn::Exit,
    }
}

fn is_restarted(error: &ProtocolError) -> bool {
    matches!(
        error.data,
        ErrorData::NotFound {
            reason: Some(NotFoundReason::DaemonRestarted)
        }
    )
}

#[tokio::test(flavor = "current_thread")]
async fn many_callers_share_one_connection() {
    let daemon = Daemon::new().await;
    let limit = daemon
        .client
        .initialize_response()
        .limits
        .max_concurrent_requests;
    let started = Instant::now();
    let callers: Vec<_> = (0..limit)
        .map(|number| {
            let client = daemon.client.clone();
            tokio::spawn(async move {
                let script = format!("sleep 0.5; printf {number}");
                let start = shell(&format!("caller-{number}"), &script);
                let page = client
                    .start_and_read_process(&start, read_for(30_000))
                    .await
                    .expect("start");
                assert_eq!(page.exit, Some(ExitStatus::Code { code: 0 }));
                assert_eq!(
                    page.output.chunks[0].data.as_slice(),
                    number.to_string().as_bytes(),
                    "each caller gets the output of its own command"
                );
            })
        })
        .collect();
    for caller in callers {
        caller.await.expect("caller");
    }
    let one_by_one = Duration::from_millis(500) * limit;
    assert!(
        started.elapsed() < one_by_one / 2,
        "they ran at the same time"
    );
    daemon.client.close().await.expect("close");
}

/// Whether the daemon is killed or told to stop, its successor ends what was
/// running before it answers, and says of the ids that they are lost.
#[tokio::test(flavor = "current_thread")]
async fn a_restart_ends_running_commands_and_loses_their_ids() {
    for signal in [Signal::KILL, Signal::TERM] {
        let mut daemon = Daemon::new().await;
        let started = shell(
            "server",
            "trap '' TERM HUP PIPE; sleep 60 & echo $! > child.pid; echo ran >> runs; wait",
        );
        let page = daemon
            .client
            .start_and_read_process(&started, read_for(0))
            .await
            .expect("start");
        assert_eq!(page.state, ExecState::Running);
        while !daemon.work("runs").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let before = daemon.client.clone();
        let watching = {
            let client = before.clone();
            let watch = WaitProcessesParams {
                process_ids: vec![started.process_id.clone()],
                wait_ms: 600_000,
            };
            tokio::spawn(async move { client.wait_processes(&watch).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        daemon.stop_with(signal).await;
        let lost = tokio::time::timeout(DEADLINE, watching)
            .await
            .expect("a lost connection ends the wait")
            .expect("task")
            .unwrap_err();
        assert!(lost.is_connection_lost(), "{lost:?}");
        assert!(before.is_closed());

        daemon.start_again().await;
        let child: i32 = std::fs::read_to_string(daemon.work("child.pid"))
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid");
        for pid in [page.pid as i32, child] {
            assert!(
                test_kill_process(Pid::from_raw(pid).unwrap()).is_err(),
                "process {pid} is still running after {signal:?}"
            );
        }
        assert_ne!(
            daemon.client.initialize_response().daemon_instance_id,
            before.initialize_response().daemon_instance_id,
        );

        let repeated = daemon
            .client
            .start_and_read_process(&started, read_for(10_000))
            .await
            .unwrap_err();
        assert!(is_restarted(
            repeated.protocol_error().expect("the daemon answers")
        ));
        let watched = daemon
            .client
            .wait_processes(&WaitProcessesParams {
                process_ids: vec![started.process_id.clone()],
                wait_ms: 10_000,
            })
            .await
            .expect("wait");
        let [ProcessWaitEntry::Error { error, .. }] = &watched.processes[..] else {
            panic!("a lost process has no state: {watched:?}");
        };
        assert!(is_restarted(error));
        assert_eq!(
            std::fs::read_to_string(daemon.work("runs")).unwrap(),
            "ran\n",
            "it never runs twice"
        );
        daemon.stop_with(Signal::TERM).await;
    }
}
