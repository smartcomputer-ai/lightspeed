//! The same against the real daemon, over its own connection and with a real
//! folder.

mod support;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use environment_client::{ClientError, ConnectOptions, DataClient};
use environment_daemon::{DaemonRuntime, config::DaemonConfig, server};
use environment_protocol::{
    data::{
        folder::*,
        fs::TreeContent,
        handshake::{FolderCapabilities, FolderCeilings},
    },
    handshake::ImplementationInfo,
};
use support::{
    Random,
    machine::digest,
    world::{Connection, Tree, Workspace, killed_after},
};
use workspace_sync::{FolderRemote, SyncFailure, SyncOutcome, WorkspaceChange};

struct Machine {
    temp: tempfile::TempDir,
    runtime: Option<DaemonRuntime>,
    /// Which directory has the daemon's state.
    state: usize,
    client: DataClient,
    connection: Connection,
}

async fn start(base: &Path, state: usize) -> DaemonRuntime {
    let root = base.join("root");
    std::fs::create_dir_all(&root).unwrap();
    let config = DaemonConfig {
        listen: None,
        cwd: root.clone(),
        fs_root: root,
        state_dir: base.join(format!("state-{state}")),
        read_only_fs: false,
        registration: None,
        scrubbed_env: Vec::new(),
    };
    // An earlier daemon lets go of its state when its last task has ended.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match DaemonRuntime::new(config.clone()) {
            Ok(runtime) => return runtime,
            Err(error) if Instant::now() > deadline => panic!("{error:?}"),
            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
}

async fn dial(runtime: &DaemonRuntime) -> DataClient {
    let (client, server) = tokio::io::duplex(1 << 20);
    tokio::spawn(server::serve_stream(runtime.clone(), server));
    let options = ConnectOptions::new(ImplementationInfo::new("workspace-sync-test").unwrap());
    DataClient::connect_initialized_over(client, options)
        .await
        .unwrap()
        .0
}

