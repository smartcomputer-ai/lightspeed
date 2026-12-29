//! `folder/*`: folders that are kept the same as a tree of the runtime.
//!
//! The runtime starts every sync. This side knows what both had in common
//! ([`index`]), finds what differs ([`compare`]), hands out and takes in
//! contents ([`received`]), and makes changes ([`apply`]).
//!
//! One thing happens to a folder at a time, on a blocking thread: whoever
//! holds its [`Work`]. What others only need to look at is in [`Live`].
//!
//! Three things make a comparison necessary: a request for one, a command that
//! relies on a folder nobody may have changed, and `folder/wait`. All of them
//! share one that began late enough.

mod apply;
mod compare;
mod index;
mod received;
mod rules;
mod spelling;
#[cfg(test)]
mod tests;
mod wait;
mod watch;

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ffi::OsString,
    io::{Read as _, Seek as _, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use environment_protocol::{
    bytes::encode_hex,
    data::{
        folder::{
            ApplyFolderChangesParams, ApplyFolderChangesResponse, ConnectFolderParams,
            DisconnectFolderParams, DisconnectFolderResponse, ExpectedEntry, FolderAccess,
            FolderCondition, FolderContent, FolderEntry, FolderPath, FolderStatus, LeftBehind,
            LeftBehindReason, ListFoldersResponse, ListMissingContentParams,
            ListMissingContentResponse, NotAppliedReason, PartialContent, ReadFolderContentParams,
            ReadFolderContentResponse, RequiredFolder, ScanFolderParams, ScanFolderResponse,
            WantedContent, WriteFolderContentParams, WriteFolderContentResponse,
        },
        fs::TreeContent,
        handshake::FolderCeilings,
    },
    error::{Capability, PreconditionReason, ProtocolError, ProtocolErrorKind},
    ids::validate_general_id,
    limits::{MAX_PATH_BYTES, MAX_RESULT_BYTES},
    paths::{ContentDigest, EnvironmentPath, TreePath},
};
use ignore::gitignore::Gitignore;
use sha2::{Digest as _, Sha256};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, watch as signal};

use self::{
    apply::{Applier, Step, StepHook, recover},
    compare::{Comparison, Entry, Input, Left, Opener, compare, count_files},
    index::{Content, Finish, Index, Mark, OpenError, Record, RootIdentity, Stamp},
    received::Received,
    watch::Watch,
};
use crate::filesystem::{
    Confinement, DEFAULT_DIRECTORY_MODE, Directory, EntryStat, Lookup, io_error,
};

/// Below the state directory: one directory for each folder.
const DIRECTORY: &str = "folders";
/// A file that is reported more often within a minute is reported once a
/// minute from then on.
const MAX_REPORTS: usize = 5;
const REPORTS_WINDOW: Duration = Duration::from_secs(60);
/// How long the count of files that stay behind is good.
const COUNT_AGE: Duration = Duration::from_secs(300);
/// How long one scan may count them.
const COUNT_TIME: Duration = Duration::from_millis(250);
/// After this, files that were too new when they were read are old enough.
const SETTLE_AGAIN: Duration = Duration::from_millis(2_200);
const MAX_SETTLE_AGAIN: Duration = Duration::from_secs(10);
/// How old a comparison may be that a command relies on, where changes are
/// not reported and nothing of ours runs.
const TRUSTED_AGE: Duration = Duration::from_secs(2);

pub(crate) struct FolderConfig {
    pub confinement: Arc<Confinement>,
    /// Canonical default `cwd`, where relative folders begin.
    pub cwd: EnvironmentPath,
    pub state_dir: PathBuf,
    pub limits: FolderCeilings,
    pub max_wait_ms: u64,
}

/// The connected folders. Cheap to clone.
#[derive(Clone)]
pub(crate) struct FolderManager {
    inner: Arc<Inner>,
}

struct Inner {
    config: FolderConfig,
    /// Where the indexes are.
    directory: PathBuf,
    folders: Mutex<BTreeMap<String, Arc<Folder>>>,
    /// Indexes that could not be opened yet, and why. Which folders they are of
    /// is only in them, but their names tell those that somebody asks for.
    unopened: Mutex<BTreeMap<PathBuf, String>>,
    /// Held while these are tried again.
    opening: AsyncMutex<()>,
    /// Held while a folder is connected or disconnected.
    connecting: AsyncMutex<()>,
    /// Comparisons and applies at the same time.
    heavy: Arc<Semaphore>,
    /// Another number whenever something about a folder is new.
    news: Arc<signal::Sender<u64>>,
    /// Commands that run now.
    running: AtomicUsize,
    /// What finished commands left running.
    leftovers: Mutex<Vec<Box<dyn Fn() -> bool + Send>>>,
}

struct Folder {
    id: String,
    directory: PathBuf,
    work: Arc<AsyncMutex<Work>>,
    live: Arc<Mutex<Live>>,
    /// Disconnected; whoever still waits for its work finds nothing.
    closed: AtomicBool,
    /// Another comparison is due by itself.
    settling: AtomicBool,
}

/// What everybody may look at.
struct Live {
    status: FolderStatus,
    /// Grows whenever something may have changed the folder.
    activity: u64,
    active_at: Instant,
    /// The `activity` that the last comparison began with, and its time.
    compared: Option<(u64, Instant)>,
    /// When the last comparison ended, and how long it took.
    ended_at: Instant,
    took: Duration,
    /// When a file that is reported less often is due.
    due: Option<Instant>,
    /// An entry of the common state has a local change.
    changed: bool,
    /// The directory that the common state is about.
    identity: Option<RootIdentity>,
}

/// What one operation at a time works with.
struct Work {
    index: Index,
    received: Received,
    record: Record,
    patterns: Gitignore,
    /// Notes of an interrupted apply may be left.
    unfinished: bool,
    /// From the last comparison.
    left: Vec<Left>,
    held: HashSet<String>,
    /// What does not have to be watched.
    skipped: HashSet<String>,
    unavailable: Option<String>,
    counts: HashMap<String, (u32, bool, Instant)>,
    reports: HashMap<String, Reports>,
    pages: Option<Pages>,
    /// Contents that the runtime was told are here.
    claimed: HashSet<ContentDigest>,
    /// Contents of changes that this sync could not make.
    unused: HashSet<ContentDigest>,
    /// Entries whose last change was refused, and how they were then. As long as
    /// they are the same, trying again changes nothing.
    refused: HashMap<String, Refused>,
    /// Contents that a file should have and did not when it was copied.
    uncopyable: HashSet<ContentDigest>,
    /// Names that differ only in upper and lower case are one here. `None` until
    /// it was tried.
    ignores_case: Option<bool>,
    /// Entries that changed without anybody being told.
    muted: HashSet<String>,
    watch: Option<Watch>,
    /// Watching failed before.
    unwatchable: bool,
}

/// What an entry was when its change was refused: itself, and whether its
/// directory allows changes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Refused {
    entry: Option<Stamp>,
    directory_mode: Option<u32>,
}

impl Refused {
    fn now(opener: &mut Opener<'_>, path: &str) -> Self {
        let directory = opener.directory(compare::split(path).0);
        let directory = directory.and_then(EntryStat::of_directory);
        Self {
            directory_mode: directory.ok().map(|stat| stat.mode),
            entry: opener.stat(path).ok().map(|stat| Stamp::of(&stat)),
        }
    }
}

/// When a file was reported lately.
#[derive(Default)]
struct Reports {
    times: VecDeque<Instant>,
    stamp: Option<Stamp>,
    /// It changes too often.
    slow: bool,
}

impl Reports {
    fn waits_until(&self) -> Option<Instant> {
        self.slow.then(|| {
            let last = self.times.back().expect("a slow file was reported");
            *last + REPORTS_WINDOW
        })
    }

    fn add(&mut self, stamp: Option<Stamp>, now: Instant) {
        if self.stamp == stamp {
            return;
        }
        self.stamp = stamp;
        let last = self.times.back().copied();
        if self.slow && last.is_some_and(|last| now - last > 2 * REPORTS_WINDOW) {
            self.slow = false;
        }
        self.times.push_back(now);
        while self
            .times
            .front()
            .is_some_and(|first| now - *first > REPORTS_WINDOW)
        {
            self.times.pop_front();
        }
        self.slow |= self.times.len() > MAX_REPORTS;
    }
}

/// The answer of a scan that needs more than one message.
struct Pages {
    token: String,
    entries: Vec<FolderEntry>,
}

