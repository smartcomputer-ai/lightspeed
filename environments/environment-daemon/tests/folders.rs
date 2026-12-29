//! Connected folders and the commands that rely on them, over the daemon's own
//! connection loop.

use std::time::{Duration, Instant};

use environment_client::{ClientError, ConnectOptions, DataClient};
use environment_daemon::{DaemonRuntime, config::DaemonConfig, server};
use environment_protocol::{
    data::{
        exec::{CommandSpec, ExecInput, ReturnOn},
        folder::{
            ApplyFolderChangesParams, AwaitedFolder, ConnectFolderParams, ContentPart,
            ExpectedEntry, FolderAccess, FolderChange, FolderLimits, FolderPath, RequiredFolder,
            ScanFolderParams, ScanFolderResponse, WaitFoldersParams, WriteFolderContentParams,
        },
        fs::TreeContent,
        idle::GetIdleParams,
        process::{FirstRead, StartProcessParams},
    },
    error::{ErrorData, PreconditionReason, ProtocolErrorKind},
    handshake::ImplementationInfo,
    ids::ProcessId,
    paths::{ContentDigest, TreePath},
};
use sha2::{Digest as _, Sha256};

struct Machine {
    temp: tempfile::TempDir,
    client: DataClient,
    epoch: u64,
    /// Of the last sync that finished.
    state: u64,
}

