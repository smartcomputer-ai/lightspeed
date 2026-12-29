//! Keeps the connected folders of one machine in sync, for as long as this process
//! has the lease of the machine.
//!
//! It waits for whichever comes first: a change in a folder, a new revision of a
//! workspace, a request or a changed setting, or the time to try something again. One
//! request to the machine waits for all of its folders, and doesn't count as use. A
//! machine that is powered down is never woken: its folders wait, and catch up when
//! somebody uses it.
//!
//! Each sync is a task of its own, so a large folder never holds up a small one. A
//! sync that is dropped at any point is finished by the next one.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use environment_client::{ClientError, DataClient};
use environment_protocol::{
    data::folder::{
        AwaitedFolder, DisconnectFolderParams, FolderAccess, FolderLimits, ListFoldersParams,
        WaitFoldersParams, WaitFoldersResponse,
    },
    error::PreconditionReason,
    manifest::{FolderDisconnect, FolderList},
};
use environments::{
    CommandFolder, EnvironmentId, EnvironmentWorkspaceRecord, EnvironmentWorkspaceStore,
    FailWorkspaceSync, FinishWorkspaceSync, MAX_WORKSPACE_ENTRIES, MAX_WORKSPACE_FILES,
    ReplacedBecause, ReplacedWorkspaceFile, VfsWorkspaceId, WorkspaceConnection,
    WorkspaceRefusedChange, WorkspaceSyncStatus, WorkspaceSynced,
};
use harness::{
    BlobRef,
    storage::{BlobGraphStore, BlobStore},
};
use store_pg::changes::{ChangeBus, ChangeKind};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, watch},
    task::JoinSet,
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vfs::{
    CommitWorkspace, CreateVfsWorkspaceRecord, VfsCatalogError, VfsWorkspaceRecord,
    VfsWorkspaceRevision, VfsWorkspaceStore,
};
use workspace_sync::{
    FolderTarget, ReplacedFile, SyncFailure, SyncOutcome, SyncStats, Synced, TransferLimits,
    WorkspaceChange, WorkspaceSync, connect_folder,
};

/// A first sync with more files is a large one. It holds the names and hashes of all of
/// them in memory, and can take minutes on a slow machine.
const LARGE_FIRST_SYNC: u64 = MAX_WORKSPACE_FILES as u64 / 10;
/// For short questions to a machine.
const SHORT: Duration = Duration::from_secs(30);
/// Syncs in a row that left something out before everything is compared.
const INCOMPLETE_SYNCS: u32 = 3;
/// Syncs in a row that left something out before whoever waits gets an answer. A
/// program that never stops writing would hold them forever.
const UNSETTLED_SYNCS: u32 = 1;
/// Interrupted syncs in a row before one counts as failed.
const INTERRUPTIONS: u32 = 3;

#[derive(Clone, Copy, Debug)]
pub(crate) struct MachineTiming {
    /// A change is sent once nothing was written for this long.
    pub(crate) settle: Duration,
    /// The longest single wait for changes. Relays close a connection that is quiet for
    /// a minute.
    pub(crate) wait: Duration,
    /// The longest pause until a machine that is not there is looked for again. The
    /// first pauses are shorter, because a gateway or a daemon that restarts is back
    /// soon. Each look asks the provider of the machine, and whoever uses it asks for
    /// its folders anyway.
    pub(crate) absent: Duration,
    /// How long, and how often, a machine is looked for that somebody seems to be
    /// using already.
    pub(crate) requested: Duration,
    pub(crate) requested_pause: Duration,
    /// How often a running sync looks whether it may go on.
    pub(crate) watch: Duration,
    /// Between attempts that fail.
    pub(crate) retry: Duration,
    pub(crate) longest_retry: Duration,
}

impl Default for MachineTiming {
    fn default() -> Self {
        Self {
            settle: Duration::from_secs(1),
            wait: Duration::from_secs(45),
            absent: Duration::from_secs(5 * 60),
            requested: Duration::from_secs(6),
            requested_pause: Duration::from_millis(500),
            watch: Duration::from_secs(2),
            retry: Duration::from_secs(1),
            longest_retry: Duration::from_secs(60),
        }
    }
}

impl MachineTiming {
    fn pause_after(&self, failures: u32) -> Duration {
        self.growing(failures).min(self.longest_retry)
    }

    fn pause_after_absence(&self, times: u32) -> Duration {
        self.growing(times).min(self.absent)
    }

    fn growing(&self, times: u32) -> Duration {
        self.retry
            .saturating_mul(1 << times.saturating_sub(1).min(16))
    }
}

/// How much one process syncs at once.
#[derive(Clone)]
pub(crate) struct SyncCapacity {
    pub(super) ordinary: Places,
    /// They wait neither for large ones nor for the syncs of folders in use.
    pub(super) small_first: Places,
    pub(super) large_first: Places,
    transfers: TransferLimits,
}

impl Default for SyncCapacity {
    fn default() -> Self {
        Self {
            ordinary: Places::new(16, 4),
            small_first: Places::new(16, 4),
            large_first: Places::new(4, 1),
            transfers: TransferLimits::default(),
        }
    }
}