/// The directory without links in its path, in the usual form of the system.
fn plain(directory: &Path) -> PathBuf {
    let path = directory.canonicalize().unwrap();
    match path.to_str().and_then(|path| path.strip_prefix(r"\\?\")) {
        Some(path) => PathBuf::from(path),
        None => path,
    }
}

impl Machine {
    async fn start(name: &str, access: FolderAccess) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let runtime = start(&plain(temp.path()), 0).await;
        let client = dial(&runtime).await;
        let connection = Connection::new(name, access);
        connection.connect(&client).await;
        Self {
            temp,
            runtime: Some(runtime),
            state: 0,
            client,
            connection,
        }
    }

    fn base(&self) -> PathBuf {
        plain(self.temp.path())
    }

    fn path(&self, path: &str) -> PathBuf {
        self.base().join("root/folder").join(path)
    }

    fn write(&self, path: &str, content: &[u8]) {
        let path = self.path(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read(&self, path: &str) -> Option<Vec<u8>> {
        std::fs::read(self.path(path)).ok()
    }

    fn remove(&self, path: &str) {
        let path = self.path(path);
        if path.is_dir() {
            std::fs::remove_dir_all(path).unwrap();
        } else {
            let _ = std::fs::remove_file(path);
        }
    }

    async fn sync(&mut self, workspace: &Workspace) -> SyncOutcome {
        self.connection
            .sync(workspace, &self.client)
            .await
            .unwrap_or_else(|error| panic!("{error:?}"))
    }

    async fn restart(&mut self, forget: bool) {
        let _ = self.client.close().await;
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown().cancel();
        }
        if forget {
            self.state += 1;
        }
        let runtime = start(&self.base(), self.state).await;
        self.client = dial(&runtime).await;
        self.runtime = Some(runtime);
    }

    fn tree(&self) -> Tree {
        let mut tree = BTreeMap::new();
        let root = self.path("");
        let mut folders = vec![root.clone()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                let name = path.strip_prefix(&root).unwrap().to_str().unwrap();
                let name = name.replace('\\', "/");
                let content = if path.is_dir() {
                    folders.push(path);
                    TreeContent::Directory {}
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    TreeContent::File {
                        size_bytes: bytes.len() as u64,
                        executable: is_executable(&path),
                        digest: Some(digest(&bytes)),
                    }
                };
                tree.insert(name, content);
            }
        }
        tree
    }
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata().unwrap().permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &Path) -> bool {
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_and_a_workspace_become_the_same() {
    let workspace = Workspace::new().await;
    workspace.write("docs/a", b"first").await;
    workspace.write("empty", b"").await;
    let mut machine = Machine::start("machine", FolderAccess::Edit).await;
    machine.sync(&workspace).await;
    assert_eq!(machine.tree(), workspace.tree().await);

    let large: Vec<u8> = (0..7_000_000_u32).map(|n| (n >> 8) as u8).collect();
    machine.write("new/large", &large);
    machine.write("docs/a", b"second");
    let outcome = machine.sync(&workspace).await;
    assert!(!outcome.again, "{outcome:?}");
    assert_eq!(machine.tree(), workspace.tree().await);

    // The large file moves without being sent.
    let file = workspace.tree().await["new/large"].clone();
    let entry = workspace.file_of(&file);
    workspace
        .edit(vec![("new", None), ("moved/large", Some(entry))])
        .await;
    let outcome = machine.sync(&workspace).await;
    assert_eq!(outcome.stats.sent_bytes, 0);
    assert_eq!(machine.tree(), workspace.tree().await);

    // Nothing to do costs two messages, one file four.
    assert_eq!(machine.sync(&workspace).await.stats.messages, 2);
    machine.write("one", b"file");
    let outcome = machine.sync(&workspace).await;
    assert_eq!(outcome.stats.messages, 4);
    assert_eq!(outcome.stats.scanned_entries, 1);
}

/// A machine that is lost once it has got the first part of a content.
struct LostSoon {
    client: DataClient,
    got: AtomicBool,
}

#[async_trait::async_trait]
impl FolderRemote for LostSoon {
    fn capabilities(&self) -> Option<FolderCapabilities> {
        FolderRemote::capabilities(&self.client)
    }
    fn ceilings(&self) -> Option<FolderCeilings> {
        FolderRemote::ceilings(&self.client)
    }
    async fn connect(&self, params: &ConnectFolderParams) -> Result<FolderStatus, ClientError> {
        FolderRemote::connect(&self.client, params).await
    }
    async fn scan(&self, params: &ScanFolderParams) -> Result<ScanFolderResponse, ClientError> {
        FolderRemote::scan(&self.client, params).await
    }
    async fn read_content(
        &self,
        params: &ReadFolderContentParams,
    ) -> Result<ReadFolderContentResponse, ClientError> {
        FolderRemote::read_content(&self.client, params).await
    }
    async fn list_missing(
        &self,
        params: &ListMissingContentParams,
    ) -> Result<ListMissingContentResponse, ClientError> {
        FolderRemote::list_missing(&self.client, params).await
    }
    async fn write_content(
        &self,
        params: &WriteFolderContentParams,
    ) -> Result<WriteFolderContentResponse, ClientError> {
        if params.parts[0].offset > 0 {
            while !self.got.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            return Err(ClientError::Transport("lost".to_owned()));
        }
        let written = FolderRemote::write_content(&self.client, params).await;
        self.got.store(true, Ordering::SeqCst);
        written
    }
    async fn apply(
        &self,
        params: &ApplyFolderChangesParams,
    ) -> Result<ApplyFolderChangesResponse, ClientError> {
        FolderRemote::apply(&self.client, params).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_file_goes_on_where_it_stopped() {
    let workspace = Workspace::new().await;
    let mut machine = Machine::start("machine", FolderAccess::Edit).await;
    machine.sync(&workspace).await;
    let large: Vec<u8> = (0..8_000_000_u32).map(|n| (n >> 6) as u8).collect();
    workspace.write("large", &large).await;
    let lost = LostSoon {
        client: machine.client.clone(),
        got: AtomicBool::new(false),
    };
    let error = machine.connection.sync(&workspace, &lost).await;
    assert!(matches!(
        error.unwrap_err().failure,
        SyncFailure::MachineUnreachable(_)
    ));
    assert_eq!(machine.read("large"), None);
    let outcome = machine.sync(&workspace).await;
    assert_eq!(outcome.stats.sent_bytes, 8_000_000 - 4 * 1024 * 1024);
    assert_eq!(machine.read("large").unwrap(), large);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_version_that_loses_is_kept() {
    let workspace = Workspace::new().await;
    workspace.write("a", b"first").await;
    let mut machine = Machine::start("machine", FolderAccess::Edit).await;
    machine.sync(&workspace).await;
    workspace.write("a", b"the person's").await;
    machine.write("a", b"the machine's");
    let outcome = machine.sync(&workspace).await;
    assert_eq!(outcome.replaced.len(), 1);
    assert_eq!(outcome.replaced[0].workspace, WorkspaceChange::Changed);
    let kept = outcome.replaced[0].kept_revision.unwrap();
    assert_eq!(
        workspace.read_at(kept, "a").await.unwrap(),
        b"the machine's"
    );
    assert_eq!(machine.read("a").unwrap(), b"the person's");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_folder_is_put_back() {
    let workspace = Workspace::new().await;
    workspace.write("a", b"first").await;
    let mut machine = Machine::start("machine", FolderAccess::Read).await;
    machine.sync(&workspace).await;
    let before = workspace.head().await.revision;
    machine.write("a", b"changed");
    machine.write("own", b"its own");
    let outcome = machine.sync(&workspace).await;
    assert_eq!(outcome.replaced[0].workspace, WorkspaceChange::ReadOnly);
    assert_eq!(machine.read("a").unwrap(), b"first");
    assert_eq!(machine.read("own").unwrap(), b"its own");
    assert_eq!(workspace.head().await.revision, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_disk_and_lost_memory_delete_nothing() {
    let workspace = Workspace::new().await;
    workspace.write("a", b"a").await;
    workspace.write("b/c", b"c").await;
    let mut machine = Machine::start("machine", FolderAccess::Edit).await;
    machine.sync(&workspace).await;
    let before = workspace.head().await.revision;

    std::fs::remove_dir_all(machine.path("")).unwrap();
    let outcome = machine.sync(&workspace).await;
    assert!(outcome.replaced.is_empty());
    assert_eq!(workspace.head().await.revision, before);
    assert_eq!(machine.tree(), workspace.tree().await);

    machine.restart(false).await;
    assert_eq!(machine.sync(&workspace).await.stats.messages, 2);

    machine.restart(true).await;
    machine.write("a", b"different");
    machine.write("own", b"only here");
    machine.remove("b");
    let outcome = machine.sync(&workspace).await;
    assert_eq!(outcome.replaced.len(), 2);
    let kept = outcome.replaced[1].kept_revision.unwrap();
    assert_eq!(workspace.read_at(kept, "own").await.unwrap(), b"only here");
    assert_eq!(workspace.read("b/c").await.unwrap(), b"c");
    assert_eq!(machine.tree(), workspace.tree().await);
}

/// `docs` becomes `Docs`, or the other way round.
fn in_other_case(path: &str) -> String {
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    let other = |letter: char| match letter {
        'a'..='z' => letter.to_ascii_uppercase(),
        _ => letter.to_ascii_lowercase(),
    };
    let name: String = name.chars().map(other).collect();
    if parent.is_empty() {
        name
    } else {
        format!("{parent}/{name}")
    }
}

/// Changes only the case of a file or folder that is there.
fn rename_case(random: &mut Random, machine: &Machine) {
    // The whole folder may have been removed.
    if !machine.path("").exists() {
        return;
    }
    let tree = machine.tree();
    if tree.is_empty() {
        return;
    }
    let path = tree.keys().nth(random.below(tree.len())).unwrap();
    let other = in_other_case(path);
    if !tree.contains_key(&other) {
        std::fs::rename(machine.path(path), machine.path(&other)).unwrap();
    }
}

/// What the machine should have of a workspace: where case makes no difference,
/// one of two names has no room.
fn storable(tree: &Tree, outcome: &SyncOutcome) -> Tree {
    let mut tree = tree.clone();
    for left in &outcome.left_behind {
        assert_eq!(left.reason, LeftBehindReason::NotStorable, "{left:?}");
        let below = format!("{}/", left.path);
        tree.retain(|path, _| *path != left.path && !path.starts_with(&below));
    }
    tree
}

fn work(random: &mut Random, machine: &Machine) {
    if random.one_in(5) {
        return rename_case(random, machine);
    }
    let path = many_paths(random);
    if random.one_in(3) {
        machine.remove(&path);
        return;
    }
    // A file in the place of a parent goes first.
    for (index, _) in path.match_indices('/') {
        let parent = machine.path(&path[..index]);
        if parent.is_file() {
            std::fs::remove_file(parent).unwrap();
        }
    }
    machine.remove(&path);
    match random.below(8) {
        0 => std::fs::create_dir_all(machine.path(&path)).unwrap(),
        1 => {
            machine.write(&path, b"to run");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::Permissions::from_mode(0o755);
                std::fs::set_permissions(machine.path(&path), mode).unwrap();
            }
        }
        _ => {
            let content = random.content();
            machine.write(&path, &content);
        }
    }
}

/// More names than against the machine in memory: the daemon holds back a file
/// that is written again and again.
fn many_paths(random: &mut Random) -> String {
    let depth = 1 + random.below(3);
    let names: Vec<String> = (0..depth)
        .map(|_| {
            let letter = if random.one_in(6) { 'N' } else { 'n' };
            format!("{letter}{}", random.below(12))
        })
        .collect();
    names.join("/")
}

/// One machine and nobody else: then its folder is right, whatever happens to the
/// syncs and the daemon.
async fn one_machine_alone(seed: u64) {
    let mut random = Random(seed);
    let workspace = Workspace::new().await;
    let mut machine = Machine::start("0", FolderAccess::Edit).await;
    machine.sync(&workspace).await;
    for _ in 0..25 {
        match random.below(10) {
            0..5 => work(&mut random, &machine),
            5..9 => {
                let polls = random.below(40);
                killed_after(polls, machine.connection.sync(&workspace, &machine.client)).await;
            }
            _ => machine.restart(false).await,
        }
    }
    let expected = machine.tree();
    let outcome = loop {
        let outcome = machine.sync(&workspace).await;
        if !outcome.again {
            break outcome;
        }
    };
    assert!(outcome.unsaved.is_empty(), "seed {seed}: {outcome:?}");
    assert_eq!(machine.tree(), expected, "seed {seed}");
    assert_eq!(workspace.tree().await, expected, "seed {seed}");
    assert!(workspace.kept_versions().await.is_empty(), "seed {seed}");
}

/// A folder that takes no changes gets everything back that the workspace has, and
/// the workspace stays as it is.
async fn one_machine_that_only_receives(seed: u64) {
    let mut random = Random(seed);
    let workspace = Workspace::new().await;
    let mut machine = Machine::start("0", FolderAccess::Read).await;
    for _ in 0..25 {
        match random.below(10) {
            0..3 => {
                let path = many_paths(&mut random);
                if random.one_in(3) {
                    workspace.remove(&path).await;
                } else {
                    let content = random.content();
                    workspace.write(&path, &content).await;
                }
            }
            3..5 => work(&mut random, &machine),
            5 => rename_case(&mut random, &machine),
            _ => {
                let before = workspace.head().await.revision;
                let polls = random.below(60);
                killed_after(polls, machine.connection.sync(&workspace, &machine.client)).await;
                assert_eq!(workspace.head().await.revision, before, "seed {seed}");
            }
        }
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    let outcome = loop {
        let outcome = machine.sync(&workspace).await;
        if !outcome.again && outcome.stats.applied_changes == 0 {
            break outcome;
        }
        assert!(
            Instant::now() < deadline,
            "seed {seed} does not come to rest: {outcome:?}"
        );
    };
    let there = machine.tree();
    for (path, content) in storable(&workspace.tree().await, &outcome) {
        // Something that only the machine has is in the way.
        let is_refused = outcome.refused.iter().any(|refused| {
            let rest = path.strip_prefix(&refused.path);
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        });
        if !is_refused {
            assert_eq!(there.get(&path), Some(&content), "seed {seed}: {path}");
        }
    }
}

async fn random_run(seed: u64) {
    let mut random = Random(seed);
    let workspace = Workspace::new().await;
    let mut machines = Vec::new();
    for index in 0..1 + random.below(2) {
        machines.push(Machine::start(&index.to_string(), FolderAccess::Edit).await);
    }
    for _ in 0..30 {
        let index = random.below(machines.len());
        let machine = &mut machines[index];
        match random.below(16) {
            0..4 => {
                let path = many_paths(&mut random);
                if random.one_in(3) {
                    workspace.remove(&path).await;
                } else {
                    let content = random.content();
                    workspace.write(&path, &content).await;
                }
            }
            4..9 => work(&mut random, machine),
            9..14 => {
                let polls = if random.one_in(2) {
                    random.below(40)
                } else {
                    usize::MAX
                };
                let result =
                    killed_after(polls, machine.connection.sync(&workspace, &machine.client)).await;
                if let Some(Err(error)) = result {
                    assert!(
                        matches!(error.failure, SyncFailure::Interrupted(_)),
                        "seed {seed}: {error:?}"
                    );
                }
            }
            14 => machine.restart(random.one_in(3)).await,
            _ => std::fs::remove_dir_all(machine.path("")).unwrap_or_default(),
        }
    }

    let deadline = Instant::now() + Duration::from_secs(20);
    let outcomes = loop {
        let before = workspace.head().await.revision;
        let mut quiet = true;
        let mut outcomes = Vec::new();
        for machine in &mut machines {
            let outcome = machine.sync(&workspace).await;
            quiet &= !outcome.again
                && outcome.refused.is_empty()
                && outcome
                    .left_behind
                    .iter()
                    .all(|left| left.reason == LeftBehindReason::NotStorable)
                && outcome.stats.applied_changes == 0;
            outcomes.push(outcome);
        }
        if quiet && workspace.head().await.revision == before {
            break outcomes;
        }
        assert!(
            Instant::now() < deadline,
            "seed {seed} does not come to rest"
        );
    };
    let expected = workspace.tree().await;
    for (machine, outcome) in machines.iter().zip(&outcomes) {
        assert!(outcome.unsaved.is_empty(), "seed {seed}: {outcome:?}");
        assert_eq!(machine.tree(), storable(&expected, outcome), "seed {seed}");
        let synced = machine.connection.synced.as_ref().unwrap();
        assert_eq!(workspace.tree_at(&synced.snapshot_ref).await, expected);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn random_changes_with_real_folders() {
    for seed in 0..15 {
        random_run(seed).await;
        one_machine_alone(seed).await;
        one_machine_that_only_receives(seed).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes"]
async fn many_random_changes_with_real_folders() {
    for seed in 1_000..1_500 {
        random_run(seed).await;
        one_machine_alone(seed).await;
        one_machine_that_only_receives(seed).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "writes 50,000 files and prints times"]
async fn many_files() {
    let workspace = Workspace::new().await;
    let mut edits = Vec::new();
    for n in 0..50_000 {
        let content = format!("{n:>3000}");
        edits.push((
            format!("{}/{}/{n}", n % 40, n % 1_000),
            Some(workspace.file(content.as_bytes()).await),
        ));
    }
    let edits = edits
        .iter()
        .map(|(path, entry)| (path.as_str(), entry.clone()))
        .collect();
    workspace.edit(edits).await;
    let mut machine = Machine::start("machine", FolderAccess::Edit).await;
    let measured = async |name: &str, machine: &mut Machine| {
        let start = Instant::now();
        let outcome = machine.sync(&workspace).await;
        println!("{name}: {:?}, {:?}", start.elapsed(), outcome.stats);
    };
    measured("first", &mut machine).await;
    measured("nothing", &mut machine).await;
    machine.write("7/7/7", b"changed");
    measured("one file from the machine", &mut machine).await;
    workspace.write("8/8/8", b"changed").await;
    measured("one file to the machine", &mut machine).await;
    machine.connection.synced = None;
    measured("everything compared", &mut machine).await;
}