async fn machine(access: FolderAccess, read_only: bool) -> Machine {
    let temp = tempfile::tempdir().expect("temp");
    let base = temp.path().canonicalize().expect("canonical");
    #[cfg(windows)]
    let base = std::path::PathBuf::from(base.to_str().unwrap().trim_start_matches(r"\\?\"));
    std::fs::create_dir(base.join("root")).expect("root");
    let runtime = DaemonRuntime::new(DaemonConfig {
        listen: None,
        cwd: base.join("root"),
        fs_root: base.join("root"),
        state_dir: base.join("state"),
        read_only_fs: read_only,
        registration: None,
        scrubbed_env: Vec::new(),
    })
    .expect("runtime");
    let (client_io, server_io) = tokio::io::duplex(1 << 20);
    tokio::spawn(server::serve_stream(runtime, server_io));
    let options = ConnectOptions::new(ImplementationInfo::new("folders").expect("name"));
    let (client, _) = DataClient::connect_initialized_over(client_io, options)
        .await
        .expect("initialized");
    let mut machine = Machine {
        temp,
        client,
        epoch: 0,
        state: 0,
    };
    if !read_only {
        machine.connect(access).await.expect("connected");
        machine.scan().await;
        machine.put(&[("file", b"theirs")]).await;
    }
    machine
}

fn digest(data: &[u8]) -> ContentDigest {
    ContentDigest::from_sha256(Sha256::digest(data).into())
}

impl Machine {
    async fn connect(&self, access: FolderAccess) -> Result<(), ClientError> {
        self.client
            .connect_folder(&ConnectFolderParams {
                folder_id: "f".into(),
                connection: 1,
                path: FolderPath::Relative {
                    path: TreePath::new("folder").expect("path"),
                },
                adopt: false,
                access,
                patterns: Vec::new(),
                limits: FolderLimits {
                    max_entries: 1_000,
                    max_new_files: 100,
                    max_new_bytes: 1 << 20,
                    max_file_bytes: 1 << 20,
                },
            })
            .await
            .map(drop)
    }

    fn at(&self, path: &str) -> std::path::PathBuf {
        self.temp.path().join("root/folder").join(path)
    }

    async fn scan(&mut self) -> ScanFolderResponse {
        self.epoch += 1;
        self.client
            .scan_folder(&ScanFolderParams {
                folder_id: "f".into(),
                connection: 1,
                epoch: self.epoch,
                all: false,
                complete: false,
                cursor: None,
                limit: 1_000,
            })
            .await
            .expect("scan")
    }

    /// Replaces whatever the last scan saw, and finishes.
    async fn put(&mut self, files: &[(&str, &[u8])]) {
        self.epoch += 1;
        let scan = ScanFolderParams {
            folder_id: "f".into(),
            connection: 1,
            epoch: self.epoch,
            all: true,
            complete: false,
            cursor: None,
            limit: 1_000,
        };
        let scan = self.client.scan_folder(&scan).await;
        let entries = scan.expect("scan").entries;
        self.client
            .write_folder_content(&WriteFolderContentParams {
                folder_id: "f".into(),
                connection: 1,
                epoch: self.epoch,
                parts: files
                    .iter()
                    .map(|(_, data)| ContentPart {
                        digest: digest(data),
                        size_bytes: data.len() as u64,
                        offset: 0,
                        data: (*data).into(),
                    })
                    .collect(),
            })
            .await
            .expect("contents");
        let changes = files.iter().map(|(path, data)| {
            let path = TreePath::new(*path).expect("path");
            let current = entries
                .iter()
                .find(|entry| entry.path == path)
                .and_then(|entry| entry.current.clone());
            FolderChange {
                path,
                expected: current.map_or(ExpectedEntry::Absent {}, |content| {
                    ExpectedEntry::Entry { content }
                }),
                target: Some(TreeContent::File {
                    size_bytes: data.len() as u64,
                    executable: false,
                    digest: Some(digest(data)),
                }),
            }
        });
        let answer = self
            .client
            .apply_folder_changes(&ApplyFolderChangesParams {
                folder_id: "f".into(),
                connection: 1,
                epoch: self.epoch,
                changes: changes.collect(),
                finish: Some(self.epoch),
            })
            .await
            .expect("apply");
        assert_eq!(answer.not_applied, []);
        self.state = self.epoch;
    }

    fn command(&self, posix: &str, windows: &str) -> CommandSpec {
        let argv: &[&str] = if cfg!(windows) {
            &[
                "powershell.exe",
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                windows,
            ]
        } else {
            &["/bin/sh", "-c", posix]
        };
        CommandSpec {
            argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: None,
            env: Default::default(),
            secret_env: Default::default(),
            secret_files: None,
            folders: vec![RequiredFolder {
                folder_id: "f".into(),
                connection: 1,
                state: self.state,
            }],
            input: ExecInput::None {},
            timeout_ms: Some(30_000),
        }
    }

    async fn run(&self, id: &str, command: CommandSpec) -> Result<Vec<u8>, ClientError> {
        let read = self
            .client
            .start_and_read_process(
                &StartProcessParams {
                    process_id: ProcessId::new(id).expect("id"),
                    command,
                    pty: None,
                },
                FirstRead {
                    max_bytes: 4_096,
                    wait_ms: 30_000,
                    return_on: ReturnOn::Exit,
                },
            )
            .await?;
        let chunks = read.output.chunks.iter();
        Ok(chunks
            .flat_map(|chunk| chunk.data.as_slice().to_vec())
            .collect())
    }
}

fn is_not_ready(error: &ClientError) -> bool {
    error.protocol_error().is_some_and(|error| {
        matches!(
            error.data,
            ErrorData::FailedPrecondition {
                reason: PreconditionReason::FolderNotReady
            }
        )
    })
}

#[tokio::test]
async fn a_command_in_a_folder_that_only_receives_never_sees_a_local_change() {
    let mut machine = machine(FolderAccess::Read, false).await;
    let show = (
        "cat folder/file",
        "Get-Content -Raw folder/file | Write-Host -NoNewline",
    );
    let output = machine.run("one", machine.command(show.0, show.1)).await;
    assert_eq!(output.expect("ran"), b"theirs");
    // This command changes the file, and the next one is not started.
    let change = machine.command(
        "printf mine > folder/file",
        "[IO.File]::WriteAllText(\"$PWD/folder/file\", 'mine')",
    );
    machine.run("two", change).await.expect("ran");
    let marks = machine.command("echo x > ran", "'x' > ran");
    let error = machine.run("three", marks).await.expect_err("not ready");
    assert!(is_not_ready(&error), "{error}");
    assert!(!machine.temp.path().join("root/ran").exists());
    machine.put(&[("file", b"theirs")]).await;
    let output = machine.run("three", machine.command(show.0, show.1)).await;
    assert_eq!(output.expect("ran"), b"theirs");
}

#[tokio::test]
async fn a_repeated_start_finds_its_command_although_the_folder_is_no_longer_ready() {
    let mut machine = machine(FolderAccess::Edit, false).await;
    let command = machine.command("echo x >> ran; echo out", "'x' >> ran; 'out'");
    let mut early = command.clone();
    early.folders[0].state = machine.state + 1;
    let error = machine.run("one", early).await.expect_err("not ready");
    assert!(is_not_ready(&error), "{error}");
    let first = machine.run("one", command.clone()).await.expect("ran");
    let ran = std::fs::read(machine.temp.path().join("root/ran")).expect("ran");
    // A sync that has begun to change things makes the folder unready.
    machine.scan().await;
    let directory = FolderChange {
        path: TreePath::new("new").expect("path"),
        expected: ExpectedEntry::Absent {},
        target: Some(TreeContent::Directory {}),
    };
    machine
        .client
        .apply_folder_changes(&ApplyFolderChangesParams {
            folder_id: "f".into(),
            connection: 1,
            epoch: machine.epoch,
            changes: vec![directory],
            finish: None,
        })
        .await
        .expect("apply");
    let error = machine.run("two", command.clone()).await;
    assert!(is_not_ready(&error.expect_err("not ready")));
    let again = machine.run("one", command).await.expect("found");
    assert_eq!(first, again);
    assert_eq!(
        std::fs::read(machine.temp.path().join("root/ran")).expect("ran"),
        ran
    );
}

#[tokio::test]
async fn a_change_of_a_command_ends_a_wait_and_waiting_is_no_use() {
    let mut machine = machine(FolderAccess::Edit, false).await;
    let count = machine.scan().await.status.change_count;
    let client = machine.client.clone();
    let waiting = tokio::spawn(async move {
        client
            .wait_folders(&WaitFoldersParams {
                folders: vec![AwaitedFolder {
                    folder_id: "f".into(),
                    connection: 1,
                    change_count: count,
                }],
                settle_ms: 100,
                wait_ms: 30_000,
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let idle = machine
        .client
        .get_idle(&GetIdleParams {})
        .await
        .expect("idle");
    assert!(idle.idle_for_ms >= 300, "{idle:?}");
    let began = Instant::now();
    let change = machine.command(
        "printf mine > folder/new",
        "[IO.File]::WriteAllText(\"$PWD/folder/new\", 'mine')",
    );
    machine.run("change", change).await.expect("ran");
    let answer = waiting.await.expect("joined").expect("waited");
    assert_eq!(answer.folders.len(), 1);
    assert!(began.elapsed() < Duration::from_secs(10));
    let scan = machine.scan().await;
    assert_eq!(scan.entries.len(), 1);
    assert!(machine.at("new").exists());
}

#[tokio::test]
async fn a_daemon_that_may_not_write_offers_no_folders() {
    let machine = machine(FolderAccess::Read, true).await;
    let initialize = machine.client.initialize_response();
    assert!(initialize.capabilities.folder.is_none());
    assert!(initialize.limits.folder.is_none());
    let error = machine
        .connect(FolderAccess::Read)
        .await
        .expect_err("refused");
    let unavailable = Some(ProtocolErrorKind::CapabilityUnavailable);
    assert_eq!(error.protocol_kind(), unavailable);
    let command = machine.command("exit 0", "exit 0");
    let error = machine.run("one", command).await.expect_err("refused");
    assert_eq!(error.protocol_kind(), unavailable);
}