/// Places for syncs of one kind. A universe has only a part of them, so that its slow
/// machines do not hold up the others.
#[derive(Clone)]
pub(super) struct Places {
    shared: Arc<Semaphore>,
    per_universe: usize,
    universes: Arc<Mutex<HashMap<Uuid, Arc<Semaphore>>>>,
}

pub(super) struct Place {
    _own: OwnedSemaphorePermit,
    _shared: OwnedSemaphorePermit,
}

impl Places {
    fn new(shared: usize, per_universe: usize) -> Self {
        Self {
            shared: Arc::new(Semaphore::new(shared)),
            per_universe,
            universes: Arc::default(),
        }
    }

    fn of(&self, universe_id: Uuid) -> Arc<Semaphore> {
        let mut universes = self.universes.lock().expect("sync places poisoned");
        // Those that nobody holds or waits for are all free.
        universes.retain(|_, own| Arc::strong_count(own) > 1);
        let own = universes.entry(universe_id);
        own.or_insert_with(|| Arc::new(Semaphore::new(self.per_universe)))
            .clone()
    }

    /// Without waiting.
    pub(super) fn free(&self, universe_id: Uuid) -> Option<Place> {
        Some(Place {
            _own: self.of(universe_id).try_acquire_owned().ok()?,
            _shared: self.shared.clone().try_acquire_owned().ok()?,
        })
    }

    async fn next(&self, universe_id: Uuid) -> Place {
        let own = self.of(universe_id).acquire_owned().await;
        let shared = self.shared.clone().acquire_owned().await;
        Place {
            _own: own.expect("it is never closed"),
            _shared: shared.expect("it is never closed"),
        }
    }
}

/// Why nobody can talk to the machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Absence {
    /// It is powered down, away, or cannot be reached at the moment.
    Waiting(String),
    /// Its daemon has to be replaced first.
    Unusable(String),
}

/// The way to the machine.
#[async_trait]
pub(crate) trait MachineRoute: Send + Sync {
    /// Something that changes when the machine may have come or gone.
    async fn presence(&self) -> String;
    /// Never wakes the machine.
    async fn dial(&self) -> Result<DataClient, Absence>;
}

/// What this process knows of a folder since it is connected to the machine.
#[derive(Default)]
struct Known {
    connection: u64,
    /// Compared since the machine was dialed; for `folder/wait`.
    change_count: Option<u64>,
    /// The machine has reported something.
    changed: bool,
    running: bool,
    failures: u32,
    interruptions: u32,
    incomplete: u32,
    refusals: u32,
    /// The latest revision that a sync failed with.
    failed_revision: Option<u64>,
    retry_at: Option<Instant>,
    /// Not even for a request.
    not_before: Option<Instant>,
}

/// What earlier syncs mean for the next one.
#[derive(Clone, Copy)]
struct Attempt {
    head_revision: u64,
    /// Look at every entry, whatever the last sync has recorded.
    compare_all: bool,
    /// Whoever waits gets an answer, also if something was left out.
    answer: bool,
    /// Another interruption is a failure.
    last_try: bool,
}

impl Known {
    /// When the next sync of the folder can start, `now` at the earliest. `None` while
    /// one is running, and if there is nothing to do.
    fn due(&self, folder: &CommandFolder, now: Instant) -> Option<Instant> {
        if self.running {
            return None;
        }
        let pending = folder
            .synced
            .is_none_or(|(_, revision)| revision < folder.head_revision)
            || self.changed
            || self.change_count.is_none();
        // What failed is not tried again at once, unless there is something new.
        let new = self.retry_at.is_none() || self.failed_revision != Some(folder.head_revision);
        let earliest = self.not_before.unwrap_or(now).max(now);
        [
            folder.has_open_request().then_some(earliest),
            (pending && new).then_some(earliest),
            self.retry_at,
        ]
        .into_iter()
        .flatten()
        .min()
        .map(|at| at.max(earliest))
    }
}

/// A changed setting, or a request for a sync. Our own notes are among them.
struct MachineChanges {
    environment: watch::Receiver<u64>,
    syncs: watch::Receiver<u64>,
}

impl MachineChanges {
    fn seen(&mut self) {
        self.environment.borrow_and_update();
        self.syncs.borrow_and_update();
    }

    async fn changed(&mut self) {
        tokio::select! {
            _ = self.environment.changed() => {}
            _ = self.syncs.changed() => {}
        }
    }
}

enum SyncEnd {
    Finished {
        change_count: u64,
        again: bool,
        refused: bool,
    },
    /// The connection has ended.
    Disconnected,
    /// The next one starts at once.
    Interrupted,
    /// Another sync or another process goes on with it.
    NotOurs,
    Unreachable,
    Failed,
}

struct EndedSync {
    connection: WorkspaceConnection,
    head_revision: u64,
    end: SyncEnd,
}

#[derive(Clone)]
pub(crate) struct MachineSync {
    pub(crate) universe_id: Uuid,
    pub(crate) environment_id: EnvironmentId,
    /// Who has the lease.
    pub(crate) owner: Uuid,
    pub(crate) connections: Arc<dyn EnvironmentWorkspaceStore>,
    pub(crate) blobs: Arc<dyn BlobStore>,
    pub(crate) blob_graph: Option<Arc<dyn BlobGraphStore>>,
    pub(crate) workspaces: Arc<dyn VfsWorkspaceStore>,
    pub(crate) changes: Arc<ChangeBus>,
    pub(crate) route: Arc<dyn MachineRoute>,
    pub(crate) capacity: SyncCapacity,
    pub(crate) timing: MachineTiming,
}

