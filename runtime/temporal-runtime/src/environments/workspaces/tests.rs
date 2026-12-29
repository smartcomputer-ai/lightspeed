//! The loop and the gate together with a real daemon in this process, and stores in
//! memory.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use ::environments::{
    CreateExternalEnvironment, EnvironmentEndpoint, EnvironmentId, EnvironmentProvisionRequestId,
    EnvironmentStore as _, EnvironmentWorkspaceDraft, EnvironmentWorkspaceRecord,
    EnvironmentWorkspaceStore as _, InMemoryEnvironmentRegistryStore, PutEnvironmentWorkspaces,
    SyncNeed, VfsWorkspaceId, WorkspaceLimits, WorkspaceSyncStatus, parse_folder_path,
};
use api::{
    AgentApiErrorKind, EnvironmentWorkspaceAccess, EnvironmentWorkspaceDeleteParams,
    EnvironmentWorkspaceInput, EnvironmentWorkspacePutParams, VfsWorkspaceEnvironmentListParams,
};
use async_trait::async_trait;
use environment_client::{ConnectOptions, DataClient};
use environment_daemon::{DaemonRuntime, config::DaemonConfig, dispatch, server};
use environment_protocol::{
    data::folder::FolderAccess, handshake::ImplementationInfo, jsonrpc::Response,
};
use harness::{
    SessionId,
    storage::{BlobStore as _, InMemoryBlobStore},
};
use store_pg::changes::{Change, ChangeBus, ChangeKind};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::{
    environment::{
        control::{ConnectedFolder, PathAnswer},
        process::{ProcessError, ProcessExecutor, ProcessOutput, ProcessRequest},
    },
    fs::{FileRevisions as _, FsError, FsPath},
};
use uuid::Uuid;
use vfs::{
    CommitWorkspace, CreateVfsWorkspaceRecord, InMemoryWorkspaceStore, NewRevision, RevisionAuthor,
    RevisionKind, TreeEdit, TreeEntry, VfsFile, VfsPath, VfsTotals, VfsWorkspaceStore as _,
    edit_tree, lookup_tree_path,
};

use super::{
    gate::{FolderGate, FolderReadiness},
    lookup::Directories,
    machine::{Absence, MachineRoute, MachineSync, MachineTiming, SyncCapacity},
    revisions::ConnectedRevisions,
    service::EnvironmentWorkspaces,
    testing::ConnectedFolder as FakeFolder,
};

const UNIVERSE: Uuid = Uuid::from_u128(7);

fn machine_id() -> EnvironmentId {
    EnvironmentId::new("machine")
}

fn library() -> VfsWorkspaceId {
    VfsWorkspaceId::new("library")
}

/// A daemon in this process. It can sleep, and lose its connections.
struct Machine {
    temp: tempfile::TempDir,
    runtime: DaemonRuntime,
    asleep: Mutex<bool>,
    dials: AtomicUsize,
    served: Mutex<Vec<JoinHandle<()>>>,
    /// The methods that commands sent, over connections of their own.
    messages: Arc<Mutex<Vec<String>>>,
}

impl Machine {
    fn start() -> Arc<Self> {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let runtime = DaemonRuntime::new(DaemonConfig {
            listen: None,
            cwd: root.clone(),
            fs_root: root,
            state_dir: base.join("state"),
            read_only_fs: false,
            registration: None,
            scrubbed_env: Vec::new(),
        })
        .unwrap();
        Arc::new(Self {
            temp,
            runtime,
            asleep: Mutex::new(false),
            dials: AtomicUsize::new(0),
            served: Mutex::default(),
            messages: Arc::default(),
        })
    }

    fn path(&self, path: &str) -> PathBuf {
        self.temp
            .path()
            .canonicalize()
            .unwrap()
            .join("root")
            .join(path)
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.path(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.path(path)).ok()
    }

    fn sleep(&self) {
        *self.asleep.lock().unwrap() = true;
        for served in self.served.lock().unwrap().drain(..) {
            served.abort();
        }
    }

    fn wake(&self) {
        *self.asleep.lock().unwrap() = false;
    }

    /// The way of a command to the machine, which counts its messages.
    fn commands(&self) -> Arc<dyn ProcessExecutor> {
        let runtime = self.runtime.clone();
        let messages = self.messages.clone();
        let client = DataClient::in_process(self.runtime.initialize_response(), move |request| {
            let runtime = runtime.clone();
            messages.lock().unwrap().push(request.method.clone());
            Box::pin(async move {
                let context = dispatch::RequestContext::detached();
                let result =
                    dispatch::handle_request(&runtime, &context, &request.method, request.params)
                        .await
                        .map(|reply| reply.value);
                Ok(Response::from_result(request.id, result))
            })
        });
        Arc::new(
            tools::environment_protocol::RemoteEnvironmentConnection::new(client)
                .process_executor()
                .expect("the daemon runs commands"),
        )
    }
}

#[async_trait]
impl MachineRoute for Machine {
    async fn presence(&self) -> String {
        format!("asleep: {}", *self.asleep.lock().unwrap())
    }

    async fn dial(&self) -> Result<DataClient, Absence> {
        self.dials.fetch_add(1, Ordering::SeqCst);
        if *self.asleep.lock().unwrap() {
            return Err(Absence::Waiting("the machine is asleep".to_owned()));
        }
        let (client, served) = tokio::io::duplex(1 << 20);
        let runtime = self.runtime.clone();
        self.served.lock().unwrap().push(tokio::spawn(async move {
            let _ = server::serve_stream(runtime, served).await;
        }));
        DataClient::connect_initialized_over(
            client,
            ConnectOptions::new(ImplementationInfo::new("workspaces-test").unwrap()),
        )
        .await
        .map(|(client, _)| client)
        .map_err(|error| Absence::Waiting(error.to_string()))
    }
}

struct World {
    machine: Arc<Machine>,
    connections: Arc<InMemoryEnvironmentRegistryStore>,
    workspaces: Arc<InMemoryWorkspaceStore>,
    blobs: Arc<InMemoryBlobStore>,
    changes: Arc<ChangeBus>,
    owner: Uuid,
    running: Option<(CancellationToken, JoinHandle<()>)>,
}