/// Where the directory of a folder is now.
enum Root {
    Here(Directory, RootIdentity),
    Missing,
    /// It cannot be told what is there.
    Unavailable(String),
}

impl FolderManager {
    /// Opens the folders that were connected before. One whose index is damaged
    /// is forgotten: the runtime connects it again. One that cannot be opened
    /// for another reason is tried again later.
    pub fn new(config: FolderConfig) -> anyhow::Result<Self> {
        let directory = config.state_dir.join(DIRECTORY);
        std::fs::create_dir_all(&directory)?;
        let news = Arc::new(signal::Sender::new(0));
        let mut folders = BTreeMap::new();
        let mut unopened = BTreeMap::new();
        for entry in std::fs::read_dir(&directory)? {
            let path = match entry {
                Ok(entry) if entry.path().is_dir() => entry.path(),
                // Something that is not ours.
                Ok(_) => continue,
                Err(error) => {
                    eprintln!("lightspeed-envd: {}: {error}", directory.display());
                    continue;
                }
            };
            unopened.insert(path, "it was not opened yet".to_owned());
        }
        open_folders(&mut unopened, &mut folders);
        let processors = std::thread::available_parallelism().map_or(2, usize::from);
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                directory,
                folders: Mutex::new(folders),
                unopened: Mutex::new(unopened),
                opening: AsyncMutex::new(()),
                connecting: AsyncMutex::new(()),
                heavy: Arc::new(Semaphore::new((processors / 2).max(2))),
                news,
                running: AtomicUsize::new(0),
                leftovers: Mutex::new(Vec::new()),
            }),
        })
    }

    fn all(&self) -> Vec<Arc<Folder>> {
        lock(&self.inner.folders).values().cloned().collect()
    }

    fn find(&self, id: &str) -> Option<Arc<Folder>> {
        lock(&self.inner.folders).get(id).cloned()
    }

    /// Tries once more to open what could not be opened: the index of the folder
    /// `id`, or of all without one.
    async fn open_rest(&self, id: Option<&str>) {
        let mut rest = {
            let unopened = lock(&self.inner.unopened);
            let index = id.map(|id| self.inner.directory.join(directory_name(id)));
            if index.map_or(unopened.is_empty(), |index| !unopened.contains_key(&index)) {
                return;
            }
            unopened.clone()
        };
        // One at a time: two would open the same index. It can take seconds, so
        // nobody waits for it with a lock that blocks a thread.
        let _opening = self.inner.opening.lock().await;
        rest.retain(|path, _| lock(&self.inner.unopened).contains_key(path));
        let tried: Vec<PathBuf> = rest.keys().cloned().collect();
        let opened = tokio::task::spawn_blocking(move || {
            let mut opened = BTreeMap::new();
            open_folders(&mut rest, &mut opened);
            (rest, opened)
        });
        if let Ok((rest, opened)) = opened.await {
            lock(&self.inner.folders).extend(opened);
            let mut unopened = lock(&self.inner.unopened);
            unopened.retain(|path, _| !tried.contains(path));
            unopened.extend(rest);
        }
    }

    /// Why a folder is not there although it was not forgotten.
    fn check_opened(&self, id: &str) -> Result<(), ProtocolError> {
        let index = self.inner.directory.join(directory_name(id));
        match lock(&self.inner.unopened).get(&index) {
            Some(why) => Err(ProtocolError::unavailable(format!(
                "the index of folder {id} cannot be opened: {why}"
            ))),
            None => Ok(()),
        }
    }

    /// The folder under exactly this connection.
    async fn connected(&self, id: &str, connection: u64) -> Result<Arc<Folder>, ProtocolError> {
        self.open_rest(Some(id)).await;
        self.check_opened(id)?;
        let folder = self.find(id).ok_or_else(|| not_connected(id))?;
        let current = lock(&folder.live).status.connection;
        if current > connection {
            return Err(superseded(format!(
                "folder {id} is connected under the higher number {current}"
            )));
        }
        if current < connection {
            return Err(not_connected(id));
        }
        Ok(folder)
    }

    /// Runs `work` on a blocking thread, with the folder for itself.
    async fn with_work<T: Send + 'static>(
        &self,
        folder: &Arc<Folder>,
        is_heavy: bool,
        work: impl FnOnce(&FolderManager, &Arc<Folder>, &mut Work) -> Result<T, ProtocolError>
        + Send
        + 'static,
    ) -> Result<T, ProtocolError> {
        let mut held = folder.work.clone().lock_owned().await;
        let permit = if is_heavy {
            let heavy = self.inner.heavy.clone();
            Some(heavy.acquire_owned().await.expect("never closed"))
        } else {
            None
        };
        let (manager, folder) = (self.clone(), folder.clone());
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if folder.closed.load(Ordering::Acquire) {
                return Err(not_connected(&folder.id));
            }
            work(&manager, &folder, &mut held)
        })
        .await
        .map_err(|error| ProtocolError::internal(format!("folder worker: {error}")))?
    }

    /// A comparison that began at `since` or later.
    async fn compare_since(
        &self,
        folder: &Arc<Folder>,
        since: Instant,
    ) -> Result<(), ProtocolError> {
        self.with_work(folder, true, move |manager, folder, work| {
            manager
                .compare_unless_done(folder, work, since, false)
                .map(drop)
        })
        .await
    }

    fn compare_unless_done(
        &self,
        folder: &Arc<Folder>,
        work: &mut Work,
        since: Instant,
        complete: bool,
    ) -> Result<Option<Vec<Entry>>, ProtocolError> {
        let done = lock(&folder.live)
            .compared
            .is_some_and(|(_, began)| began >= since);
        let is_enough = !complete
            || !work
                .left
                .iter()
                .any(|left| left.reason == LeftBehindReason::ChangesTooOften);
        if done && is_enough {
            return Ok(None);
        }
        self.compare_now(folder, work, complete).map(Some)
    }

    /// Compares the folder, stores what is new and tells everybody. Answers
    /// the entries, without those of a folder that is not there.
    fn compare_now(
        &self,
        folder: &Arc<Folder>,
        work: &mut Work,
        complete: bool,
    ) -> Result<Vec<Entry>, ProtocolError> {
        let began = Instant::now();
        let activity = lock(&folder.live).activity;
        let mut news = false;
        let mut entries = Vec::new();
        let mut unsettled = false;
        // Twice, if the folder is replaced while it is compared.
        for _ in 0..2 {
            let (root, identity) = match self.find_root(&work.record.path) {
                Root::Here(root, identity) => (root, identity),
                Root::Missing => {
                    news |= work.begin_anew(None)?;
                    news |= work.unavailable.take().is_some();
                    break;
                }
                Root::Unavailable(message) => {
                    news |= work.unavailable.as_ref() != Some(&message);
                    work.unavailable = Some(message);
                    break;
                }
            };
            if !work
                .record
                .identity
                .is_some_and(|known| known.is(&identity))
            {
                news |= work.begin_anew(Some(identity))?;
            }
            work.recover(&root)?;
            let comparison = match self.compare_root(work, &root, complete) {
                Ok(comparison) => comparison,
                Err(error) => {
                    // A list of the folder itself is needed for anything.
                    let message = format!("{}: {error}", work.record.path);
                    news |= work.unavailable.as_ref() != Some(&message);
                    work.unavailable = Some(message);
                    break;
                }
            };
            let still_here = matches!(
                self.find_root(&work.record.path),
                Root::Here(_, now) if now.is(&identity)
            );
            if !still_here {
                // What was missing may have gone with the folder.
                continue;
            }
            news |= work.unavailable.take().is_some();
            news |= work.store(&comparison)?;
            news |= work.forget_changed_refusals(&root);
            unsettled = comparison.unsettled;
            self.watch(folder, work, &comparison);
            entries = comparison.entries;
            entries.retain(|entry| !entry.row.is_empty());
            break;
        }
        let ended = Instant::now();
        let mut live = lock(&folder.live);
        live.compared = Some((activity, began));
        live.ended_at = ended;
        live.took = ended - began;
        live.due = work.next_due(ended);
        live.changed = work.has_local_change(&entries);
        if news {
            live.status.change_count += 1;
            if !live.status.watched {
                // The only sign of when it happened.
                live.active_at = ended;
            }
        }
        work.show(&mut live);
        drop(live);
        self.tell();
        if unsettled {
            self.settle_later(folder);
        }
        Ok(entries)
    }

    fn compare_root(
        &self,
        work: &Work,
        root: &Directory,
        complete: bool,
    ) -> std::io::Result<Comparison> {
        let rows = work.index.rows().map_err(std::io::Error::other)?;
        let now = Instant::now();
        let too_often = |path: &str| !complete && work.is_too_often(path, now);
        compare(
            &Input {
                root,
                record: &work.record,
                patterns: &work.patterns,
                confinement: &self.inner.config.confinement,
                too_often: &too_often,
                readers: std::thread::available_parallelism().map_or(2, |count| count.get().min(8)),
            },
            rows,
        )
    }

    fn find_root(&self, path: &EnvironmentPath) -> Root {
        let confinement = &self.inner.config.confinement;
        let root = match confinement.lookup(
            path,
            Lookup {
                no_symlinks: true,
                ..Lookup::NO_FOLLOW
            },
        ) {
            Ok(resolved) => resolved,
            Err(error) if error.kind() == ProtocolErrorKind::NotFound => return Root::Missing,
            Err(error) => return Root::Unavailable(error.message),
        };
        if !root.stat.is_some_and(|stat| stat.is_dir()) {
            return Root::Unavailable(format!("{} is not a directory", path));
        }
        let opened = root.open_directory().and_then(|directory| {
            let directory = directory.shared()?;
            let stat = directory.stat_with_birth(".".as_ref())?;
            Ok((directory, RootIdentity::of(&stat)))
        });
        match opened {
            Ok((directory, identity)) => Root::Here(directory, identity),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Root::Missing,
            Err(error) => Root::Unavailable(format!("{}: {error}", path)),
        }
    }

    fn watch(&self, folder: &Arc<Folder>, work: &mut Work, comparison: &Comparison) {
        if work.unwatchable {
            return;
        }
        if work.watch.is_none() {
            let (live, news) = (Arc::downgrade(&folder.live), self.inner.news.clone());
            let root = PathBuf::from(work.record.path.to_native());
            work.watch = Watch::start(&root, move || {
                if let Some(live) = Weak::upgrade(&live) {
                    let mut live = lock(&live);
                    live.activity += 1;
                    live.active_at = Instant::now();
                    drop(live);
                    news.send_modify(|number| *number = number.wrapping_add(1));
                }
            });
        }
        let covered = work
            .watch
            .as_mut()
            .and_then(|watch| watch.cover(&comparison.walked, work.skipped.clone()));
        let mut live = lock(&folder.live);
        live.status.watched = covered.is_some();
        match covered {
            // Something may have changed before the watch began.
            Some(true) => live.activity += 1,
            Some(false) => {}
            None => {
                work.watch = None;
                work.unwatchable = true;
            }
        }
    }

    fn tell(&self) {
        self.inner
            .news
            .send_modify(|number| *number = number.wrapping_add(1));
    }

    /// Reads files again that were too new, before somebody has to wait for it.
    fn settle_later(&self, folder: &Arc<Folder>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if folder.settling.swap(true, Ordering::AcqRel) {
            return;
        }
        // Where that takes long, not all the time.
        let took = lock(&folder.live).took;
        let after = SETTLE_AGAIN.max(took * 5).min(MAX_SETTLE_AGAIN);
        let (inner, folder) = (Arc::downgrade(&self.inner), Arc::downgrade(folder));
        runtime.spawn(async move {
            tokio::time::sleep(after).await;
            if let (Some(inner), Some(folder)) = (inner.upgrade(), folder.upgrade()) {
                folder.settling.store(false, Ordering::Release);
                let manager = FolderManager { inner };
                let _ = manager.compare_since(&folder, Instant::now()).await;
            }
        });
    }

    /// `folder/connect`.
    pub async fn connect(
        &self,
        params: ConnectFolderParams,
    ) -> Result<FolderStatus, ProtocolError> {
        let ceilings = &self.inner.config.limits;
        validate_general_id("folderId", &params.folder_id)
            .map_err(|error| ProtocolError::invalid_field("folderId", error.to_string()))?;
        for (field, value, ceiling) in [
            (
                "limits.maxEntries",
                u64::from(params.limits.max_entries),
                u64::from(ceilings.max_entries),
            ),
            (
                "limits.maxFileBytes",
                params.limits.max_file_bytes,
                ceilings.max_file_bytes,
            ),
        ] {
            if value > ceiling {
                return Err(ProtocolError::above_ceiling(field, value, ceiling));
            }
        }
        let patterns = rules::compile(&params.patterns)?;
        let _connecting = self.inner.connecting.lock().await;
        self.open_rest(Some(&params.folder_id)).await;
        self.check_opened(&params.folder_id)?;
        if let Some(folder) = self.find(&params.folder_id) {
            let current = lock(&folder.live).status.connection;
            if current > params.connection {
                return Err(superseded(format!(
                    "folder {} is connected under the higher number {current}",
                    params.folder_id
                )));
            }
            if current == params.connection {
                return self
                    .with_work(&folder, false, move |manager, folder, work| {
                        manager.change_settings(folder, work, params, patterns)
                    })
                    .await;
            }
            // Whatever comes of the new connection, the old one is over.
            self.forget(&folder).await?;
        }
        let manager = self.clone();
        tokio::task::spawn_blocking(move || manager.connect_new(params, patterns))
            .await
            .map_err(|error| ProtocolError::internal(format!("folder worker: {error}")))?
    }

    fn change_settings(
        &self,
        folder: &Arc<Folder>,
        work: &mut Work,
        params: ConnectFolderParams,
        patterns: Gitignore,
    ) -> Result<FolderStatus, ProtocolError> {
        let same_path = params.path == work.record.requested
            || matches!(&params.path, FolderPath::Absolute { path } if *path == work.record.path);
        if !same_path {
            return Err(ProtocolError::invalid_field(
                "path",
                format!(
                    "folder {} is at {}; another place needs a new connection",
                    params.folder_id, work.record.path
                ),
            ));
        }
        let mut record = work.record.clone();
        record.access = params.access;
        record.patterns = params.patterns;
        record.limits = params.limits;
        let mut live = lock(&folder.live);
        if record != work.record {
            work.index
                .write(|writer| writer.record(&record))
                .map_err(storage_error)?;
            work.record = record;
            work.patterns = patterns;
            live.activity += 1;
        }
        work.show(&mut live);
        let status = live.status.clone();
        drop(live);
        self.tell();
        Ok(status)
    }

    fn connect_new(
        &self,
        params: ConnectFolderParams,
        patterns: Gitignore,
    ) -> Result<FolderStatus, ProtocolError> {
        let config = &self.inner.config;
        let folders = self.all();
        if folders.len() >= config.limits.max_folders as usize {
            return Err(ProtocolError::above_ceiling(
                "folderId",
                folders.len() as u64 + 1,
                u64::from(config.limits.max_folders),
            ));
        }
        let requested = match &params.path {
            FolderPath::Absolute { path } => path.clone(),
            FolderPath::Relative { path } => config
                .cwd
                .join(path)
                .map_err(|error| ProtocolError::invalid_field("path", error.to_string()))?,
        };
        let others: Vec<EnvironmentPath> = folders
            .iter()
            .map(|folder| lock(&folder.live).status.path.clone())
            .collect();
        let (path, identity) = self.take_directory(&requested, params.adopt, &others)?;
        let record = Record {
            folder_id: params.folder_id.clone(),
            connection: params.connection,
            requested: params.path,
            path,
            access: params.access,
            patterns: params.patterns,
            limits: params.limits,
            epoch: 0,
            finished: true,
            state: None,
            highest_state: 0,
            fresh: true,
            identity: Some(identity),
            no_executables: false,
            finish: None,
        };
        let directory = self.inner.directory.join(directory_name(&params.folder_id));
        let folder = Folder::create(&directory, record, patterns)
            .inspect_err(|_| drop(std::fs::remove_dir_all(&directory)))?;
        let status = lock(&folder.live).status.clone();
        lock(&self.inner.folders).insert(params.folder_id, Arc::new(folder));
        self.tell();
        Ok(status)
    }

    /// Finds or makes the directory of a new folder.
    fn take_directory(
        &self,
        requested: &EnvironmentPath,
        adopt: bool,
        others: &[EnvironmentPath],
    ) -> Result<(EnvironmentPath, RootIdentity), ProtocolError> {
        let confinement = &self.inner.config.confinement;
        let io = |error| io_error(error, requested);
        let resolved = confinement.lookup(
            requested,
            Lookup::FOLLOW.allowing_missing().creating_parents(),
        )?;
        let created = resolved.created.clone();
        let taken = (|| {
            if resolved.is_root() {
                return Err(ProtocolError::failed_precondition(
                    PreconditionReason::FilesystemRoot,
                    "the filesystem root cannot be a folder",
                ));
            }
            confinement.refuse_containing_state(&resolved, requested)?;
            let path = confinement.wire_path(&resolved.segments).ok_or_else(|| {
                ProtocolError::invalid_field("path", "the directory has no UTF-8 path")
            })?;
            if let Some(other) = others.iter().find(|other| overlaps(&path, other)) {
                return Err(ProtocolError::already_exists(format!(
                    "{path} overlaps the folder at {other}"
                )));
            }
            match resolved.stat {
                None => {
                    resolved
                        .parent
                        .mkdir(&resolved.name, DEFAULT_DIRECTORY_MODE)
                        .map_err(io)?;
                    resolved.parent.sync().map_err(io)?;
                }
                Some(stat) if !stat.is_dir() => {
                    return Err(ProtocolError::failed_precondition(
                        PreconditionReason::NotDirectory,
                        format!("{requested} is not a directory"),
                    ));
                }
                Some(_) => {}
            }
            let directory = resolved.parent.child(&resolved.name).map_err(io)?;
            if !adopt && !directory.names().map_err(io)?.is_empty() {
                return Err(ProtocolError::failed_precondition(
                    PreconditionReason::NotEmpty,
                    format!("{requested} is not empty"),
                ));
            }
            let stat = directory.stat_with_birth(".".as_ref()).map_err(io)?;
            Ok((path, RootIdentity::of(&stat)))
        })();
        if taken.is_err() {
            drop(resolved);
            confinement.remove_created(&created);
        }
        taken
    }

    /// `folder/list`.
    pub async fn list(&self) -> ListFoldersResponse {
        self.open_rest(None).await;
        ListFoldersResponse {
            folders: self
                .all()
                .iter()
                .map(|folder| lock(&folder.live).status.clone())
                .collect(),
        }
    }

    /// `folder/disconnect`.
    pub async fn disconnect(
        &self,
        params: DisconnectFolderParams,
    ) -> Result<DisconnectFolderResponse, ProtocolError> {
        let _connecting = self.inner.connecting.lock().await;
        self.open_rest(Some(&params.folder_id)).await;
        self.check_opened(&params.folder_id)?;
        if let Some(folder) = self.find(&params.folder_id)
            && lock(&folder.live).status.connection <= params.connection
        {
            self.forget(&folder).await?;
        }
        Ok(DisconnectFolderResponse {})
    }

    async fn forget(&self, folder: &Arc<Folder>) -> Result<(), ProtocolError> {
        folder.closed.store(true, Ordering::Release);
        // Let what runs finish: it may be renaming files.
        let mut work = folder.work.clone().lock_owned().await;
        let directory = folder.directory.clone();
        tokio::task::spawn_blocking(move || {
            work.discard_staged();
            work.close().map_err(storage_error)?;
            drop(work);
            match std::fs::remove_dir_all(&directory) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(io_error(error, directory.display()))
                }
                _ => Ok(()),
            }
        })
        .await
        .map_err(|error| ProtocolError::internal(format!("folder worker: {error}")))??;
        lock(&self.inner.folders).remove(&folder.id);
        self.tell();
        Ok(())
    }

    /// `folder/scan`.
    pub async fn scan(
        &self,
        params: ScanFolderParams,
    ) -> Result<ScanFolderResponse, ProtocolError> {
        let since = Instant::now();
        let ceiling = self.inner.config.limits.max_page_entries;
        if params.limit == 0 {
            return Err(ProtocolError::invalid_field(
                "limit",
                "limit must be positive",
            ));
        }
        if params.limit > ceiling {
            return Err(ProtocolError::above_ceiling(
                "limit",
                u64::from(params.limit),
                u64::from(ceiling),
            ));
        }
        let folder = self.connected(&params.folder_id, params.connection).await?;
        let is_first = params.cursor.is_none();
        self.with_work(&folder, is_first, move |manager, folder, work| {
            manager.scan_page(folder, work, &params, since)
        })
        .await
    }

    fn scan_page(
        &self,
        folder: &Arc<Folder>,
        work: &mut Work,
        params: &ScanFolderParams,
        since: Instant,
    ) -> Result<ScanFolderResponse, ProtocolError> {
        work.check_epoch(params.epoch, params.cursor.is_none())?;
        if let Some(cursor) = &params.cursor {
            let status = lock(&folder.live).status.clone();
            let (entries, next_cursor) =
                work.page(cursor, params.limit as usize, MAX_RESULT_BYTES)?;
            return Ok(ScanFolderResponse {
                status,
                entries,
                next_cursor,
                left_behind: Vec::new(),
                unreported_count: 0,
            });
        }
        work.pages = None;
        if params.epoch > work.record.epoch {
            let mut record = work.record.clone();
            record.epoch = params.epoch;
            record.finished = false;
            record.finish = None;
            work.index
                .write(|writer| writer.record(&record))
                .map_err(storage_error)?;
            work.record = record;
            work.claimed.clear();
        }
        let entries = match self.compare_unless_done(folder, work, since, params.complete)? {
            Some(entries) => entries,
            None => work.entries()?,
        };
        let status = {
            let mut live = lock(&folder.live);
            work.show(&mut live);
            live.status.clone()
        };
        if status.condition == FolderCondition::Unavailable {
            return Ok(ScanFolderResponse {
                status,
                entries: Vec::new(),
                next_cursor: None,
                left_behind: Vec::new(),
                unreported_count: 0,
            });
        }
        let left_behind = self.left_behind(work);
        let unreported = entries.iter().filter(|entry| {
            entry.held && entry.row.common.is_some() && !entry.row.mark.not_storable()
        });
        let unreported_count = u32::try_from(unreported.count()).unwrap_or(u32::MAX);
        let reported = work.report(&entries, params.all);
        lock(&folder.live).due = work.next_due(Instant::now());
        let token = encode_hex(&rand::random::<[u8; 8]>());
        let budget = MAX_RESULT_BYTES.saturating_sub(encoded_length(&left_behind));
        work.pages = Some(Pages {
            token: token.clone(),
            entries: reported,
        });
        let (entries, next_cursor) =
            work.page(&format!("{token}-0"), params.limit as usize, budget)?;
        if next_cursor.is_none() {
            work.pages = None;
        }
        Ok(ScanFolderResponse {
            status,
            entries,
            next_cursor,
            left_behind,
            unreported_count,
        })
    }

    /// Everything that stays behind, with the number of files.
    fn left_behind(&self, work: &mut Work) -> Vec<LeftBehind> {
        let limits = &self.inner.config.limits;
        let Root::Here(root, _) = self.find_root(&work.record.path) else {
            return Vec::new();
        };
        let now = Instant::now();
        let deadline = now + COUNT_TIME;
        let mut opener = Opener::new(&root);
        let mut counts = HashMap::new();
        let mut left: Vec<LeftBehind> = work
            .left
            .iter()
            .map(|left| {
                let (file_count, file_count_truncated) = left.files.map_or_else(
                    || {
                        let known = work.counts.get(&left.path);
                        let count = known
                            .filter(|(.., at)| now - *at < COUNT_AGE)
                            .copied()
                            .unwrap_or_else(|| {
                                let path = if left.path == TreePath::ROOT {
                                    ""
                                } else {
                                    &left.path
                                };
                                let counted = opener
                                    .directory(path)
                                    .and_then(|directory| directory.try_clone())
                                    .map(|directory| {
                                        count_files(directory, limits.max_counted_files, deadline)
                                    });
                                let (count, truncated) = counted.unwrap_or((0, true));
                                (count, truncated, now)
                            });
                        counts.insert(left.path.clone(), count);
                        (count.0, count.1)
                    },
                    |files| (files, false),
                );
                LeftBehind {
                    path: wire_text(&left.path),
                    reason: left.reason,
                    file_count,
                    file_count_truncated,
                    unreported_change: left.unreported,
                }
            })
            .collect();
        work.counts = counts;
        // What is unsaved must not be cut off, and then the largest count.
        left.sort_by(|one, other| {
            let key =
                |left: &LeftBehind| (Reverse(left.unreported_change), Reverse(left.file_count));
            key(one)
                .cmp(&key(other))
                .then_with(|| one.path.cmp(&other.path))
        });
        left.truncate(limits.max_left_behind as usize);
        left
    }

    /// `folder/readContent`.
    pub async fn read_content(
        &self,
        params: ReadFolderContentParams,
    ) -> Result<ReadFolderContentResponse, ProtocolError> {
        self.check_count("files", params.files.len())?;
        self.check_bytes("maxBytes", params.max_bytes)?;
        if params.files.is_empty() {
            return Err(ProtocolError::invalid_field("files", "files names no file"));
        }
        if params.max_bytes == 0 {
            return Err(ProtocolError::invalid_field(
                "maxBytes",
                "maxBytes must be positive",
            ));
        }
        let folder = self.connected(&params.folder_id, params.connection).await?;
        let ReadFolderContentParams {
            files, max_bytes, ..
        } = params;
        let (root, files) = self
            .with_work(&folder, false, move |manager, _, work| {
                let root = match manager.find_root(&work.record.path) {
                    Root::Here(root, identity)
                        if work
                            .record
                            .identity
                            .is_some_and(|known| known.is(&identity)) =>
                    {
                        Some(root)
                    }
                    _ => None,
                };
                let mut found = Vec::with_capacity(files.len());
                for wanted in files {
                    let row = work
                        .index
                        .row(wanted.path.as_str())
                        .map_err(storage_error)?;
                    let seen = row
                        .seen
                        .filter(|seen| seen.content.digest() == Some(wanted.digest));
                    found.push((wanted, seen.and_then(|seen| seen.stamp)));
                }
                Ok((root, found))
            })
            .await?;
        // Without the folder for itself: a large file takes a while.
        tokio::task::spawn_blocking(move || {
            let contents = match &root {
                Some(root) => read_contents(root, &files, max_bytes),
                None => files.iter().map(|_| FolderContent::Changed {}).collect(),
            };
            Ok(ReadFolderContentResponse { contents })
        })
        .await
        .map_err(|error| ProtocolError::internal(format!("folder worker: {error}")))?
    }

    /// `folder/listMissing`.
    pub async fn list_missing(
        &self,
        params: ListMissingContentParams,
    ) -> Result<ListMissingContentResponse, ProtocolError> {
        self.check_count("digests", params.digests.len())?;
        let folder = self.connected(&params.folder_id, params.connection).await?;
        self.with_work(&folder, false, move |_, _, work| {
            let empty = ContentDigest::from_sha256(Sha256::digest([]).into());
            let mut wanted: HashSet<ContentDigest> = params.digests.iter().copied().collect();
            wanted.remove(&empty);
            let mut here = Vec::new();
            work.index
                .each_seen(|path, content| {
                    // What is in one that is held, nobody knows.
                    if let Some(digest) = content.digest()
                        && !work.held.contains(path)
                        && !work.uncopyable.contains(&digest)
                        && wanted.remove(&digest)
                    {
                        here.push(digest);
                    }
                })
                .map_err(storage_error)?;
            work.claimed.extend(here);
            let mut digests = Vec::new();
            for digest in params.digests {
                if wanted.remove(&digest)
                    && work
                        .index
                        .received(&digest)
                        .map_err(storage_error)?
                        .is_none()
                {
                    digests.push(digest);
                }
            }
            let partial = digests
                .iter()
                .filter_map(|digest| {
                    let offset = work.received.progress(digest)?;
                    Some(PartialContent {
                        digest: *digest,
                        offset,
                    })
                })
                .collect();
            Ok(ListMissingContentResponse { digests, partial })
        })
        .await
    }

    /// `folder/writeContent`.
    pub async fn write_content(
        &self,
        params: WriteFolderContentParams,
    ) -> Result<WriteFolderContentResponse, ProtocolError> {
        self.check_count("parts", params.parts.len())?;
        let bytes: u64 = params.parts.iter().map(|part| part.data.len() as u64).sum();
        self.check_bytes("parts", bytes)?;
        let ceiling = self.inner.config.limits.max_file_bytes;
        if let Some(part) = params.parts.iter().find(|part| part.size_bytes > ceiling) {
            return Err(ProtocolError::above_ceiling(
                "parts",
                part.size_bytes,
                ceiling,
            ));
        }
        let folder = self.connected(&params.folder_id, params.connection).await?;
        self.with_work(&folder, false, move |_, _, work| {
            work.check_epoch(params.epoch, false)?;
            work.received.write(&mut work.index, &params.parts)?;
            for part in &params.parts {
                work.uncopyable.remove(&part.digest);
            }
            Ok(WriteFolderContentResponse {})
        })
        .await
    }

    /// `folder/apply`.
    pub async fn apply(
        &self,
        params: ApplyFolderChangesParams,
    ) -> Result<ApplyFolderChangesResponse, ProtocolError> {
        self.apply_with(params, |_| Ok(())).await
    }

    async fn apply_with(
        &self,
        params: ApplyFolderChangesParams,
        step: impl Fn(Step) -> Result<(), ProtocolError> + Send + Sync + 'static,
    ) -> Result<ApplyFolderChangesResponse, ProtocolError> {
        self.check_count("changes", params.changes.len())?;
        self.check_changes(&params)?;
        let folder = self.connected(&params.folder_id, params.connection).await?;
        self.with_work(&folder, true, move |manager, folder, work| {
            manager.apply_now(folder, work, &params, &step)
        })
        .await
    }

    fn check_changes(&self, params: &ApplyFolderChangesParams) -> Result<(), ProtocolError> {
        let ceiling = self.inner.config.limits.max_file_bytes;
        for (index, change) in params.changes.iter().enumerate() {
            let invalid = |member: &str, message: &str| {
                ProtocolError::invalid_field(format!("changes[{index}].{member}"), message)
            };
            if change.path.is_root() {
                return Err(invalid("path", "the folder itself is not an entry"));
            }
            let expected = match &change.expected {
                ExpectedEntry::Entry { content } => Some(("expected.content", content)),
                _ => None,
            };
            let target = change.target.as_ref().map(|target| ("target", target));
            for (member, content) in expected.into_iter().chain(target) {
                if let TreeContent::File {
                    size_bytes, digest, ..
                } = content
                {
                    if digest.is_none() {
                        return Err(invalid(member, "a file has a digest"));
                    }
                    if *size_bytes > ceiling {
                        return Err(ProtocolError::above_ceiling(
                            format!("changes[{index}].{member}.sizeBytes"),
                            *size_bytes,
                            ceiling,
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn apply_now(
        &self,
        folder: &Arc<Folder>,
        work: &mut Work,
        params: &ApplyFolderChangesParams,
        step: StepHook<'_>,
    ) -> Result<ApplyFolderChangesResponse, ProtocolError> {
        let fingerprint = params.finish.map(|_| {
            let encoded = serde_json::to_vec(params).expect("params encode");
            encode_hex(&Sha256::digest(encoded))
        });
        if work.record.finished
            && params.epoch == work.record.epoch
            && let Some(finish) = &work.record.finish
            && Some(&finish.fingerprint) == fingerprint.as_ref()
        {
            return Ok(ApplyFolderChangesResponse {
                status: lock(&folder.live).status.clone(),
                not_applied: finish.not_applied.clone(),
            });
        }
        work.check_epoch(params.epoch, false)?;
        if let Some(state) = params.finish
            && state <= work.record.highest_state
        {
            return Err(ProtocolError::invalid_field(
                "finish",
                format!(
                    "finish must be higher than {}, the last state",
                    work.record.highest_state
                ),
            ));
        }
        let root = self.root_for_changes(folder, work)?;
        work.recover(&root)?;
        if work.record.state.is_some() && !params.changes.is_empty() {
            // Before anything moves: from now on some entries are ahead.
            work.record.state = None;
            work.index
                .write(|writer| writer.record(&work.record))
                .map_err(storage_error)?;
            work.show(&mut lock(&folder.live));
        }
        let ignores_case = *work
            .ignores_case
            .get_or_insert_with(|| apply::ignores_case(&root));
        work.unfinished = true;
        let mut applier = Applier {
            index: &mut work.index,
            received: &mut work.received,
            record: &mut work.record,
            root: &root,
            claimed: &work.claimed,
            held: &work.held,
            uncopyable: &mut work.uncopyable,
            used: Vec::new(),
            ignores_case,
            step,
        };
        let not_applied = applier.apply(&params.changes)?;
        let used = applier.used;
        work.unfinished = false;
        if let Err(error) = work.received.drop_used(&mut work.index, &used) {
            // The changes are made. This room comes free when the sync finishes.
            eprintln!("lightspeed-envd: could not drop used contents: {error}");
        }
        // They are in the folder now, for later changes of this sync.
        work.claimed.extend(used);
        for change in &params.changes {
            work.refused.remove(change.path.as_str());
        }
        let mut opener = Opener::new(&root);
        for refused in &not_applied {
            let change = &params.changes[refused.index as usize];
            if refused.reason == NotAppliedReason::Refused {
                let path = change.path.as_str();
                let now = Refused::now(&mut opener, path);
                work.refused.insert(path.to_owned(), now);
            }
            let target = change.target.as_ref();
            let digest = target
                .and_then(Content::from_wire)
                .and_then(Content::digest);
            work.unused.extend(digest);
        }
        if let (Some(state), Some(fingerprint)) = (params.finish, fingerprint) {
            let mut record = work.record.clone();
            record.state = Some(state);
            record.highest_state = state;
            record.finished = true;
            record.fresh = false;
            record.finish = Some(Finish {
                fingerprint,
                not_applied: not_applied.clone(),
            });
            let now = u64::try_from(now_ms()).unwrap_or(0);
            let kept = work
                .received
                .keep_unused(&work.index, &work.unused, &work.held, now)
                .map_err(storage_error)?;
            work.index
                .write(|writer| {
                    writer.clear_received()?;
                    for (digest, stored) in &kept {
                        writer.received(digest, *stored)?;
                    }
                    writer.record(&record)
                })
                .map_err(storage_error)?;
            work.record = record;
            work.received.clear(&kept);
            work.unused.clear();
            work.claimed.clear();
            work.pages = None;
        }
        let entries = work.entries()?;
        let mut live = lock(&folder.live);
        live.changed = work.has_local_change(&entries);
        work.show(&mut live);
        let status = live.status.clone();
        drop(live);
        self.tell();
        if entries.iter().any(|entry| {
            let seen = entry.row.seen;
            seen.is_some_and(|seen| !seen.settled)
        }) {
            self.settle_later(folder);
        }
        Ok(ApplyFolderChangesResponse {
            status,
            not_applied,
        })
    }

    /// The directory to change, made if the folder begins anew without one.
    fn root_for_changes(
        &self,
        folder: &Arc<Folder>,
        work: &mut Work,
    ) -> Result<Directory, ProtocolError> {
        let path = work.record.path.clone();
        let replaced = match (self.find_root(&work.record.path), work.record.identity) {
            (Root::Here(root, identity), Some(known)) if known.is(&identity) => return Ok(root),
            (Root::Unavailable(message), _) => return Err(ProtocolError::unavailable(message)),
            (Root::Missing, None) => {
                let (_, identity) = self.take_directory(&path, false, &[])?;
                let mut record = work.record.clone();
                record.identity = Some(identity);
                work.index
                    .write(|writer| writer.record(&record))
                    .map_err(storage_error)?;
                work.record = record;
                return match self.find_root(&work.record.path) {
                    Root::Here(root, now) if now.is(&identity) => Ok(root),
                    _ => Err(not_ready(format!("{path} was replaced"))),
                };
            }
            (Root::Here(_, identity), _) => Some(identity),
            (Root::Missing, Some(_)) => None,
        };
        // Whatever the changes expect was in another directory.
        work.begin_anew(replaced)?;
        let mut live = lock(&folder.live);
        live.activity += 1;
        live.status.change_count += 1;
        work.show(&mut live);
        drop(live);
        self.tell();
        Err(not_ready(format!(
            "{path} was removed or replaced since the scan"
        )))
    }

    fn check_count(&self, field: &str, count: usize) -> Result<(), ProtocolError> {
        let ceiling = u64::from(self.inner.config.limits.max_page_entries);
        if count as u64 > ceiling {
            return Err(ProtocolError::above_ceiling(field, count as u64, ceiling));
        }
        Ok(())
    }

    fn check_bytes(&self, field: &str, bytes: u64) -> Result<(), ProtocolError> {
        let ceiling = self.inner.config.limits.max_content_bytes;
        if bytes > ceiling {
            return Err(ProtocolError::above_ceiling(field, bytes, ceiling));
        }
        Ok(())
    }
}

/// What commands and file operations tell the folders. Also there if this
/// daemon has none.
#[derive(Clone, Default)]
pub struct FolderGate(Option<FolderManager>);

impl FolderGate {
    pub(crate) fn new(manager: Option<FolderManager>) -> Self {
        Self(manager)
    }

    pub(crate) fn manager(&self) -> Option<&FolderManager> {
        self.0.as_ref()
    }

    /// `folderNotReady` unless every folder is what a command needs. `field`
    /// is the wire path of the list.
    pub(crate) async fn require(
        &self,
        required: &[RequiredFolder],
        field: &str,
    ) -> Result<(), ProtocolError> {
        if required.is_empty() {
            return Ok(());
        }
        let Some(manager) = &self.0 else {
            return Err(ProtocolError::capability_unavailable(
                Capability::Folder,
                "this daemon does not serve connected folders",
            ));
        };
        let ceiling = u64::from(manager.inner.config.limits.max_folders);
        if required.len() as u64 > ceiling {
            return Err(ProtocolError::above_ceiling(
                field,
                required.len() as u64,
                ceiling,
            ));
        }
        for folder in required {
            manager.require(folder).await?;
        }
        Ok(())
    }

    /// A command begins; drop the answer when it has ended.
    pub(crate) fn command(&self) -> RunningCommand {
        if let Some(manager) = &self.0 {
            manager.inner.running.fetch_add(1, Ordering::AcqRel);
        }
        RunningCommand(self.0.clone())
    }

    /// Something in the filesystem was changed through the daemon.
    pub(crate) fn touched(&self) {
        if let Some(manager) = &self.0 {
            manager.touch();
        }
    }
}

pub(crate) struct RunningCommand(Option<FolderManager>);

impl RunningCommand {
    /// The command has ended, and `alive` says whether what it left still
    /// runs.
    pub fn leaves(&self, alive: impl Fn() -> bool + Send + 'static) {
        if let Some(manager) = &self.0
            && alive()
        {
            lock(&manager.inner.leftovers).push(Box::new(alive));
        }
    }
}

impl Drop for RunningCommand {
    fn drop(&mut self) {
        let Some(manager) = &self.0 else { return };
        manager.inner.running.fetch_sub(1, Ordering::AcqRel);
        manager.touch();
        // The next command probably relies on these.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        for folder in manager.all() {
            if lock(&folder.live).status.access == FolderAccess::Read {
                let manager = manager.clone();
                runtime.spawn(async move { manager.compare_since(&folder, Instant::now()).await });
            }
        }
    }
}

impl FolderManager {
    fn touch(&self) {
        let now = Instant::now();
        for folder in self.all() {
            let mut live = lock(&folder.live);
            live.activity += 1;
            live.active_at = now;
        }
        self.tell();
    }

    /// Something of ours may be writing now.
    fn is_busy(&self) -> bool {
        let mut leftovers = lock(&self.inner.leftovers);
        leftovers.retain(|alive| alive());
        self.inner.running.load(Ordering::Acquire) > 0 || !leftovers.is_empty()
    }

    /// Every failure is `folderNotReady`: that is what a command can be started
    /// without, and it may be the one that makes room on the disk.
    async fn require(&self, required: &RequiredFolder) -> Result<(), ProtocolError> {
        let id = &required.folder_id;
        self.open_rest(Some(id)).await;
        self.check_opened(id)
            .map_err(|error| not_ready(error.message))?;
        let folder = self
            .find(id)
            .ok_or_else(|| not_ready(format!("folder {id} is not connected")))?;
        let check = |live: &Live| {
            let status = &live.status;
            if status.connection != required.connection {
                return Err(not_ready(format!(
                    "folder {id} is connected under the number {}",
                    status.connection
                )));
            }
            if status.condition != FolderCondition::Known
                || status.state.is_none_or(|state| state < required.state)
            {
                return Err(not_ready(format!(
                    "folder {id} is not in the state {}",
                    required.state
                )));
            }
            Ok(())
        };
        let (place, takes_changes, is_watched, is_current) = {
            let live = lock(&folder.live);
            check(&live)?;
            let is_watched = live.status.watched;
            let is_current = live
                .compared
                .is_some_and(|(activity, _)| activity == live.activity)
                && (is_watched || live.ended_at.elapsed() < TRUSTED_AGE);
            (
                (live.status.path.clone(), live.identity),
                live.status.access == FolderAccess::Edit,
                is_watched,
                is_current,
            )
        };
        let was_compared = lock(&folder.live).compared.is_some();
        let is_enough = if takes_changes {
            was_compared
        } else {
            is_current && (is_watched || !self.is_busy())
        };
        if !is_enough || !self.is_in_place(place).await {
            self.compare_since(&folder, Instant::now())
                .await
                .map_err(|error| {
                    not_ready(format!("folder {id} cannot be compared: {}", error.message))
                })?;
        }
        let live = lock(&folder.live);
        check(&live)?;
        if !takes_changes && live.changed {
            return Err(not_ready(format!("folder {id} was changed here")));
        }
        Ok(())
    }

    /// The directory of the folder is there, and still the same one.
    async fn is_in_place(&self, (path, identity): (EnvironmentPath, Option<RootIdentity>)) -> bool {
        let manager = self.clone();
        let found = tokio::task::spawn_blocking(move || {
            matches!(
                (manager.find_root(&path), identity),
                (Root::Here(_, now), Some(known)) if known.is(&now)
            )
        });
        found.await.unwrap_or(false)
    }
}

impl Folder {
    fn open(directory: &Path) -> Result<Self, OpenError> {
        let passing = |error: ProtocolError| OpenError::Passing(error.message);
        let index = Index::open(directory)?;
        let record = index
            .record()?
            .ok_or_else(|| OpenError::Useless("it has no usable record".into()))?;
        let patterns = rules::compile(&record.patterns).map_err(passing)?;
        Self::with(directory, index, record, patterns).map_err(passing)
    }

    fn create(
        directory: &Path,
        record: Record,
        patterns: Gitignore,
    ) -> Result<Self, ProtocolError> {
        let io = |error| io_error(error, directory.display());
        match std::fs::remove_dir_all(directory) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(io(error)),
            _ => {}
        }
        std::fs::create_dir_all(directory).map_err(io)?;
        let mut index = Index::open(directory).map_err(storage_error)?;
        index
            .write(|writer| writer.record(&record))
            .map_err(storage_error)?;
        Self::with(directory, index, record, patterns)
    }

    fn with(
        directory: &Path,
        index: Index,
        record: Record,
        patterns: Gitignore,
    ) -> Result<Self, ProtocolError> {
        let received = Received::open(directory.join("received"))
            .map_err(|error| io_error(error, directory.display()))?;
        let status = FolderStatus {
            folder_id: record.folder_id.clone(),
            connection: record.connection,
            epoch: record.epoch,
            path: record.path.clone(),
            access: record.access,
            condition: FolderCondition::Fresh,
            state: None,
            // Another one than an earlier daemon had.
            change_count: u64::try_from(now_ms()).unwrap_or(1),
            watched: false,
            message: None,
        };
        let id = record.folder_id.clone();
        let work = Work {
            index,
            received,
            record,
            patterns,
            unfinished: true,
            left: Vec::new(),
            held: HashSet::new(),
            skipped: HashSet::new(),
            unavailable: None,
            counts: HashMap::new(),
            reports: HashMap::new(),
            pages: None,
            claimed: HashSet::new(),
            unused: HashSet::new(),
            refused: HashMap::new(),
            uncopyable: HashSet::new(),
            ignores_case: None,
            muted: HashSet::new(),
            watch: None,
            unwatchable: false,
        };
        let now = Instant::now();
        let mut live = Live {
            status,
            activity: 0,
            active_at: now,
            compared: None,
            ended_at: now,
            took: Duration::ZERO,
            due: None,
            changed: true,
            identity: None,
        };
        work.show(&mut live);
        Ok(Self {
            id,
            directory: directory.to_owned(),
            work: Arc::new(AsyncMutex::new(work)),
            live: Arc::new(Mutex::new(live)),
            closed: AtomicBool::new(false),
            settling: AtomicBool::new(false),
        })
    }
}

impl Work {
    /// Refuses a sync that is over or has a successor. `begins`: a scan may
    /// come with a new epoch.
    fn check_epoch(&self, epoch: u64, begins: bool) -> Result<(), ProtocolError> {
        let (id, current) = (&self.record.folder_id, self.record.epoch);
        if epoch < current || (epoch == current && self.record.finished) {
            return Err(superseded(format!(
                "the sync {epoch} of folder {id} is over; the last one is {current}"
            )));
        }
        if epoch > current && !begins {
            return Err(ProtocolError::invalid_field(
                "epoch",
                format!("no scan of folder {id} has the epoch {epoch}"),
            ));
        }
        Ok(())
    }

    /// Forgets what both sides had in common: it was in another directory.
    /// Answers whether that is news.
    fn begin_anew(&mut self, identity: Option<RootIdentity>) -> Result<bool, ProtocolError> {
        let is_known = self.record.identity.is_none() && identity.is_none();
        if is_known {
            return Ok(false);
        }
        let mut record = self.record.clone();
        record.identity = identity;
        record.fresh = true;
        record.state = None;
        self.index
            .write(|writer| {
                writer.clear_entries()?;
                writer.record(&record)
            })
            .map_err(storage_error)?;
        self.record = record;
        self.left.clear();
        self.held.clear();
        self.reports.clear();
        self.pages = None;
        self.claimed.clear();
        self.refused.clear();
        self.uncopyable.clear();
        self.ignores_case = None;
        self.muted.clear();
        self.watch = None;
        self.unwatchable = false;
        Ok(true)
    }

    fn recover(&mut self, root: &Directory) -> Result<(), ProtocolError> {
        if self.unfinished {
            recover(&mut self.index, root)?;
            self.unfinished = false;
        }
        Ok(())
    }

    /// Lets go of everything that is open, before it is removed.
    fn close(&mut self) -> rusqlite::Result<()> {
        self.watch = None;
        self.received.clear(&[]);
        self.index.close()
    }

    /// Before the folder is forgotten: nobody would remove these later.
    fn discard_staged(&self) {
        let root = Directory::open_host(Path::new(&self.record.path.to_native()));
        let Ok(root) = root.and_then(|root| root.shared()) else {
            return;
        };
        let mut opener = Opener::new(&root);
        for intent in self.index.intents().unwrap_or_default() {
            if let Ok(directory) = opener.directory(compare::split(&intent.path).0) {
                let _ = directory.unlink(intent.staged.as_ref());
            }
        }
    }

    /// Keeps what a comparison found. Answers whether something is new.
    fn store(&mut self, comparison: &Comparison) -> Result<bool, ProtocolError> {
        if comparison.entries.iter().any(|entry| entry.touched) {
            self.index
                .write(|writer| {
                    for entry in comparison.entries.iter().filter(|entry| entry.touched) {
                        writer.row(&entry.path, &entry.row)?;
                    }
                    Ok(())
                })
                .map_err(storage_error)?;
        }
        let walked: HashSet<&str> = comparison.walked.iter().map(String::as_str).collect();
        let skipped = comparison.left.iter().filter(|left| {
            left.is_directory && left.path != TreePath::ROOT && !walked.contains(left.path.as_str())
        });
        self.skipped = skipped.map(|left| left.path.clone()).collect();
        self.skipped.extend(comparison.ignored.iter().cloned());
        self.held = comparison
            .entries
            .iter()
            .filter(|entry| entry.held)
            .map(|entry| entry.path.clone())
            .collect();
        let is_same = comparison.left.len() == self.left.len()
            && comparison
                .left
                .iter()
                .zip(&self.left)
                .all(|(left, before)| left.is_same(before));
        let mut is_news = comparison.changed || !is_same;
        self.left.clone_from(&comparison.left);
        self.muted.extend(comparison.muted.iter().cloned());
        if !self.muted.is_empty() {
            // Those whose minute is over are news if they are still changed.
            let now = Instant::now();
            let muted = std::mem::take(&mut self.muted);
            let (muted, due) = muted
                .into_iter()
                .partition(|path| self.is_too_often(path, now));
            self.muted = muted;
            let due: HashSet<String> = due;
            is_news |= comparison
                .entries
                .iter()
                .any(|entry| due.contains(&entry.path) && is_local_change(entry, &self.held));
        }
        Ok(is_news)
    }

    /// The entries as the last comparison left them.
    fn entries(&self) -> Result<Vec<Entry>, ProtocolError> {
        let rows = self.index.rows().map_err(storage_error)?;
        Ok(rows
            .into_iter()
            .map(|(path, row)| Entry::stored(self.held.contains(&path), path, row))
            .collect())
    }

    /// What a scan answers of the entries.
    fn report(&mut self, entries: &[Entry], all: bool) -> Vec<FolderEntry> {
        let now = Instant::now();
        self.reports.retain(|_, reports| {
            reports
                .times
                .back()
                .is_some_and(|last| now - *last < 3 * REPORTS_WINDOW)
        });
        let mut reported = Vec::new();
        for entry in entries {
            let row = &entry.row;
            let current = if entry.held || row.mark.not_storable() {
                // Nobody can tell, so it counts as unchanged.
                if !all || row.common.is_none() {
                    continue;
                }
                row.common
            } else {
                let current = row.current();
                if !all && current == row.common && row.mark != Mark::Again {
                    continue;
                }
                current
            };
            if row.common.is_some()
                && current != row.common
                && let Some(seen) = row.seen
                && seen.content.is_file()
            {
                self.reports
                    .entry(entry.path.clone())
                    .or_default()
                    .add(seen.stamp, now);
            }
            reported.push(FolderEntry {
                path: TreePath::new(entry.path.as_str()).expect("stored paths are tree paths"),
                common: row.common.map(Content::to_wire),
                current: current.map(Content::to_wire),
            });
        }
        reported
    }

    /// Entries from the cursor on, within both limits but at least one.
    fn page(
        &self,
        cursor: &str,
        limit: usize,
        budget: u64,
    ) -> Result<(Vec<FolderEntry>, Option<String>), ProtocolError> {
        let gone = || ProtocolError::expired("the comparison of this cursor is gone; scan again");
        let pages = self.pages.as_ref().ok_or_else(gone)?;
        let from: usize = cursor
            .split_once('-')
            .filter(|(token, _)| *token == pages.token)
            .and_then(|(_, from)| from.parse().ok())
            .filter(|from| *from <= pages.entries.len())
            .ok_or_else(gone)?;
        let mut page = Vec::new();
        let mut bytes = 0;
        for entry in pages.entries[from..].iter().take(limit) {
            bytes += encoded_length(entry) + 1;
            if bytes > budget && !page.is_empty() {
                break;
            }
            page.push(entry.clone());
        }
        let next = from + page.len();
        let next = (next < pages.entries.len()).then(|| format!("{}-{next}", pages.token));
        Ok((page, next))
    }

    /// A command that relies on the folder would see something else than both
    /// sides had, and another sync could change that.
    fn has_local_change(&self, entries: &[Entry]) -> bool {
        entries.iter().any(|entry| {
            is_local_change(entry, &self.held) && !self.refused.contains_key(&entry.path)
        })
    }

    /// Entries that are not as they were when their change was refused can be
    /// tried again. Answers whether there are any.
    fn forget_changed_refusals(&mut self, root: &Directory) -> bool {
        let count = self.refused.len();
        let mut opener = Opener::new(root);
        self.refused
            .retain(|path, refused| *refused == Refused::now(&mut opener, path));
        self.refused.len() != count
    }

    fn is_too_often(&self, path: &str, now: Instant) -> bool {
        self.reports
            .get(path)
            .and_then(Reports::waits_until)
            .is_some_and(|until| now < until)
    }

    fn next_due(&self, now: Instant) -> Option<Instant> {
        let left = self.left.iter();
        left.filter(|left| left.reason == LeftBehindReason::ChangesTooOften)
            .map(|left| &left.path)
            .chain(&self.muted)
            .filter_map(|path| self.reports.get(path)?.waits_until())
            .min()
            .map(|due| due.max(now))
    }

    fn show(&self, live: &mut Live) {
        let record = &self.record;
        live.identity = record.identity;
        let status = &mut live.status;
        status.epoch = record.epoch;
        status.access = record.access;
        status.condition = match (&self.unavailable, record.fresh) {
            (Some(_), _) => FolderCondition::Unavailable,
            (None, true) => FolderCondition::Fresh,
            (None, false) => FolderCondition::Known,
        };
        status.state = record.state;
        status.message = self.unavailable.as_deref().map(wire_text);
    }
}

/// Opens the folders of these indexes. Those that stay in `unopened` can be
/// tried again.
fn open_folders(
    unopened: &mut BTreeMap<PathBuf, String>,
    folders: &mut BTreeMap<String, Arc<Folder>>,
) {
    unopened.retain(|path, why| match Folder::open(path) {
        Ok(folder) => {
            folders.insert(folder.id.clone(), Arc::new(folder));
            false
        }
        Err(OpenError::Useless(error)) => {
            eprintln!(
                "lightspeed-envd: forgetting the folder in {}: {error}",
                path.display()
            );
            // If that fails, it is as useless the next time.
            let _ = std::fs::remove_dir_all(path);
            false
        }
        Err(OpenError::Passing(error)) => {
            if *why != error {
                eprintln!(
                    "lightspeed-envd: could not open {}: {error}",
                    path.display()
                );
            }
            *why = error;
            true
        }
    });
}

/// Reads as many files as `max_bytes` allow, and at least a part of one.
fn read_contents(
    root: &Directory,
    files: &[(WantedContent, Option<Stamp>)],
    max_bytes: u64,
) -> Vec<FolderContent> {
    let mut opener = Opener::new(root);
    let mut left = max_bytes;
    let mut contents = Vec::with_capacity(files.len());
    for (wanted, stamp) in files {
        if left == 0 {
            break;
        }
        let content = stamp
            .and_then(|stamp| {
                read_content(&mut opener, wanted, stamp, left)
                    .ok()
                    .flatten()
            })
            .unwrap_or(FolderContent::Changed {});
        if let FolderContent::Data { data, .. } = &content {
            left -= data.len() as u64;
        }
        contents.push(content);
    }
    contents
}

/// `None` if the file is not what it was.
fn read_content(
    opener: &mut Opener<'_>,
    wanted: &WantedContent,
    stamp: Stamp,
    max_bytes: u64,
) -> std::io::Result<Option<FolderContent>> {
    let mut file = opener.open(wanted.path.as_str())?;
    let before = EntryStat::of_file(&file)?;
    if Stamp::of(&before) != stamp || wanted.offset > before.size {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(wanted.offset))?;
    let length = (before.size - wanted.offset).min(max_bytes);
    let mut data = Vec::with_capacity(length as usize);
    (&mut file).take(length).read_to_end(&mut data)?;
    if data.len() as u64 != length || !EntryStat::of_file(&file)?.unchanged(&before) {
        return Ok(None);
    }
    let is_whole = length == before.size;
    if is_whole && ContentDigest::from_sha256(Sha256::digest(&data).into()) != wanted.digest {
        return Ok(None);
    }
    Ok(Some(FolderContent::Data {
        truncated: wanted.offset + length < before.size,
        data: data.into(),
    }))
}

/// The machine has something else than both sides had.
fn is_local_change(entry: &Entry, held: &HashSet<String>) -> bool {
    entry.row.common.is_some()
        && !entry.row.mark.not_storable()
        && !held.contains(&entry.path)
        && entry.row.current() != entry.row.common
}

fn overlaps(one: &EnvironmentPath, other: &EnvironmentPath) -> bool {
    if cfg!(any(target_os = "macos", windows)) {
        // Another spelling of the same place.
        let folded = |path: &EnvironmentPath| format!("{}/", path.as_str().to_lowercase());
        let (one, other) = (folded(one), folded(other));
        return one.starts_with(&other) || other.starts_with(&one);
    }
    one.starts_with(other) || other.starts_with(one)
}

/// The directory of a folder's index: an id can have characters that a file
/// name cannot.
fn directory_name(folder_id: &str) -> OsString {
    encode_hex(&Sha256::digest(folder_id)[..16]).into()
}

/// Cut to the length of a path, on a character boundary.
fn wire_text(text: &str) -> String {
    let mut end = text.len().min(MAX_PATH_BYTES as usize);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn encoded_length<T: serde::Serialize>(value: &T) -> u64 {
    serde_json::to_vec(value).map_or(0, |bytes| bytes.len() as u64)
}

fn superseded(message: impl Into<String>) -> ProtocolError {
    ProtocolError::failed_precondition(PreconditionReason::FolderSuperseded, message)
}

fn not_ready(message: impl Into<String>) -> ProtocolError {
    ProtocolError::failed_precondition(PreconditionReason::FolderNotReady, message)
}

fn not_connected(id: &str) -> ProtocolError {
    ProtocolError::not_found(format!("folder {id} is not connected"))
}

fn storage_error(error: rusqlite::Error) -> ProtocolError {
    ProtocolError::internal(format!("the index of the folder: {error}"))
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |elapsed| elapsed.as_millis())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}