impl MachineSync {
    /// Runs until the machine has no connected workspaces any more, or `cancel`.
    pub(crate) async fn run(self, cancel: CancellationToken) {
        tokio::select! {
            () = cancel.cancelled() => {}
            // Dropping it ends its syncs.
            () = self.keep_in_sync() => {}
        }
    }

    fn subscribe(&self) -> MachineChanges {
        let subscribe = |kind| {
            self.changes
                .subscribe(self.universe_id, kind, self.environment_id.as_str())
        };
        MachineChanges {
            environment: subscribe(ChangeKind::Environment),
            syncs: subscribe(ChangeKind::EnvironmentSync),
        }
    }

    async fn keep_in_sync(&self) {
        let mut changes = self.subscribe();
        let mut heads: HashMap<VfsWorkspaceId, watch::Receiver<u64>> = HashMap::new();
        let mut known: HashMap<VfsWorkspaceId, Known> = HashMap::new();
        let mut syncs: JoinSet<EndedSync> = JoinSet::new();
        let mut client: Option<DataClient> = None;
        loop {
            changes.seen();
            for head in heads.values_mut() {
                head.borrow_and_update();
            }
            let folders = match self
                .connections
                .read_command_folders(&self.environment_id, None)
                .await
            {
                Ok(looked) => looked.folders,
                Err(error) => {
                    tracing::warn!(environment_id = %self.environment_id, %error, "could not read the connected folders of an environment");
                    tokio::time::sleep(self.timing.retry).await;
                    continue;
                }
            };
            let connected: HashMap<&VfsWorkspaceId, u64> = folders
                .iter()
                .map(|folder| (&folder.workspace_id, folder.connection))
                .collect();
            let before = known.len();
            known.retain(|id, known| connected.get(id) == Some(&known.connection));
            let ended = known.len() < before;
            heads.retain(|id, _| connected.contains_key(id));
            let mut unread = false;
            for folder in &folders {
                known
                    .entry(folder.workspace_id.clone())
                    .or_insert_with(|| Known {
                        connection: folder.connection,
                        ..Known::default()
                    });
                heads.entry(folder.workspace_id.clone()).or_insert_with(|| {
                    unread = true;
                    self.changes.subscribe(
                        self.universe_id,
                        ChangeKind::Workspace,
                        folder.workspace_id.as_str(),
                    )
                });
            }

            let machine = match client.take().filter(is_usable) {
                Some(machine) => {
                    if ended {
                        self.disconnect_others(&machine, &connected).await;
                    }
                    machine
                }
                None if folders.is_empty() => return,
                None => {
                    syncs.abort_all();
                    while syncs.join_next().await.is_some() {}
                    let Some(machine) = self.reach().await else {
                        return;
                    };
                    for known in known.values_mut() {
                        known.running = false;
                        known.change_count = None;
                    }
                    client = Some(machine);
                    // Everything may have changed meanwhile.
                    let current: HashMap<_, _> = connected
                        .iter()
                        .map(|(id, connection)| (*id, *connection))
                        .collect();
                    if let Some(machine) = &client {
                        self.disconnect_others(machine, &current).await;
                    }
                    continue;
                }
            };
            if folders.is_empty() {
                let _ = machine.close().await;
                return;
            }
            // The head may have moved before anybody listened.
            if unread {
                client = Some(machine);
                continue;
            }

            let now = Instant::now();
            for folder in &folders {
                let Some(known) = known.get_mut(&folder.workspace_id) else {
                    continue;
                };
                if known.due(folder, now) != Some(now) {
                    continue;
                }
                known.running = true;
                known.changed = false;
                known.retry_at = None;
                let sync = self.clone();
                let machine = machine.clone();
                let connection = WorkspaceConnection {
                    environment_id: self.environment_id.clone(),
                    workspace_id: folder.workspace_id.clone(),
                    connection: folder.connection,
                };
                let attempt = Attempt {
                    head_revision: folder.head_revision,
                    compare_all: known.incomplete >= INCOMPLETE_SYNCS,
                    answer: known.incomplete >= UNSETTLED_SYNCS,
                    last_try: known.interruptions >= INTERRUPTIONS,
                };
                syncs.spawn(async move {
                    let end = sync.sync(&machine, &connection, attempt).await;
                    EndedSync {
                        connection,
                        head_revision: attempt.head_revision,
                        end,
                    }
                });
            }

            let awaited: Vec<AwaitedFolder> = known
                .iter()
                .filter(|(_, known)| !known.running && !known.changed)
                .filter_map(|(id, known)| {
                    Some(AwaitedFolder {
                        folder_id: id.to_string(),
                        connection: known.connection,
                        change_count: known.change_count?,
                    })
                })
                .collect();
            let next = folders
                .iter()
                .filter_map(|folder| known.get(&folder.workspace_id)?.due(folder, now))
                .min();
            tokio::select! {
                () = changes.changed() => {}
                () = any_changed(&mut heads) => {}
                () = at(next) => {}
                Some(ended) = syncs.join_next() => {
                    match ended {
                        Ok(ended) => self.note(&mut known, ended),
                        Err(error) => {
                            tracing::error!(environment_id = %self.environment_id, %error, "a workspace sync ended unexpectedly");
                            for known in known.values_mut().filter(|known| known.running) {
                                known.running = false;
                                known.failures += 1;
                                known.retry_at = Some(now + self.timing.pause_after(known.failures));
                            }
                            // The others are started again.
                            syncs.abort_all();
                            while syncs.join_next().await.is_some() {}
                        }
                    }
                }
                changed = self.wait_for_folders(&machine, awaited) => match changed {
                    Ok(changed) => {
                        let ids = changed
                            .folders
                            .into_iter()
                            .map(|folder| folder.folder_id)
                            .chain(changed.gone)
                            .collect::<HashSet<_>>();
                        for (id, known) in &mut known {
                            known.changed |= ids.contains(id.as_str());
                        }
                    }
                    Err(error) => {
                        tracing::debug!(environment_id = %self.environment_id, %error, "waiting for changes on a machine failed");
                        if error.is_connection_lost() || !is_usable(&machine) {
                            continue;
                        }
                        tokio::time::sleep(self.timing.retry).await;
                    }
                }
            }
            client = Some(machine);
        }
    }