impl World {
    /// An open machine and the workspace `library` with one file.
    async fn new() -> Self {
        let changes = Arc::new(ChangeBus::default());
        let workspaces = Arc::new(InMemoryWorkspaceStore::new());
        let published = changes.clone();
        let connections = Arc::new(
            InMemoryEnvironmentRegistryStore::for_universe(UNIVERSE)
                .with_workspaces(workspaces.clone())
                .with_change_hook(move |environment_id| {
                    for kind in [ChangeKind::Environment, ChangeKind::EnvironmentSync] {
                        published.publish(Change::new(UNIVERSE, kind, environment_id.as_str()));
                    }
                }),
        );
        connections
            .create_external_environment(CreateExternalEnvironment {
                request_id: EnvironmentProvisionRequestId::new("request"),
                environment_id: machine_id(),
                endpoint: EnvironmentEndpoint::parse("ws://127.0.0.1:1").unwrap(),
                display_name: None,
                metadata: BTreeMap::new(),
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let blobs = Arc::new(InMemoryBlobStore::new());
        let empty = edit_tree(&*blobs, Some(&*blobs), None, Vec::new())
            .await
            .unwrap();
        workspaces
            .create_workspace(CreateVfsWorkspaceRecord {
                workspace_id: library(),
                display_name: Some("Library".to_owned()),
                base_snapshot_ref: None,
                head_snapshot_ref: empty.snapshot_ref,
                head_totals: VfsTotals::default(),
                author: RevisionAuthor::System,
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let world = Self {
            machine: Machine::start(),
            connections,
            workspaces,
            blobs,
            changes,
            owner: Uuid::new_v4(),
            running: None,
        };
        world.edit("/guide.md", Some("first")).await;
        world
    }

    async fn connect(&self, access: FolderAccess) -> EnvironmentWorkspaceRecord {
        self.connect_with(access, WorkspaceLimits::default()).await
    }

    async fn connect_with(
        &self,
        access: FolderAccess,
        limits: WorkspaceLimits,
    ) -> EnvironmentWorkspaceRecord {
        self.connections
            .put_connected_workspaces(PutEnvironmentWorkspaces {
                environment_id: machine_id(),
                workspaces: BTreeMap::from([(
                    library(),
                    EnvironmentWorkspaceDraft {
                        path: Some(parse_folder_path("library").unwrap()),
                        access,
                        description: None,
                        patterns: Vec::new(),
                        limits,
                        metadata: BTreeMap::new(),
                    },
                )]),
                create_only: false,
                force: false,
                at_ms: 1,
            })
            .await
            .unwrap()
            .remove(0)
    }

    fn sync_as(&self, owner: Uuid) -> (CancellationToken, JoinHandle<()>) {
        let cancel = CancellationToken::new();
        let sync = MachineSync {
            universe_id: UNIVERSE,
            environment_id: machine_id(),
            owner,
            connections: self.connections.clone(),
            blobs: self.blobs.clone(),
            blob_graph: Some(self.blobs.clone()),
            workspaces: self.workspaces.clone(),
            changes: self.changes.clone(),
            route: self.machine.clone(),
            capacity: SyncCapacity::default(),
            timing: MachineTiming {
                settle: Duration::from_millis(50),
                // An aborted connection of the test daemon ends with its last answer.
                wait: Duration::from_millis(300),
                absent: Duration::from_secs(60),
                requested: Duration::from_millis(300),
                requested_pause: Duration::from_millis(20),
                watch: Duration::from_millis(100),
                retry: Duration::from_millis(20),
                longest_retry: Duration::from_millis(200),
            },
        };
        let running = tokio::spawn(sync.run(cancel.clone()));
        (cancel, running)
    }

    /// Another process may have been syncing before.
    fn start(&mut self) {
        self.owner = Uuid::new_v4();
        self.connections.set_sync_owner(&machine_id(), self.owner);
        self.running = Some(self.sync_as(self.owner));
    }

    async fn stop(&mut self) {
        if let Some((cancel, running)) = self.running.take() {
            cancel.cancel();
            running.await.unwrap();
        }
    }

    /// Somebody changes a file in the workspace; `None` deletes it.
    async fn edit(&self, path: &str, content: Option<&str>) {
        let head = self.workspaces.read_workspace(&library()).await.unwrap();
        let entry = match content {
            None => None,
            Some(content) => Some(TreeEntry::File(VfsFile {
                blob_ref: self
                    .blobs
                    .put_bytes(content.as_bytes().to_vec())
                    .await
                    .unwrap(),
                size_bytes: content.len() as u64,
                media_type: None,
                executable: false,
            })),
        };
        let tree = edit_tree(
            &*self.blobs,
            Some(&*self.blobs),
            Some(&head.head_snapshot_ref),
            vec![TreeEdit {
                path: VfsPath::parse(path).unwrap(),
                entry,
            }],
        )
        .await
        .unwrap();
        self.workspaces
            .commit_workspace(CommitWorkspace {
                workspace_id: library(),
                expected_revision: Some(head.revision),
                display_name: None,
                revisions: vec![NewRevision::change(
                    tree,
                    RevisionAuthor::Principal { id: "ada".into() },
                )],
                updated_at_ms: 2,
            })
            .await
            .unwrap();
        self.changes.publish(Change::new(
            UNIVERSE,
            ChangeKind::Workspace,
            library().as_str(),
        ));
    }

    /// The content of a file in the workspace.
    async fn content(&self, path: &str) -> Option<String> {
        let head = self.workspaces.read_workspace(&library()).await.unwrap();
        let entry = lookup_tree_path(
            &*self.blobs,
            &head.head_snapshot_ref,
            &VfsPath::parse(path).unwrap(),
        )
        .await;
        match entry {
            Ok(TreeEntry::File(file)) => Some(self.blobs.read_text(&file.blob_ref).await.unwrap()),
            _ => None,
        }
    }

    /// The versions of a file that lost, the newest first.
    async fn kept(&self, path: &str) -> Vec<String> {
        let revisions = self.workspaces.list_revisions(&library(), None, 100).await;
        let path = VfsPath::parse(path).unwrap();
        let mut versions = Vec::new();
        for revision in revisions.unwrap() {
            if revision.kind != RevisionKind::KeptVersion {
                continue;
            }
            let entry = lookup_tree_path(&*self.blobs, &revision.snapshot_ref, &path).await;
            if let Ok(TreeEntry::File(file)) = entry {
                versions.push(self.blobs.read_text(&file.blob_ref).await.unwrap());
            }
        }
        versions
    }

    async fn record(&self) -> Option<EnvironmentWorkspaceRecord> {
        self.connections
            .list_connected_workspaces(&machine_id())
            .await
            .unwrap()
            .into_iter()
            .next()
    }

    /// The machine goes to sleep, and the loop has noticed.
    async fn asleep(&self) {
        self.machine.sleep();
        eventually("its folders wait", async || {
            self.record().await.unwrap().sync.status == WorkspaceSyncStatus::Waiting
        })
        .await;
    }

    fn gate(&self) -> FolderGate {
        FolderGate::new(UNIVERSE, self.connections.clone(), self.changes.clone())
            .waiting_for(Duration::from_secs(2))
    }

    async fn ready(&self, gate: &FolderGate, session: &str) -> FolderReadiness {
        let session = SessionId::new(session);
        let looked = gate.look(&machine_id(), Some(&session)).await.unwrap();
        gate.ready(&machine_id(), Some(&session), looked)
            .await
            .unwrap()
    }

    /// Run a command as the tools of a session do.
    async fn run_as(&self, gate: &FolderGate, session: &str, script: &str) -> ProcessOutput {
        let FolderReadiness::Ready(folders) = self.ready(gate, session).await else {
            panic!("the folders are not ready");
        };
        let executor = gate.wrap_executor(
            self.machine.commands(),
            machine_id(),
            SessionId::new(session),
            folders,
            Arc::default(),
        );
        executor
            .run_process(ProcessRequest::argv(["/bin/sh", "-c", script]))
            .await
            .unwrap()
    }

    async fn run(&self, gate: &FolderGate, script: &str) -> ProcessOutput {
        self.run_as(gate, "session", script).await
    }

    fn api(&self) -> EnvironmentWorkspaces<'_> {
        EnvironmentWorkspaces {
            universe_id: UNIVERSE,
            environments: self.connections.as_ref(),
            connections: self.connections.as_ref(),
            workspaces: self.workspaces.as_ref(),
            changes: &self.changes,
        }
    }

    /// Change the access through the API.
    async fn put(&self, access: EnvironmentWorkspaceAccess) -> Result<(), api::AgentApiError> {
        self.put_with(access, false).await
    }

    async fn put_with(
        &self,
        access: EnvironmentWorkspaceAccess,
        force: bool,
    ) -> Result<(), api::AgentApiError> {
        self.api()
            .put(EnvironmentWorkspacePutParams {
                environment_id: machine_id().to_string(),
                workspaces: BTreeMap::from([(
                    library().to_string(),
                    EnvironmentWorkspaceInput {
                        access,
                        path: None,
                        description: None,
                        patterns: Vec::new(),
                        limits: None,
                        metadata: BTreeMap::new(),
                    },
                )]),
                create_only: false,
                force,
            })
            .await
            .map(drop)
    }

    async fn delete(&self, force: bool) -> Result<(), api::AgentApiError> {
        self.api()
            .delete(EnvironmentWorkspaceDeleteParams {
                environment_id: machine_id().to_string(),
                workspace_id: library().to_string(),
                force,
            })
            .await
            .map(drop)
    }
}

async fn eventually(what: &str, condition: impl AsyncFn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition().await {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn stdout(output: &ProcessOutput) -> String {
    output.stdout.text_lossy()
}

/// Connected, complete once, and synced by this process.
async fn synced(access: FolderAccess) -> World {
    let mut world = World::new().await;
    world.connect(access).await;
    world.start();
    eventually("the folder is filled", async || {
        world.record().await.unwrap().sync.synced.is_some()
    })
    .await;
    world
}

#[tokio::test(flavor = "current_thread")]
async fn changes_go_both_ways_without_anybody_asking() {
    let world = synced(FolderAccess::Edit).await;
    assert_eq!(world.machine.read("library/guide.md").unwrap(), "first");

    world.edit("/guide.md", Some("second")).await;
    eventually("the change arrives on the machine", async || {
        world.machine.read("library/guide.md").as_deref() == Some("second")
    })
    .await;

    world.machine.write("library/skills/new.md", "learned");
    eventually("the change arrives in the workspace", async || {
        world.content("/skills/new.md").await.as_deref() == Some("learned")
    })
    .await;
    eventually("it says so", async || {
        let sync = world.record().await.unwrap().sync;
        sync.status == WorkspaceSyncStatus::UpToDate
            && sync.folder_path.unwrap().ends_with("root/library")
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_command_in_folders_that_are_up_to_date_is_one_message() {
    let world = synced(FolderAccess::Edit).await;
    let gate = world.gate();
    // The first one remembers that the session is there.
    world.run(&gate, "true").await;
    world.machine.messages.lock().unwrap().clear();
    let output = world.run(&gate, "cat library/guide.md").await;
    assert_eq!(stdout(&output), "first");
    assert!(output.workspace_notices.is_empty());
    assert_eq!(*world.machine.messages.lock().unwrap(), ["process/start"]);
}

#[tokio::test(flavor = "current_thread")]
async fn without_connected_workspaces_nothing_is_added_to_a_command() {
    let world = World::new().await;
    let FolderReadiness::Ready(ready) = world.ready(&world.gate(), "session").await else {
        panic!("nothing to wait for");
    };
    assert!(!ready.any && ready.required.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_command_sees_what_somebody_changed_just_before() {
    let world = synced(FolderAccess::Edit).await;
    let gate = world.gate();
    for round in 0..5 {
        let content = format!("round {round}");
        world.edit("/guide.md", Some(&content)).await;
        let output = world.run(&gate, "cat library/guide.md").await;
        assert_eq!(stdout(&output), content);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_change_in_a_read_only_folder_is_undone_before_the_next_command() {
    let world = synced(FolderAccess::Read).await;
    let gate = world.gate();
    world.run(&gate, "echo mine > library/guide.md").await;
    let output = world.run(&gate, "cat library/guide.md").await;
    assert_eq!(stdout(&output), "first");
    assert_eq!(world.content("/guide.md").await.unwrap(), "first");
    let notices = output.workspace_notices.join("\n");
    assert!(notices.contains("is read-only"), "{notices}");
}

#[tokio::test(flavor = "current_thread")]
async fn the_agent_hears_once_whose_version_counts() {
    let mut world = synced(FolderAccess::Edit).await;
    let gate = world.gate();
    world.run(&gate, "true").await;
    // Both change the file while nobody syncs.
    world.stop().await;
    world.machine.write("library/guide.md", "the agent's");
    world.edit("/guide.md", Some("the person's")).await;
    world.start();
    let output = world.run(&gate, "cat library/guide.md").await;
    assert_eq!(stdout(&output), "the person's");
    let notices = output.workspace_notices.join("\n");
    assert!(notices.contains("guide.md\" was replaced"), "{notices}");
    let kept: Vec<_> = world
        .workspaces
        .list_revisions(&library(), None, 10)
        .await
        .unwrap()
        .into_iter()
        .filter(|revision| revision.kind == RevisionKind::KeptVersion)
        .collect();
    assert_eq!(kept.len(), 1);
    assert!(notices.contains(&format!("revision {}", kept[0].revision)));
    assert!(world.run(&gate, "true").await.workspace_notices.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_folder_that_is_not_empty_holds_commands_back_until_it_is() {
    let mut world = World::new().await;
    world.machine.write("library/mine.txt", "already here");
    world.connect(FolderAccess::Edit).await;
    world.start();
    let gate = world.gate();
    match world.ready(&gate, "session").await {
        FolderReadiness::Never(reason) => assert!(reason.contains("empty folder"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        world.machine.read("library/mine.txt").unwrap(),
        "already here"
    );
    std::fs::remove_file(world.machine.path("library/mine.txt")).unwrap();
    let output = world.run(&gate, "cat library/guide.md").await;
    assert_eq!(stdout(&output), "first");
}

#[tokio::test(flavor = "current_thread")]
async fn a_sync_that_never_comes_delays_only_the_first_command() {
    let mut world = synced(FolderAccess::Edit).await;
    world.stop().await;
    world.edit("/guide.md", Some("second")).await;
    let gate = world.gate();
    let started = Instant::now();
    let output = world.run(&gate, "cat library/guide.md").await;
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert_eq!(stdout(&output), "first");
    assert!(output.workspace_notices[0].contains("is not up to date"));

    // The next one does not wait again, also in another process.
    let started = Instant::now();
    let output = world.run(&world.gate(), "true").await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(output.workspace_notices[0].contains("is not up to date"));
    // Neither does the end of a run.
    let behind = world.gate().save(&machine_id()).await;
    assert_eq!(behind.unwrap(), ["library"]);
    assert!(started.elapsed() < Duration::from_secs(1));

    // The next one goes on from there.
    world.start();
    eventually("the folder catches up", async || {
        let output = world.run(&gate, "cat library/guide.md").await;
        stdout(&output) == "second" && output.workspace_notices.is_empty()
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_sleeping_machine_is_left_alone_and_catches_up_when_it_is_used() {
    let world = synced(FolderAccess::Edit).await;
    world.asleep().await;
    // It is looked for less and less often, and never because of a change.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let dials = world.machine.dials.load(Ordering::SeqCst);
    for round in 0..5 {
        world
            .edit("/guide.md", Some(&format!("round {round}")))
            .await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(world.machine.dials.load(Ordering::SeqCst), dials);

    // Somebody uses it, so it is awake when the command asks for its folders.
    world.machine.wake();
    let output = world.run(&world.gate(), "cat library/guide.md").await;
    assert_eq!(stdout(&output), "round 4");
}

#[tokio::test(flavor = "current_thread")]
async fn a_process_without_the_lease_changes_nothing() {
    let mut world = synced(FolderAccess::Edit).await;
    // Another process has the lease now, and this one doesn't know.
    let other = Uuid::new_v4();
    world.connections.set_sync_owner(&machine_id(), other);
    let before = world.record().await.unwrap();
    world.machine.write("library/late.md", "from the machine");
    world.edit("/guide.md", Some("second")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(world.content("/late.md").await, None);
    assert_eq!(world.machine.read("library/guide.md").unwrap(), "first");
    assert_eq!(world.record().await.unwrap(), before);

    let taken_over = world.sync_as(other);
    eventually("the other process goes on", async || {
        world.content("/late.md").await.is_some()
            && world.machine.read("library/guide.md").as_deref() == Some("second")
    })
    .await;
    world.stop().await;
    taken_over.0.cancel();
}

#[tokio::test(flavor = "current_thread")]
async fn lost_connections_at_any_time_lose_nothing() {
    let world = synced(FolderAccess::Edit).await;
    for round in 0..15u64 {
        world
            .machine
            .write(&format!("library/machine-{round}.md"), "from the machine");
        world
            .edit(&format!("/person-{round}.md"), Some("from a person"))
            .await;
        tokio::time::sleep(Duration::from_millis(round * 7)).await;
        world.machine.sleep();
        world.machine.wake();
        // Whoever uses the machine asks for its folders.
        world
            .connections
            .request_sync(&machine_id(), &[library()], SyncNeed::Use)
            .await
            .unwrap();
    }
    eventually("both sides have everything", async || {
        for round in 0..15 {
            let on_machine = world.machine.read(&format!("library/person-{round}.md"));
            let in_workspace = world.content(&format!("/machine-{round}.md")).await;
            if on_machine.is_none() || in_workspace.is_none() {
                return false;
            }
        }
        true
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn what_a_run_changed_is_saved_when_somebody_waits_for_it() {
    let world = synced(FolderAccess::Edit).await;
    let gate = world.gate();
    world.run(&gate, "echo done > library/result.md").await;
    let behind = gate.save(&machine_id()).await;
    assert!(behind.unwrap().is_empty());
    assert_eq!(world.content("/result.md").await.unwrap(), "done\n");

    // Asleep, nothing can change, and the wait ends soon.
    world.machine.sleep();
    let started = Instant::now();
    let behind = gate.save(&machine_id()).await;
    assert_eq!(behind.unwrap(), ["library"]);
    assert!(started.elapsed() < Duration::from_secs(3));

    // Known to be away, it is not even asked, and neither is a folder that is read-only.
    world.asleep().await;
    let asked = world.record().await.unwrap().sync.requested;
    assert!(gate.save(&machine_id()).await.unwrap().is_empty());
    assert_eq!(world.record().await.unwrap().sync.requested, asked);
    let read_only = synced(FolderAccess::Read).await;
    let asked = read_only.record().await.unwrap().sync.requested;
    let behind = read_only.gate().save(&machine_id()).await;
    assert!(behind.unwrap().is_empty());
    assert_eq!(read_only.record().await.unwrap().sync.requested, asked);
}

#[tokio::test(flavor = "current_thread")]
async fn disconnecting_syncs_a_last_time_and_keeps_the_folder() {
    let world = synced(FolderAccess::Edit).await;
    world.machine.write("library/last.md", "just written");
    world.delete(false).await.unwrap();
    assert!(world.record().await.is_none());
    assert_eq!(world.content("/last.md").await.unwrap(), "just written");
    assert_eq!(world.machine.read("library/guide.md").unwrap(), "first");
    // It is an ordinary folder now, on both sides.
    world.edit("/guide.md", Some("second")).await;
    world.machine.write("library/later.md", "private");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(world.machine.read("library/guide.md").unwrap(), "first");
    assert_eq!(world.content("/later.md").await, None);
}

#[tokio::test(flavor = "current_thread")]
async fn a_machine_that_is_away_is_only_disconnected_by_force() {
    let mut world = synced(FolderAccess::Edit).await;
    world.machine.sleep();
    let refused = world.delete(false).await.unwrap_err();
    assert_eq!(refused.kind, AgentApiErrorKind::Rejected);
    assert!(refused.message.contains("asleep"), "{}", refused.message);
    assert!(!world.record().await.unwrap().disconnect_by_ms.is_some());

    world.delete(true).await.unwrap();
    // Meanwhile it was changed there. It comes back with the old connection.
    world
        .machine
        .write("library/guide.md", "changed while away");
    world.machine.wake();
    world.stop().await;
    world.start();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(world.content("/guide.md").await.unwrap(), "first");
    // Connected again, it counts as another folder, which has to be empty.
    world.connect(FolderAccess::Edit).await;
    world.start();
    match world.ready(&world.gate(), "session").await {
        FolderReadiness::Never(reason) => assert!(reason.contains("empty"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(world.content("/guide.md").await.unwrap(), "first");
}

#[tokio::test(flavor = "current_thread")]
async fn a_folder_that_cannot_be_used_is_reported_and_tried_again() {
    use std::os::unix::fs::PermissionsExt as _;

    let world = synced(FolderAccess::Edit).await;
    let gate = world.gate();
    let allow = |mode| {
        std::fs::set_permissions(
            world.machine.path("library"),
            std::fs::Permissions::from_mode(mode),
        )
        .unwrap();
    };
    allow(0o000);
    world.edit("/guide.md", Some("second")).await;
    let output = world.run(&gate, "true").await;
    let notices = output.workspace_notices.join("\n");
    assert!(notices.contains("is not up to date since"), "{notices}");

    // Nobody waits for it again.
    let started = Instant::now();
    assert!(!world.run(&gate, "true").await.workspace_notices.is_empty());
    assert!(started.elapsed() < Duration::from_secs(1));

    allow(0o755);
    eventually("the folder catches up", async || {
        world.machine.read("library/guide.md").as_deref() == Some("second")
    })
    .await;
    eventually("commands rely on it again", async || {
        world.run(&gate, "true").await.workspace_notices.is_empty()
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn folders_that_another_environment_has_on_the_same_daemon_are_left_alone() {
    use environment_protocol::{
        data::folder::{ConnectFolderParams, FolderLimits},
        manifest::{FolderConnect, FolderList},
    };

    let mut world = synced(FolderAccess::Edit).await;
    let twin = EnvironmentId::new("twin");
    world
        .connections
        .create_external_environment(CreateExternalEnvironment {
            request_id: EnvironmentProvisionRequestId::new("twin"),
            environment_id: twin.clone(),
            endpoint: EnvironmentEndpoint::parse("ws://127.0.0.1:1").unwrap(),
            display_name: None,
            metadata: BTreeMap::new(),
            created_at_ms: 1,
        })
        .await
        .unwrap();
    let draft = EnvironmentWorkspaceDraft {
        path: Some(parse_folder_path("twin").unwrap()),
        access: FolderAccess::Edit,
        description: None,
        patterns: Vec::new(),
        limits: WorkspaceLimits::default(),
        metadata: BTreeMap::new(),
    };
    let other = world
        .connections
        .put_connected_workspaces(PutEnvironmentWorkspaces {
            environment_id: twin,
            workspaces: BTreeMap::from([(library(), draft)]),
            create_only: true,
            force: false,
            at_ms: 1,
        })
        .await
        .unwrap()
        .remove(0);
    let daemon = world.machine.dial().await.unwrap();
    daemon
        .call::<FolderConnect>(&ConnectFolderParams {
            folder_id: "of-the-twin".to_owned(),
            connection: other.connection,
            path: other.path.clone(),
            adopt: false,
            access: FolderAccess::Edit,
            patterns: Vec::new(),
            limits: FolderLimits {
                max_entries: 100,
                max_new_files: 100,
                max_new_bytes: 100,
                max_file_bytes: 100,
            },
        })
        .await
        .unwrap();
    let has_twin = async || {
        daemon
            .call::<FolderList>(&Default::default())
            .await
            .unwrap()
            .folders
            .iter()
            .any(|folder| folder.folder_id == "of-the-twin")
    };

    // A new process looks through the folders of the machine.
    for in_use in [true, false] {
        world.stop().await;
        world.start();
        let content = format!("in use: {in_use}");
        world.edit("/guide.md", Some(&content)).await;
        eventually("the machine is synced", async || {
            world.machine.read("library/guide.md").as_ref() == Some(&content)
        })
        .await;
        assert_eq!(has_twin().await, in_use);
        world
            .connections
            .remove_connected_workspace(&other.key(), false)
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_folder_that_becomes_read_only_is_synced_first() {
    let world = synced(FolderAccess::Edit).await;
    world.machine.write("library/last.md", "just written");
    world.put(EnvironmentWorkspaceAccess::Read).await.unwrap();
    assert_eq!(world.content("/last.md").await.unwrap(), "just written");
    assert_eq!(world.record().await.unwrap().access, FolderAccess::Read);

    // From now on, changes are undone.
    let gate = world.gate();
    world.run(&gate, "echo too late > library/last.md").await;
    let output = world.run(&gate, "cat library/last.md").await;
    assert_eq!(stdout(&output), "just written");
    assert_eq!(world.content("/last.md").await.unwrap(), "just written");
}

#[tokio::test(flavor = "current_thread")]
async fn what_changed_right_before_a_folder_became_read_only_is_kept() {
    let mut world = synced(FolderAccess::Edit).await;
    // After the last save, and before the switch is written.
    world.stop().await;
    world
        .machine
        .write("library/guide.md", "in the last moment");
    world.connect(FolderAccess::Read).await;
    world.start();
    eventually("the workspace counts", async || {
        world.machine.read("library/guide.md").as_deref() == Some("first")
    })
    .await;
    assert_eq!(world.kept("/guide.md").await, ["in the last moment"]);
    assert_eq!(world.content("/guide.md").await.unwrap(), "first");
}

#[tokio::test(flavor = "current_thread")]
async fn an_ordinary_switch_to_read_only_leaves_nothing_to_wait_for() {
    let world = synced(FolderAccess::Edit).await;
    world.machine.write("library/guide.md", "edited");
    world.put(EnvironmentWorkspaceAccess::Read).await.unwrap();
    let sync = world.record().await.unwrap().sync;
    assert!(!sync.awaits_earlier_changes);
    assert_eq!(world.content("/guide.md").await.unwrap(), "edited");
    assert!(world.kept("/guide.md").await.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_folder_that_is_being_disconnected_is_not_changed() {
    let world = synced(FolderAccess::Edit).await;
    world.asleep().await;
    let before = world.record().await.unwrap();
    world
        .connections
        .set_disconnecting(&before.key(), Some(Duration::from_secs(60)))
        .await
        .unwrap();
    let started = Instant::now();
    for access in [
        EnvironmentWorkspaceAccess::Edit,
        EnvironmentWorkspaceAccess::Read,
    ] {
        let refused = world.put(access).await.unwrap_err();
        assert_eq!(refused.kind, AgentApiErrorKind::Rejected);
        assert!(refused.message.contains("being disconnected"));
    }
    // It ends anyway, so there is nothing to save first.
    assert!(started.elapsed() < Duration::from_millis(100));
    let refused = world.delete(false).await.unwrap_err();
    assert_eq!(refused.kind, AgentApiErrorKind::Rejected);
}

#[tokio::test(flavor = "current_thread")]
async fn a_folder_on_a_machine_that_is_away_stays_editable() {
    let world = synced(FolderAccess::Edit).await;
    world.machine.sleep();
    world.machine.write("library/last.md", "just written");
    let refused = world
        .put(EnvironmentWorkspaceAccess::Read)
        .await
        .unwrap_err();
    assert_eq!(refused.kind, AgentApiErrorKind::Rejected);
    assert!(
        refused.message.contains("stays editable") && refused.message.contains("asleep"),
        "{}",
        refused.message
    );
    assert_eq!(world.record().await.unwrap().access, FolderAccess::Edit);
    // Whatever else the caller changes needs no sync.
    world.put(EnvironmentWorkspaceAccess::Edit).await.unwrap();

    world.machine.wake();
    world.put(EnvironmentWorkspaceAccess::Read).await.unwrap();
    assert_eq!(world.content("/last.md").await.unwrap(), "just written");
}

#[tokio::test(flavor = "current_thread")]
async fn a_machine_that_is_away_is_looked_for_less_often_until_it_gives_a_sign() {
    let world = synced(FolderAccess::Edit).await;
    let dials = || world.machine.dials.load(Ordering::SeqCst);
    let soon = async |what: &str, before: usize| {
        let started = Instant::now();
        eventually(what, async || dials() > before).await;
        assert!(started.elapsed() < Duration::from_millis(400), "{what}");
    };
    // The first pause here is 20 ms, and each is twice as long as the one before.
    let before = dials();
    world.asleep().await;
    tokio::time::sleep(Duration::from_millis(2_700)).await;
    let looks = dials() - before;
    assert!((5..=9).contains(&looks), "looked for it {looks} times");
    // The next look by itself is more than two seconds away.
    let quiet = dials();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(dials(), quiet);

    // Something was observed about the machine, but not that it is awake.
    world.changes.publish(Change::new(
        UNIVERSE,
        ChangeKind::Environment,
        machine_id().as_str(),
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(dials(), quiet);

    // A command that finds everything up to date has woken it, and says so.
    world.machine.wake();
    let output = world
        .run(&world.gate(), "echo awake > library/awake.md")
        .await;
    assert!(output.workspace_notices.is_empty());
    soon("the command makes it look at once", quiet).await;
    eventually("its change arrives without anybody asking", async || {
        world.content("/awake.md").await.is_some()
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn an_observation_that_a_machine_is_back_is_enough() {
    let world = synced(FolderAccess::Edit).await;
    world.asleep().await;
    tokio::time::sleep(Duration::from_millis(2_700)).await;
    world.edit("/guide.md", Some("second")).await;
    world.machine.wake();
    let observed = Instant::now();
    world.changes.publish(Change::new(
        UNIVERSE,
        ChangeKind::Environment,
        machine_id().as_str(),
    ));
    eventually("the folder catches up", async || {
        world.machine.read("library/guide.md").as_deref() == Some("second")
    })
    .await;
    assert!(observed.elapsed() < Duration::from_millis(700));
}

#[tokio::test(flavor = "current_thread")]
async fn a_workspace_says_on_which_machines_it_is() {
    let world = World::new().await;
    let list = async |workspace_id: &str| {
        world
            .api()
            .list_environments(VfsWorkspaceEnvironmentListParams {
                workspace_id: workspace_id.to_owned(),
            })
            .await
    };
    assert!(list("library").await.unwrap().connections.is_empty());
    assert_eq!(
        list("missing").await.unwrap_err().kind,
        AgentApiErrorKind::NotFound
    );
    assert_eq!(
        list("not/an/id").await.unwrap_err().kind,
        AgentApiErrorKind::InvalidRequest
    );
    world.connect(FolderAccess::Read).await;
    let connections = list("library").await.unwrap().connections;
    assert_eq!(connections.len(), 1);
    assert_eq!(connections[0].environment_id, "machine");
    assert_eq!(connections[0].workspace_id, "library");
    assert_eq!(connections[0].access, EnvironmentWorkspaceAccess::Read);
}

#[tokio::test(flavor = "current_thread")]
async fn a_folder_that_keeps_failing_is_not_looked_at_all_the_time() {
    let mut world = World::new().await;
    world.machine.write("library/mine.txt", "already here");
    world.connect(FolderAccess::Edit).await;
    world.start();
    // Three failures are over after 20 + 40 ms, and the next pauses are 80, 160 and
    // 200 ms.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = world.connections.folder_reads();
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    let reads = world.connections.folder_reads() - before;
    assert!(reads < 40, "{reads} looks in a second");
}

#[tokio::test(flavor = "current_thread")]
async fn a_machine_that_failed_and_slept_is_asked_for_its_folders_when_it_is_used() {
    use std::os::unix::fs::PermissionsExt as _;

    let world = synced(FolderAccess::Edit).await;
    let gate = world.gate();
    let allow = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(world.machine.path("library"), mode).unwrap();
    };
    allow(0o000);
    world.edit("/guide.md", Some("second")).await;
    eventually("the sync fails", async || {
        world.record().await.unwrap().sync.failed_revision.is_some()
    })
    .await;
    // A command has given up on it as well.
    world.run(&gate, "true").await;
    world.asleep().await;
    allow(0o755);
    // The next look by itself is more than a second away.
    tokio::time::sleep(Duration::from_millis(1_400)).await;
    world.machine.wake();
    let output = world.run(&gate, "cat library/guide.md").await;
    assert_eq!(stdout(&output), "second", "{:?}", output.workspace_notices);
}

#[tokio::test(flavor = "current_thread")]
async fn a_folder_with_missing_files_is_not_up_to_date() {
    use std::os::unix::fs::PermissionsExt as _;

    let world = synced(FolderAccess::Edit).await;
    world.edit("/closed/one.md", Some("one")).await;
    eventually("the folder is there", async || {
        world.machine.read("library/closed/one.md").is_some()
    })
    .await;
    let allow = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(world.machine.path("library/closed"), mode).unwrap();
    };
    // It can be read, but nothing can be written there.
    allow(0o555);
    world.edit("/closed/two.md", Some("two")).await;
    eventually("the machine has refused the file", async || {
        !world.record().await.unwrap().sync.refused.is_empty()
    })
    .await;
    let sync = world.record().await.unwrap().sync;
    assert_eq!(sync.status, WorkspaceSyncStatus::Waiting);
    assert!(sync.message.unwrap().contains("1 file"));

    allow(0o755);
    eventually("it has everything", async || {
        let sync = world.record().await.unwrap().sync;
        sync.status == WorkspaceSyncStatus::UpToDate && sync.message.is_none()
    })
    .await;
    assert_eq!(world.machine.read("library/closed/two.md").unwrap(), "two");
}

/// A file that is written so often that it is only reported now and then.
async fn too_often(world: &World) {
    for version in 0..8 {
        let content = format!("version {version}");
        world.machine.write("library/guide.md", &content);
        eventually("it is synced or held back", async || {
            let held = world.record().await.unwrap().sync.left_behind;
            !held.is_empty() || world.content("/guide.md").await.as_ref() == Some(&content)
        })
        .await;
    }
    world.machine.write("library/guide.md", "the newest");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_ne!(world.content("/guide.md").await.unwrap(), "the newest");
}

#[tokio::test(flavor = "current_thread")]
async fn whoever_waits_gets_files_that_change_too_often_as_well() {
    let world = synced(FolderAccess::Edit).await;
    too_often(&world).await;
    let gate = world.gate();
    let behind = gate.save(&machine_id()).await;
    assert!(behind.unwrap().is_empty());
    assert_eq!(world.content("/guide.md").await.unwrap(), "the newest");
}

#[tokio::test(flavor = "current_thread")]
async fn a_folder_becomes_read_only_with_the_newest_version_of_every_file() {
    let world = synced(FolderAccess::Edit).await;
    too_often(&world).await;
    world.put(EnvironmentWorkspaceAccess::Read).await.unwrap();
    assert_eq!(world.content("/guide.md").await.unwrap(), "the newest");
    assert_eq!(
        world.machine.read("library/guide.md").unwrap(),
        "the newest"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_folder_with_a_file_that_cannot_be_saved_stays_editable_and_connected() {
    let mut world = World::new().await;
    let limits = WorkspaceLimits {
        max_file_bytes: 100,
        ..WorkspaceLimits::default()
    };
    world.connect_with(FolderAccess::Edit, limits).await;
    world.start();
    eventually("the first sync", async || {
        world.record().await.unwrap().sync.synced.is_some()
    })
    .await;
    let large = "x".repeat(200);
    world.machine.write("library/guide.md", &large);

    let edited = EnvironmentWorkspaceInput {
        access: EnvironmentWorkspaceAccess::Read,
        path: None,
        description: None,
        patterns: Vec::new(),
        limits: Some(api::EnvironmentWorkspaceLimitsInput {
            max_new_files: None,
            max_new_bytes: None,
            max_file_bytes: Some(100),
        }),
        metadata: BTreeMap::new(),
    };
    let api = world.api();
    let switch = api.put(EnvironmentWorkspacePutParams {
        environment_id: machine_id().to_string(),
        workspaces: BTreeMap::from([(library().to_string(), edited)]),
        create_only: false,
        force: false,
    });
    let started = Instant::now();
    let switched = switch.await.map(drop);
    let deleted = world.delete(false).await;
    for (what, result) in [("switch", switched), ("disconnect", deleted)] {
        let refused = result.expect_err(what);
        assert_eq!(refused.kind, AgentApiErrorKind::Rejected);
        assert!(refused.message.contains("guide.md"), "{}", refused.message);
        assert!(refused.message.contains("too large"), "{}", refused.message);
    }
    assert!(started.elapsed() < Duration::from_secs(10));
    let record = world.record().await.unwrap();
    assert_eq!(record.access, FolderAccess::Edit);
    assert!(record.disconnect_by_ms.is_none());
    assert_eq!(world.machine.read("library/guide.md").unwrap(), large);

    world.delete(true).await.unwrap();
    assert!(world.record().await.is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn a_machine_that_is_away_can_be_made_read_only_by_force() {
    let world = synced(FolderAccess::Edit).await;
    let before = world.record().await.unwrap().connection;
    world.asleep().await;
    world
        .machine
        .write("library/guide.md", "changed while away");
    world.machine.write("library/own.md", "new while away");
    world
        .put_with(EnvironmentWorkspaceAccess::Read, true)
        .await
        .unwrap();
    let record = world.record().await.unwrap();
    assert_eq!(record.access, FolderAccess::Read);
    assert!(record.connection > before);
    let awaits = async || {
        let api = world.api();
        let params = VfsWorkspaceEnvironmentListParams {
            workspace_id: library().to_string(),
        };
        let listed = api.list_environments(params).await.unwrap();
        listed.connections[0].awaits_earlier_changes
    };
    assert!(awaits().await);

    world.machine.wake();
    eventually("the workspace counts", async || {
        world.machine.read("library/guide.md").as_deref() == Some("first")
    })
    .await;
    eventually("it is complete", async || {
        world.record().await.unwrap().sync.status == WorkspaceSyncStatus::UpToDate
    })
    .await;
    assert_eq!(world.content("/guide.md").await.unwrap(), "first");
    assert!(!awaits().await);
    assert_eq!(world.content("/own.md").await, None);
    assert_eq!(
        world.machine.read("library/own.md").unwrap(),
        "new while away"
    );
    assert_eq!(world.kept("/guide.md").await, ["changed while away"]);

    // Nothing gets into the workspace any more.
    world.machine.write("library/guide.md", "again");
    eventually("the change is undone", async || {
        world.machine.read("library/guide.md").as_deref() == Some("first")
    })
    .await;
    assert_eq!(world.content("/guide.md").await.unwrap(), "first");
}

#[tokio::test(flavor = "current_thread")]
async fn a_new_folder_that_nothing_can_be_written_into_is_stopped_with_the_reason() {
    use std::os::unix::fs::PermissionsExt as _;

    let mut world = World::new().await;
    let folder = world.machine.path("library");
    std::fs::create_dir_all(&folder).unwrap();
    let allow = |mode| {
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o555);
    world.connect(FolderAccess::Edit).await;
    world.start();
    eventually("it is stopped", async || {
        world.record().await.unwrap().sync.status == WorkspaceSyncStatus::Stopped
    })
    .await;
    match world.ready(&world.gate(), "session").await {
        FolderReadiness::Never(reason) => assert!(reason.contains("guide.md"), "{reason}"),
        other => panic!("nothing may run: {other:?}"),
    }
    allow(0o755);
    eventually("it is tried again", async || {
        world.record().await.unwrap().sync.status == WorkspaceSyncStatus::UpToDate
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_hears_what_happens_after_its_first_use_of_the_machine() {
    let mut world = synced(FolderAccess::Edit).await;
    let gate = world.gate();
    // A file tool, which starts no command.
    assert!(matches!(
        world.ready(&gate, "session").await,
        FolderReadiness::Ready(_)
    ));
    world.stop().await;
    world.machine.write("library/guide.md", "the agent's");
    world.edit("/guide.md", Some("the person's")).await;
    world.start();
    let output = world.run(&gate, "true").await;
    let notices = output.workspace_notices.join("\n");
    assert!(notices.contains("was replaced"), "{notices}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_file_that_cannot_be_saved_takes_the_wait_from_no_later_run() {
    let mut world = World::new().await;
    let limits = WorkspaceLimits {
        max_file_bytes: 100,
        ..WorkspaceLimits::default()
    };
    world.connect_with(FolderAccess::Edit, limits).await;
    world.start();
    let gate = world.gate();
    world.run(&gate, "true").await;
    world.machine.write("library/guide.md", &"x".repeat(200));
    for run in 0..3 {
        let result = format!("result-{run}.json");
        world.machine.write(&format!("library/{result}"), "{}");
        let behind = gate.save(&machine_id()).await;
        // It says that not everything is saved, and has saved the rest.
        assert_eq!(behind.unwrap(), ["library"]);
        let saved = world.content(&format!("/{result}")).await;
        assert_eq!(saved.as_deref(), Some("{}"), "run {run}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_command_that_waits_does_not_bring_files_that_change_too_often() {
    let world = synced(FolderAccess::Edit).await;
    let gate = world.gate();
    too_often(&world).await;
    for round in 0..3 {
        let content = format!("round {round}");
        world.edit("/other.md", Some(&content)).await;
        let output = world.run(&gate, "cat library/other.md").await;
        assert_eq!(stdout(&output), content);
        let notices = output.workspace_notices.join(" ");
        assert!(!notices.contains("not up to date"), "{notices}");
    }
    assert_ne!(world.content("/guide.md").await.unwrap(), "the newest");
}

#[tokio::test(flavor = "current_thread")]
async fn force_replaces_a_connection_that_nobody_finishes_disconnecting() {
    let world = synced(FolderAccess::Edit).await;
    world.asleep().await;
    // Whoever asked for it is gone.
    let before = world.record().await.unwrap();
    world
        .connections
        .set_disconnecting(&before.key(), Some(Duration::from_secs(60)))
        .await
        .unwrap();
    world
        .put(EnvironmentWorkspaceAccess::Read)
        .await
        .unwrap_err();
    world
        .put_with(EnvironmentWorkspaceAccess::Read, true)
        .await
        .unwrap();
    let after = world.record().await.unwrap();
    assert!(after.connection > before.connection);
    assert_eq!(after.access, FolderAccess::Read);
    assert!(after.disconnect_by_ms.is_none());
    world.machine.wake();
    eventually("it is an ordinary connection", async || {
        world.record().await.unwrap().sync.status == WorkspaceSyncStatus::UpToDate
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_folder_that_was_always_read_only_awaits_no_earlier_changes() {
    let world = World::new().await;
    let record = world.connect(FolderAccess::Read).await;
    // Its first sync has begun and is interrupted.
    let started = world
        .connections
        .begin_sync(&record.key(), world.owner)
        .await
        .unwrap()
        .unwrap();
    world
        .connections
        .establish_folder(&record.key(), started.sync.epoch, "/work/library")
        .await
        .unwrap();
    let api = world.api();
    let params = VfsWorkspaceEnvironmentListParams {
        workspace_id: library().to_string(),
    };
    let listed = api.list_environments(params).await.unwrap();
    assert!(!listed.connections[0].awaits_earlier_changes);
}

#[tokio::test(flavor = "current_thread")]
async fn a_universe_does_not_take_all_places_for_syncs() {
    let (busy, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let capacity = SyncCapacity::default();
    let mut held = Vec::new();
    for places in [
        &capacity.ordinary,
        &capacity.small_first,
        &capacity.large_first,
    ] {
        held.extend(std::iter::from_fn(|| places.free(busy)));
        // Its large first sync also leaves a place for the small ones.
        assert!(places.free(other).is_some());
    }
    assert!(held.len() >= 3);
    drop(held);
    assert!(capacity.large_first.free(busy).is_some());
}

/// For example because the store was busy, which says nothing about the revision.
#[tokio::test(flavor = "current_thread")]
async fn a_sync_that_failed_in_passing_does_not_make_an_old_folder_ready() {
    let folder = super::testing::ConnectedFolder::new("machine").await;
    folder.complete().await;
    folder.change().await;
    let gate = folder.gate();
    let id = machine_id();
    let looked = gate.look(&id, None).await.unwrap();
    let (readiness, ()) = tokio::join!(gate.ready(&id, None, looked), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        folder.fail_in_passing().await;
    });
    let FolderReadiness::Ready(ready) = readiness.unwrap() else {
        panic!("the folder can be used as it is");
    };
    assert!(ready.required.is_empty());
    assert_eq!(ready.outdated.len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn a_folder_that_is_in_order_again_by_itself_delays_nothing() {
    let folder = super::testing::ConnectedFolder::new("machine").await;
    folder.complete().await;
    let gate = folder.gate();
    let id = machine_id();
    let looked = gate.look(&id, None).await.unwrap();
    let FolderReadiness::Ready(ready) = gate.ready(&id, None, looked).await.unwrap() else {
        panic!("the folder is ready");
    };
    // The daemon has refused the start, and the sync finds nothing to do.
    let mut starts = gate.starts(&id, None, ready);
    let (again, ()) = tokio::join!(starts.retry(), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        folder.complete_unchanged().await;
    });
    assert!(again);
    assert_eq!(starts.required().len(), 1);
    let told = starts.started().await;
    assert!(told.is_empty(), "{told:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_folder_that_misses_files_can_be_used_and_is_saved() {
    use std::os::unix::fs::PermissionsExt as _;

    let world = synced(FolderAccess::Edit).await;
    let gate = world.gate();
    world.edit("/closed/one.md", Some("one")).await;
    world.run(&gate, "chmod 555 library/closed").await;
    world.edit("/closed/two.md", Some("two")).await;
    for round in 0..2 {
        let started = Instant::now();
        let script = format!("cat library/closed/one.md; echo new > library/{round}.md");
        assert_eq!(stdout(&world.run(&gate, &script).await), "one");
        assert!(gate.save(&machine_id()).await.unwrap().is_empty());
        assert!(world.content(&format!("/{round}.md")).await.is_some());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(world.machine.path("library/closed"), mode).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn a_start_that_is_refused_twice_goes_without_the_folders() {
    let folder = super::testing::ConnectedFolder::new("machine").await;
    folder.complete().await;
    let gate = folder.gate();
    let id = machine_id();
    let looked = gate.look(&id, None).await.unwrap();
    let FolderReadiness::Ready(ready) = gate.ready(&id, None, looked).await.unwrap() else {
        panic!("the folder is ready");
    };
    let mut starts = gate.starts(&id, None, ready);
    let (again, ()) = tokio::join!(starts.retry(), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        folder.complete().await;
    });
    assert!(again && starts.required().len() == 1);
    assert!(starts.retry().await && starts.required().is_empty());
    assert!(!starts.retry().await, "there is nothing left to leave out");
    assert!(starts.started().await[0].contains("keep changing"));
}

/// What `environment_read` says.
async fn describe(world: &World, path: Option<&str>) -> (ConnectedFolder, Option<PathAnswer>) {
    let directories = Directories::default();
    let (mut folders, answer) = world
        .gate()
        .describe(&*world.blobs, &machine_id(), path, directories)
        .await
        .unwrap();
    assert_eq!(folders.len(), 1);
    (folders.remove(0), answer)
}

async fn answer(world: &World, path: &str) -> PathAnswer {
    describe(world, Some(path)).await.1.unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn an_agent_can_look_up_what_is_not_saved() {
    let mut world = World::new().await;
    let limits = WorkspaceLimits {
        max_file_bytes: 100,
        ..WorkspaceLimits::default()
    };
    world.connect_with(FolderAccess::Edit, limits).await;
    let before = answer(&world, "/elsewhere").await;
    assert!(before.answer.contains("only on this machine"));
    let (folder, _) = describe(&world, None).await;
    assert!(folder.state.starts_with("not complete"));
    assert_eq!(
        folder.path,
        "library, below the root directory of the machine"
    );
    world.start();
    let gate = world.gate();
    world.run(&gate, "true").await;
    world
        .machine
        .write("library/node_modules/a/index.js", "code");
    world
        .machine
        .write("library/data/large.bin", &"x".repeat(200));
    world.machine.write("library/data/small.txt", "small");
    gate.save(&machine_id()).await.unwrap();

    let root = world.machine.path("library").display().to_string();
    let (folder, _) = describe(&world, None).await;
    assert_eq!(
        (folder.path.as_str(), folder.access.as_str()),
        (&*root, "editable")
    );
    assert_eq!((folder.state.as_str(), folder.reason), ("up to date", None));
    assert!(folder.last_sync.unwrap().ends_with(" UTC"));
    let unsaved: Vec<_> = folder
        .only_on_this_machine
        .iter()
        .map(|entry| {
            (
                entry.path.strip_prefix(&root).unwrap(),
                entry.reason.as_str(),
            )
        })
        .collect();
    assert_eq!(
        unsaved,
        [
            ("/data/large.bin", "too large"),
            ("/node_modules", "generated by a program"),
        ],
        "what may be lost comes first"
    );

    // The machine is not asked where relative paths start.
    for (path, expected) in [
        ("library/data/small.txt", "Saved in the workspace"),
        ("library/data", "Some of what is in it is not saved"),
        (
            "library/data/large.bin",
            "Not saved, it exists only on this machine: too large",
        ),
        ("library/node_modules/b", "generated by a program"),
        ("library/new.md", "does not have it yet"),
    ] {
        let answer = answer(&world, path).await;
        assert!(answer.answer.contains(expected), "{path}: {answer:?}");
        assert_eq!(answer.connected_folder.as_deref(), Some(&*root));
    }
    for path in [
        "library-2/a",
        "library/../other",
        "/",
        "../..",
        "../../../../../../../../../../..",
    ] {
        let answer = answer(&world, path).await;
        assert_eq!(answer.connected_folder, None, "{answer:?}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_is_told_once_where_to_look() {
    let mut world = World::new().await;
    let limits = WorkspaceLimits {
        max_file_bytes: 100,
        ..WorkspaceLimits::default()
    };
    world.connect_with(FolderAccess::Edit, limits).await;
    world.start();
    let gate = world.gate();
    let points = async |session: &str| {
        let notices = world.run_as(&gate, session, "true").await.workspace_notices;
        assert!(notices.len() <= 1, "{notices:?}");
        notices
            .iter()
            .any(|notice| notice.contains("environment_read"))
    };
    assert!(!points("first").await);
    world.machine.write("library/node_modules/a.js", "code");
    gate.save(&machine_id()).await.unwrap();
    assert!(!points("first").await, "nobody misses it");
    world.machine.write("library/large.bin", &"x".repeat(200));
    gate.save(&machine_id()).await.unwrap();
    assert!(points("first").await && !points("first").await);
    // Also one that comes later.
    assert!(points("second").await && !points("second").await);
}

#[tokio::test(flavor = "current_thread")]
async fn a_replaced_version_can_be_opened_and_no_other_workspace() {
    let mut world = synced(FolderAccess::Edit).await;
    let gate = world.gate();
    world.run(&gate, "true").await;
    world.stop().await;
    world.machine.write("library/guide.md", "the agent's");
    world.edit("/guide.md", Some("the person's")).await;
    world.start();
    let notices = world.run(&gate, "true").await.workspace_notices.join("\n");
    let (folder, _) = describe(&world, None).await;
    let revision = folder.replaced[0].revision.unwrap();
    assert!(
        notices.contains(&format!("read the file with revision {revision}")),
        "{notices}"
    );
    let asked = answer(&world, "library/guide.md").await;
    assert!(asked.answer.contains("was replaced on"), "{asked:?}");

    let revisions = ConnectedRevisions {
        gate,
        environment_id: machine_id(),
        workspaces: world.workspaces.clone(),
        blobs: world.blobs.clone(),
    };
    let path = |path: &str| FsPath::new(world.machine.path(path).display().to_string()).unwrap();
    let guide = path("library/guide.md");
    let (files, source) = revisions.open(&guide, revision).await.unwrap();
    assert_eq!(files.read_file(&source).await.unwrap(), b"the agent's");
    for (path, revision, expected) in [
        (
            path("other.md"),
            revision,
            "not in the folder of a connected workspace",
        ),
        (guide, 999, "has no revision 999"),
        (
            path("library/other.md"),
            revision,
            "does not exist in revision",
        ),
        (path("library"), revision, "is a folder"),
    ] {
        let Err(FsError::InvalidInput { message }) = revisions.open(&path, revision).await else {
            panic!("{path} was opened");
        };
        assert!(message.contains(expected), "{message}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_new_folder_holds_commands_back_until_it_is_filled() {
    use std::os::unix::fs::PermissionsExt as _;

    let mut world = synced(FolderAccess::Edit).await;
    let gate = world.gate();
    world.run(&gate, "true").await;
    world.stop().await;
    // Somebody has replaced the folder by an empty one, which cannot be filled yet.
    let folder = world.machine.path("library");
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::create_dir(&folder).unwrap();
    let allow = |mode| {
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o555);

    // The daemon refuses a command that relies on the folder, and nothing is started.
    let session = SessionId::new("session");
    let FolderReadiness::Ready(ready) = world.ready(&gate, "session").await else {
        panic!("nobody knows of it yet");
    };
    let executor = gate.wrap_executor(
        world.machine.commands(),
        machine_id(),
        session,
        ready,
        Arc::default(),
    );
    world.start();
    let started = executor
        .run_process(ProcessRequest::argv(["/bin/sh", "-c", "true"]))
        .await;
    assert!(
        matches!(started, Err(ProcessError::FoldersNotReady { .. })),
        "{started:?}"
    );
    assert!(world.record().await.unwrap().sync.synced.is_none());
    assert!(!matches!(
        world.ready(&gate, "session").await,
        FolderReadiness::Ready(_)
    ));

    allow(0o755);
    eventually("it is filled", async || {
        world.record().await.unwrap().sync.synced.is_some()
    })
    .await;
    assert_eq!(
        stdout(&world.run(&gate, "cat library/guide.md").await),
        "first"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_command_waits_for_no_second_sync_if_one_under_way_brings_the_revision() {
    let folder = FakeFolder::new("machine").await;
    folder.complete().await;
    folder.change().await;
    let under_way = folder.begin().await;
    let gate = folder.gate();
    let ready = async {
        let looked = gate.look(&machine_id(), None).await.unwrap();
        gate.ready(&machine_id(), None, looked).await.unwrap()
    };
    let brings_it = async {
        while folder.requested().await == under_way.sync.requested {
            tokio::task::yield_now().await;
        }
        folder.complete_begun(under_way.clone()).await;
    };
    let (readiness, ()) = tokio::join!(ready, brings_it);
    let FolderReadiness::Ready(folders) = readiness else {
        panic!("{readiness:?}");
    };
    // Otherwise the gate gives up, because no other sync comes.
    assert!(folders.outdated.is_empty(), "{:?}", folders.outdated);
    assert_eq!(folders.required.len(), 1);
}