    fn note(&self, known: &mut HashMap<VfsWorkspaceId, Known>, ended: EndedSync) {
        let Some(known) = known
            .get_mut(&ended.connection.workspace_id)
            .filter(|known| known.connection == ended.connection.connection)
        else {
            return;
        };
        known.running = false;
        known.not_before = None;
        let now = Instant::now();
        match ended.end {
            SyncEnd::Finished {
                change_count,
                again,
                refused,
            } => {
                known.change_count = Some(change_count);
                known.failures = 0;
                known.interruptions = 0;
                known.failed_revision = None;
                known.incomplete = if again { known.incomplete + 1 } else { 0 };
                known.refusals = if refused { known.refusals + 1 } else { 0 };
                known.retry_at = if again {
                    Some(now + self.timing.pause_after(known.incomplete))
                } else if refused {
                    // A program holds the file, or somebody has to do something.
                    Some(now + self.timing.pause_after(known.refusals + 3))
                } else {
                    None
                };
            }
            SyncEnd::Disconnected => {}
            SyncEnd::Interrupted => {
                known.interruptions += 1;
                known.retry_at = Some(now);
            }
            SyncEnd::NotOurs | SyncEnd::Unreachable => {
                known.not_before = Some(now + self.timing.retry);
                // It may have been a retry that nothing else asks for.
                known.retry_at = known.not_before;
            }
            SyncEnd::Failed => {
                known.not_before = Some(now + self.timing.retry);
                known.failures += 1;
                known.interruptions = 0;
                known.failed_revision = Some(ended.head_revision);
                known.retry_at = Some(now + self.timing.pause_after(known.failures));
            }
        }
    }

    /// A connection to the machine, as soon as it is there without being woken. `None`
    /// when it has no connected workspaces any more.
    async fn reach(&self) -> Option<DataClient> {
        let mut changes = self.subscribe();
        let mut requested_since: Option<Instant> = None;
        let mut absences = 0;
        loop {
            let presence = self.route.presence().await;
            let absence = match self.route.dial().await {
                Ok(client) if client.initialize_response().capabilities.folder.is_some() => {
                    return Some(client);
                }
                Ok(client) => {
                    let _ = client.close().await;
                    Absence::Unusable(
                        "the daemon of the machine cannot hold folders in sync; it needs an update"
                            .to_owned(),
                    )
                }
                Err(absence) => absence,
            };
            let (status, message) = match absence {
                Absence::Waiting(message) => (WorkspaceSyncStatus::Waiting, message),
                Absence::Unusable(message) => (WorkspaceSyncStatus::Stopped, message),
            };
            let dialed = Instant::now();
            // Known once nobody waits for the machine.
            let mut pause = None;
            loop {
                changes.seen();
                let looked = self
                    .connections
                    .read_command_folders(&self.environment_id, None)
                    .await;
                let requested = match looked {
                    Ok(looked) if looked.folders.is_empty() => return None,
                    Ok(looked) => looked.folders.iter().any(CommandFolder::has_open_request),
                    Err(_) => false,
                };
                if requested && pause.is_some() {
                    // Everybody who asked before has an answer, so this is somebody new.
                    absences = 0;
                    break;
                }
                // Whoever asks for a sync has just used the machine, so it is probably
                // about to answer.
                if requested && status == WorkspaceSyncStatus::Waiting {
                    let since = *requested_since.get_or_insert_with(Instant::now);
                    if since.elapsed() < self.timing.requested {
                        tokio::time::sleep(self.timing.requested_pause).await;
                        break;
                    }
                }
                requested_since = None;
                let suspended = self
                    .connections
                    .suspend_syncs(
                        &self.environment_id,
                        self.owner,
                        status,
                        &message,
                        true,
                        crate::environments::lifecycle::clock_ms(),
                    )
                    .await;
                if let Err(error) = suspended {
                    tracing::warn!(environment_id = %self.environment_id, %error, "could not record why folders are not synced");
                }
                let pause = *pause.get_or_insert_with(|| {
                    absences += 1;
                    self.timing.pause_after_absence(absences)
                });
                let left = pause.saturating_sub(dialed.elapsed());
                if left.is_zero() {
                    break;
                }
                tokio::select! {
                    () = changes.changed() => {}
                    () = tokio::time::sleep(left) => break,
                }
                // Our own notes about the folders are changes too.
                if self.route.presence().await != presence {
                    absences = 0;
                    break;
                }
            }
        }
    }

    /// End every folder that the daemon has and nobody is connected to any more.
    async fn disconnect_others(
        &self,
        machine: &DataClient,
        connected: &HashMap<&VfsWorkspaceId, u64>,
    ) {
        let listed = machine
            .call_with_timeout::<FolderList>(&ListFoldersParams {}, SHORT)
            .await;
        let folders = match listed {
            Ok(listed) => listed.folders,
            Err(error) => {
                tracing::debug!(environment_id = %self.environment_id, %error, "could not list the folders of a machine");
                return;
            }
        };
        let others: Vec<_> = folders
            .into_iter()
            .filter(|folder| {
                !connected.iter().any(|(id, connection)| {
                    id.as_str() == folder.folder_id && *connection >= folder.connection
                })
            })
            .collect();
        if others.is_empty() {
            return;
        }
        let numbers: Vec<u64> = others.iter().map(|folder| folder.connection).collect();
        let in_use = match self.connections.connections_in_use(&numbers).await {
            Ok(in_use) => in_use,
            Err(error) => {
                tracing::warn!(environment_id = %self.environment_id, %error, "could not look up the connections of a machine");
                return;
            }
        };
        for folder in others {
            if !in_use.contains(&folder.connection) {
                self.disconnect_folder(machine, folder.folder_id, folder.connection)
                    .await;
            }
        }
    }

    async fn disconnect_folder(&self, machine: &DataClient, folder_id: String, connection: u64) {
        let params = DisconnectFolderParams {
            folder_id,
            connection,
        };
        if let Err(error) = machine
            .call_with_timeout::<FolderDisconnect>(&params, SHORT)
            .await
        {
            // The next connection to the machine tries it again.
            tracing::debug!(environment_id = %self.environment_id, folder_id = params.folder_id, %error, "could not disconnect a folder");
        }
    }

    async fn wait_for_folders(
        &self,
        machine: &DataClient,
        folders: Vec<AwaitedFolder>,
    ) -> Result<WaitFoldersResponse, ClientError> {
        if folders.is_empty() {
            return std::future::pending().await;
        }
        let longest = Duration::from_millis(machine.initialize_response().limits.max_wait_ms);
        machine
            .wait_folders(&WaitFoldersParams {
                folders,
                settle_ms: millis(self.timing.settle),
                wait_ms: millis(self.timing.wait.min(longest)),
            })
            .await
    }

    /// One sync of one folder, and what is known afterwards.
    async fn sync(
        &self,
        machine: &DataClient,
        key: &WorkspaceConnection,
        attempt: Attempt,
    ) -> SyncEnd {
        let queued = Instant::now();
        // The record says whether it is the first sync, and is read again below.
        let record = match self.begin(key).await {
            Ok(Some(record)) => record,
            Ok(None) => return SyncEnd::NotOurs,
            Err(end) => return end,
        };
        let places = if record.sync.synced.is_some() {
            &self.capacity.ordinary
        } else if self.is_large(key).await {
            &self.capacity.large_first
        } else {
            &self.capacity.small_first
        };
        let (record, _place) = match places.free(self.universe_id) {
            Some(place) => (record, place),
            None => {
                let place = places.next(self.universe_id).await;
                // Requests that came in the meantime are answered as well.
                match self.begin(key).await {
                    Ok(Some(record)) => (record, place),
                    Ok(None) => return SyncEnd::NotOurs,
                    Err(end) => return end,
                }
            }
        };
        let epoch = record.sync.epoch;
        let started = Instant::now();
        let cancel = CancellationToken::new();
        let fence = Arc::new(FencedWorkspaces {
            workspaces: self.workspaces.clone(),
            connections: self.connections.clone(),
            connection: key.clone(),
            epoch,
            owner: self.owner,
            lost: AtomicBool::new(false),
        });
        let work = self.sync_folder(machine, &record, fence.clone(), attempt, &cancel);
        let result = tokio::select! {
            result = work => result,
            () = self.watch_over(key, epoch) => return SyncEnd::NotOurs,
        };
        if fence.lost.load(Ordering::Relaxed) {
            return SyncEnd::NotOurs;
        }
        let stats = match &result {
            Ok(outcome) => outcome.stats,
            Err(failed) => failed.stats,
        };
        tracing::debug!(
            environment_id = %key.environment_id,
            workspace_id = %key.workspace_id,
            epoch,
            messages = stats.messages,
            received_bytes = stats.received_bytes,
            sent_bytes = stats.sent_bytes,
            scanned_entries = stats.scanned_entries,
            applied_changes = stats.applied_changes,
            duration_ms = millis(started.elapsed()),
            queued_ms = millis(started - queued),
            finished = result.is_ok(),
            "workspace sync"
        );
        match result {
            Ok(outcome) => self.finish(machine, &record, outcome, attempt).await,
            Err(failed) => self.fail(machine, &record, failed, attempt).await,
        }
    }

    async fn is_large(&self, key: &WorkspaceConnection) -> bool {
        let workspace = self.workspaces.read_workspace(&key.workspace_id).await;
        // If it cannot be read, the sync says what is wrong.
        workspace.is_ok_and(|workspace| workspace.head_totals.files > LARGE_FIRST_SYNC)
    }

    async fn begin(
        &self,
        key: &WorkspaceConnection,
    ) -> Result<Option<EnvironmentWorkspaceRecord>, SyncEnd> {
        self.connections
            .begin_sync(key, self.owner)
            .await
            .map_err(|error| {
                tracing::warn!(environment_id = %key.environment_id, workspace_id = %key.workspace_id, %error, "could not begin a workspace sync");
                SyncEnd::Failed
            })
    }

    async fn sync_folder(
        &self,
        remote: &DataClient,
        record: &EnvironmentWorkspaceRecord,
        workspaces: Arc<FencedWorkspaces>,
        attempt: Attempt,
        cancel: &CancellationToken,
    ) -> Result<SyncOutcome, FailedSync> {
        let target = FolderTarget {
            folder_id: record.workspace_id.to_string(),
            connection: record.connection,
            path: record.path.clone(),
            access: record.access,
            patterns: record.patterns.clone(),
            limits: FolderLimits {
                max_entries: MAX_WORKSPACE_ENTRIES,
                max_new_files: record.limits.max_new_files,
                max_new_bytes: record.limits.max_new_bytes,
                max_file_bytes: record.limits.max_file_bytes,
            },
            max_files: u64::from(MAX_WORKSPACE_FILES),
            workspace_id: record.workspace_id.clone(),
            environment_id: record.environment_id.to_string(),
        };
        let epoch = record.sync.epoch;
        if !record.sync.established {
            // Refuses a folder that is not empty. From now on, it is taken as it is.
            let status = connect_folder(remote, &target).await?;
            let established = self
                .connections
                .establish_folder(&record.key(), epoch, status.path.as_str())
                .await
                .map_err(|error| SyncFailure::Storage(error.to_string()))?;
            if !established {
                workspaces.lost.store(true, Ordering::Relaxed);
                return Err(SyncFailure::Cancelled.into());
            }
        }
        let synced = record.sync.synced.as_ref().map(|synced| Synced {
            state: synced.state,
            revision: synced.revision,
            snapshot_ref: synced.snapshot_ref.clone(),
        });
        let mut sync = WorkspaceSync::new(self.blobs.clone(), self.blob_graph.clone(), workspaces)
            .with_limits(self.capacity.transfers.clone());
        if attempt.compare_all {
            sync = sync.comparing_all();
        }
        if record.has_open_save() || is_disconnecting(record) {
            // Somebody relies on it that everything is there afterwards. A command does
            // not: two machines that rewrite the same file would chase each other.
            sync = sync.saving_all();
        }
        if record.sync.awaits_earlier_changes {
            sync = sync.keeping_replaced();
        }
        sync.sync_folder(remote, &target, synced.as_ref(), epoch, cancel)
            .await
            .map_err(|error| FailedSync {
                failure: error.failure,
                replaced: error.replaced,
                stats: error.stats,
            })
    }

    /// Returns when the sync may not go on, because another one has started or the
    /// connection has ended. Until then, everybody sees that it is under way.
    async fn watch_over(&self, key: &WorkspaceConnection, epoch: u64) {
        loop {
            tokio::time::sleep(self.timing.watch).await;
            let current = self
                .connections
                .advance_sync(key, epoch, crate::environments::lifecycle::clock_ms())
                .await;
            if matches!(current, Ok(false)) {
                return;
            }
        }
    }

    async fn finish(
        &self,
        machine: &DataClient,
        record: &EnvironmentWorkspaceRecord,
        outcome: SyncOutcome,
        attempt: Attempt,
    ) -> SyncEnd {
        // What a machine may only read has nothing to save.
        let all_saved =
            record.access == FolderAccess::Read || (!outcome.again && outcome.unsaved.is_empty());
        let mut refused: Vec<_> = outcome
            .refused
            .into_iter()
            .map(|change| WorkspaceRefusedChange {
                path: change.path,
                message: change.message,
            })
            .collect();
        refused.sort_by(|left, right| left.path.cmp(&right.path));
        let end = SyncEnd::Finished {
            change_count: outcome.change_count,
            again: outcome.again,
            refused: !refused.is_empty(),
        };
        if record.sync.synced.is_none()
            && let Some(first) = refused.first()
            && !self.has_files(&outcome.synced.snapshot_ref).await
        {
            // Nothing should run in an empty folder.
            let message = format!(
                "nothing could be written into the folder: {}: {}",
                first.path, first.message
            );
            let failure = RecordedFailure {
                end: SyncEnd::Failed,
                status: WorkspaceSyncStatus::Stopped,
                message,
                answers: Some(record.sync.requested),
            };
            return self
                .record_failure(record, failure, outcome.replaced, attempt)
                .await;
        }
        if record.sync.awaits_earlier_changes && outcome.again && !attempt.compare_all {
            // The machine names files that are in the way only now, and the next sync
            // keeps them. So this was not the first complete one.
            let failure = RecordedFailure {
                end,
                status: WorkspaceSyncStatus::Syncing,
                message: String::new(),
                answers: None,
            };
            return self
                .record_failure(record, failure, outcome.replaced, attempt)
                .await;
        }
        // The next sync brings what this one left out, unless it goes on like that.
        let answers = if !outcome.again || attempt.answer {
            record.sync.requested
        } else {
            record.sync.completed
        };
        let recorded = self
            .connections
            .finish_sync(FinishWorkspaceSync {
                environment_id: record.environment_id.clone(),
                workspace_id: record.workspace_id.clone(),
                connection: record.connection,
                epoch: record.sync.epoch,
                answers,
                all_saved,
                synced: WorkspaceSynced {
                    state: outcome.synced.state,
                    revision: outcome.synced.revision,
                    snapshot_ref: outcome.synced.snapshot_ref,
                },
                folder_path: outcome.folder_path.as_str().to_owned(),
                left_behind: outcome.left_behind,
                refused,
                replaced: replaced_files(outcome.replaced),
                at_ms: crate::environments::lifecycle::clock_ms(),
            })
            .await;
        match recorded {
            Ok(true) => {}
            Ok(false) => return SyncEnd::NotOurs,
            Err(error) => {
                tracing::warn!(environment_id = %record.environment_id, workspace_id = %record.workspace_id, %error, "could not record a workspace sync");
                return SyncEnd::Failed;
            }
        }
        if is_disconnecting(record) && all_saved {
            // First here: the folder is found again if the machine is lost in between.
            let removed = self
                .connections
                .remove_connected_workspace(&record.key(), true)
                .await;
            if matches!(removed, Ok(true)) {
                self.disconnect_folder(machine, record.workspace_id.to_string(), record.connection)
                    .await;
                return SyncEnd::Disconnected;
            }
        }
        end
    }

    async fn has_files(&self, tree: &BlobRef) -> bool {
        match vfs::tree_totals(&*self.blobs, tree).await {
            Ok(totals) => totals.files > 0,
            // The next sync finds out.
            Err(_) => true,
        }
    }

    async fn fail(
        &self,
        machine: &DataClient,
        record: &EnvironmentWorkspaceRecord,
        failed: FailedSync,
        attempt: Attempt,
    ) -> SyncEnd {
        let failure = failed.failure;
        tracing::debug!(environment_id = %record.environment_id, workspace_id = %record.workspace_id, error = %failure, "a workspace sync failed");
        let answered = Some(record.sync.requested);
        let (end, status, message, answers) = match &failure {
            SyncFailure::Cancelled | SyncFailure::Superseded => return SyncEnd::NotOurs,
            // Commands wait from now on, as for a new connection.
            SyncFailure::FolderIsFresh => {
                let at_ms = crate::environments::lifecycle::clock_ms();
                let forgotten = self
                    .connections
                    .forget_synced(&record.key(), record.sync.epoch, at_ms)
                    .await;
                return match forgotten {
                    Ok(true) => SyncEnd::Interrupted,
                    Ok(false) => SyncEnd::NotOurs,
                    Err(error) => {
                        tracing::warn!(environment_id = %record.environment_id, workspace_id = %record.workspace_id, %error, "could not record that a folder is new");
                        SyncEnd::Failed
                    }
                };
            }
            SyncFailure::MachineUnreachable(_) if is_usable(machine) => (
                SyncEnd::Failed,
                WorkspaceSyncStatus::Waiting,
                "the machine did not answer as expected".to_owned(),
                answered,
            ),
            SyncFailure::MachineUnreachable(_) => (
                SyncEnd::Unreachable,
                WorkspaceSyncStatus::Waiting,
                "the machine was lost during the sync".to_owned(),
                None,
            ),
            SyncFailure::Interrupted(_) if !attempt.last_try => (
                SyncEnd::Interrupted,
                WorkspaceSyncStatus::Syncing,
                String::new(),
                None,
            ),
            SyncFailure::Interrupted(_) | SyncFailure::FolderUnavailable(_) => (
                SyncEnd::Failed,
                WorkspaceSyncStatus::Waiting,
                failure.to_string(),
                answered,
            ),
            // What a database says is not for everybody.
            SyncFailure::Storage(error) => {
                tracing::warn!(environment_id = %record.environment_id, workspace_id = %record.workspace_id, %error, "the storage failed during a workspace sync");
                (
                    SyncEnd::Failed,
                    WorkspaceSyncStatus::Waiting,
                    "Lightspeed could not reach its storage".to_owned(),
                    answered,
                )
            }
            SyncFailure::FolderRefused {
                reason: Some(PreconditionReason::NotEmpty),
                ..
            } => (
                SyncEnd::Failed,
                WorkspaceSyncStatus::Stopped,
                "there is something in the folder already; a workspace needs an empty folder or one that does not exist yet".to_owned(),
                answered,
            ),
            SyncFailure::FolderRefused { .. }
            | SyncFailure::Unsupported(_)
            | SyncFailure::LimitExceeded { .. }
            | SyncFailure::WorkspaceGone => (
                SyncEnd::Failed,
                WorkspaceSyncStatus::Stopped,
                failure.to_string(),
                answered,
            ),
        };
        let failure = RecordedFailure {
            end,
            status,
            message,
            answers,
        };
        self.record_failure(record, failure, failed.replaced, attempt)
            .await
    }

    async fn record_failure(
        &self,
        record: &EnvironmentWorkspaceRecord,
        failure: RecordedFailure,
        replaced: Vec<ReplacedFile>,
        attempt: Attempt,
    ) -> SyncEnd {
        let RecordedFailure {
            end,
            status,
            message,
            answers,
        } = failure;
        if answers.is_none() && replaced.is_empty() {
            // The next sync or the next look at the machine says more.
            return end;
        }
        let recorded = self
            .connections
            .fail_sync(FailWorkspaceSync {
                environment_id: record.environment_id.clone(),
                workspace_id: record.workspace_id.clone(),
                connection: record.connection,
                epoch: record.sync.epoch,
                answers: answers.unwrap_or(record.sync.failed),
                status,
                message,
                revision: answers.map(|_| attempt.head_revision),
                replaced: replaced_files(replaced),
                at_ms: crate::environments::lifecycle::clock_ms(),
            })
            .await;
        match recorded {
            Ok(true) => end,
            Ok(false) => SyncEnd::NotOurs,
            Err(error) => {
                tracing::warn!(environment_id = %record.environment_id, workspace_id = %record.workspace_id, %error, "could not record a failed workspace sync");
                end
            }
        }
    }
}

struct RecordedFailure {
    end: SyncEnd,
    status: WorkspaceSyncStatus,
    message: String,
    /// The requests that it answers. Without them, only what was replaced is worth
    /// telling.
    answers: Option<u64>,
}

struct FailedSync {
    failure: SyncFailure,
    replaced: Vec<ReplacedFile>,
    stats: SyncStats,
}

impl From<SyncFailure> for FailedSync {
    fn from(failure: SyncFailure) -> Self {
        Self {
            failure,
            replaced: Vec::new(),
            stats: SyncStats::default(),
        }
    }
}

fn is_disconnecting(record: &EnvironmentWorkspaceRecord) -> bool {
    record.is_disconnecting(crate::environments::lifecycle::clock_ms())
}

fn replaced_files(files: Vec<ReplacedFile>) -> Vec<ReplacedWorkspaceFile> {
    files
        .into_iter()
        .map(|file| ReplacedWorkspaceFile {
            path: file.path,
            because: match file.workspace {
                WorkspaceChange::Changed => ReplacedBecause::Changed,
                WorkspaceChange::Deleted => ReplacedBecause::Deleted,
                WorkspaceChange::ReadOnly => ReplacedBecause::ReadOnly,
            },
            kept_revision: file.kept_revision,
        })
        .collect()
}

/// Once an answer is overdue, the machine is probably gone or asleep.
fn is_usable(client: &DataClient) -> bool {
    !client.is_closed() && !client.is_overdue()
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

async fn at(time: Option<Instant>) {
    match time {
        Some(time) => tokio::time::sleep_until(time).await,
        None => std::future::pending().await,
    }
}

async fn any_changed(heads: &mut HashMap<VfsWorkspaceId, watch::Receiver<u64>>) {
    if heads.is_empty() {
        return std::future::pending().await;
    }
    let changes = heads.values_mut().map(|head| Box::pin(head.changed()));
    let _ = futures_util::future::select_all(changes).await;
}

/// The workspaces, as one sync may change them: a commit counts only while the sync is
/// the latest one of its connection and this process has the lease.
struct FencedWorkspaces {
    workspaces: Arc<dyn VfsWorkspaceStore>,
    connections: Arc<dyn EnvironmentWorkspaceStore>,
    connection: WorkspaceConnection,
    epoch: u64,
    owner: Uuid,
    lost: AtomicBool,
}

#[async_trait]
impl VfsWorkspaceStore for FencedWorkspaces {
    async fn commit_workspace(
        &self,
        request: CommitWorkspace,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
        self.connections
            .commit_sync(&self.connection, self.epoch, self.owner, request)
            .await?
            .ok_or_else(|| {
                self.lost.store(true, Ordering::Relaxed);
                VfsCatalogError::Store {
                    message: "somebody else syncs this folder by now".to_owned(),
                }
            })
    }

    async fn create_workspace(
        &self,
        record: CreateVfsWorkspaceRecord,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
        self.workspaces.create_workspace(record).await
    }

    async fn read_workspace(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
        self.workspaces.read_workspace(workspace_id).await
    }

    async fn list_workspaces(&self) -> Result<Vec<VfsWorkspaceRecord>, VfsCatalogError> {
        self.workspaces.list_workspaces().await
    }

    async fn list_revisions(
        &self,
        workspace_id: &VfsWorkspaceId,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<VfsWorkspaceRevision>, VfsCatalogError> {
        self.workspaces
            .list_revisions(workspace_id, before, limit)
            .await
    }

    async fn read_revision(
        &self,
        workspace_id: &VfsWorkspaceId,
        revision: u64,
    ) -> Result<VfsWorkspaceRevision, VfsCatalogError> {
        self.workspaces.read_revision(workspace_id, revision).await
    }

    async fn delete_workspace(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
        self.workspaces.delete_workspace(workspace_id).await
    }
}
