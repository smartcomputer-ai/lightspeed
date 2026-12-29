use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use environment_client::ClientError;
use environment_protocol::{
    bytes::ByteChunk,
    data::{
        folder::*,
        fs::TreeContent,
        handshake::{FolderCapabilities, FolderCeilings},
    },
    error::{PreconditionReason, ProtocolError},
    paths::{ContentDigest, EnvironmentPath, TreePath},
};
use harness::BlobRef;
use workspace_sync::FolderRemote;

/// One entry on the disk. `None` as the content is a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub content: Option<Vec<u8>>,
    pub executable: bool,
}

pub fn digest(bytes: &[u8]) -> ContentDigest {
    ContentDigest::parse(BlobRef::from_bytes(bytes).as_str()).unwrap()
}

impl Node {
    fn describe(&self) -> TreeContent {
        match &self.content {
            None => TreeContent::Directory {},
            Some(bytes) => TreeContent::File {
                size_bytes: bytes.len() as u64,
                executable: self.executable,
                digest: Some(digest(bytes)),
            },
        }
    }
}

fn parents(path: &str) -> Vec<String> {
    let mut parents = Vec::new();
    let mut path = path;
    while let Some((parent, _)) = path.rsplit_once('/') {
        parents.push(parent.to_owned());
        path = parent;
    }
    parents.reverse();
    parents
}

#[derive(Default)]
pub struct Disk {
    pub entries: BTreeMap<String, Node>,
    /// Every version of a file that was ever there, `None` if it was not, with
    /// the first and the last time that it came.
    pub seen: HashMap<(String, Option<ContentDigest>), (usize, usize)>,
    /// Counts what `seen` saw.
    clock: usize,
}

impl Disk {
    fn below(&self, path: &str) -> Vec<String> {
        let start = format!("{path}/");
        self.entries
            .range(start.clone()..)
            .take_while(|(path, _)| path.starts_with(&start))
            .map(|(path, _)| path.clone())
            .collect()
    }

    fn note(&mut self, path: &str) {
        let content = self
            .entries
            .get(path)
            .and_then(|node| node.content.as_deref().map(digest));
        self.clock += 1;
        let now = self.clock;
        let times = self.seen.entry((path.to_owned(), content));
        times.or_insert((now, now)).1 = now;
    }

    pub fn remove(&mut self, path: &str) {
        for path in self.below(path).into_iter().chain([path.to_owned()]) {
            self.entries.remove(&path);
            self.note(&path);
        }
    }

    fn put(&mut self, path: &str, node: Node) {
        for parent in parents(path) {
            let folder = self
                .entries
                .get(&parent)
                .is_some_and(|node| node.content.is_none());
            if !folder {
                self.remove(&parent);
                self.entries.insert(
                    parent,
                    Node {
                        content: None,
                        executable: false,
                    },
                );
            }
        }
        let folder = self
            .entries
            .get(path)
            .is_some_and(|node| node.content.is_none());
        if folder && node.content.is_some() {
            self.remove(path);
        }
        self.entries.insert(path.to_owned(), node);
        self.note(path);
    }

    pub fn write(&mut self, path: &str, content: &[u8]) {
        self.put(
            path,
            Node {
                content: Some(content.to_vec()),
                executable: false,
            },
        );
    }

    pub fn make_directory(&mut self, path: &str) {
        self.put(
            path,
            Node {
                content: None,
                executable: false,
            },
        );
    }

    pub fn set_executable(&mut self, path: &str) {
        if let Some(node) = self.entries.get_mut(path)
            && node.content.is_some()
        {
            node.executable = true;
        }
    }

    pub fn read(&self, path: &str) -> Option<&[u8]> {
        self.entries.get(path)?.content.as_deref()
    }
}

/// Parts of one content, by their offset.
#[derive(Default)]
struct Partial(BTreeMap<u64, Vec<u8>>);

impl Partial {
    /// What is here without a gap, from the beginning.
    fn beginning(&self) -> Vec<u8> {
        let mut beginning = Vec::new();
        for (offset, part) in &self.0 {
            if *offset != beginning.len() as u64 {
                break;
            }
            beginning.extend(part);
        }
        beginning
    }
}

struct Folder {
    connection: u64,
    access: FolderAccess,
    epoch: u64,
    /// The epoch was finished by this request.
    finished: Option<ApplyFolderChangesParams>,
    state: Option<u64>,
    highest_state: u64,
    fresh: bool,
    common: BTreeMap<String, TreeContent>,
    not_storable: BTreeSet<String>,
    /// Entries without a common state that were in the way of a change.
    in_the_way: HashSet<String>,
    received: HashMap<ContentDigest, Vec<u8>>,
    parts: HashMap<ContentDigest, Partial>,
    pages: Vec<FolderEntry>,
    /// Changed entries of the common state that the last comparison held back.
    held: Vec<(String, LeftBehindReason)>,
    /// How often a file was reported, and its last version.
    reports: HashMap<String, (usize, ContentDigest)>,
    change_count: u64,
}

/// A file that was reported so often waits for a complete scan. Here no time
/// passes that would end it.
const MAX_REPORTS: usize = 3;

type Hook = Box<dyn FnMut(&mut Disk) + Send>;

#[derive(Default)]
pub struct State {
    pub disk: Disk,
    folder: Option<Folder>,
    /// Paths that this system cannot store.
    pub refuses_names: HashSet<String>,
    /// Paths that another program holds.
    pub locked: HashSet<String>,
    /// Files that nobody may read.
    pub unreadable: HashSet<String>,
    /// Contents whose size the machine reports wrongly.
    pub wrong_sizes: HashMap<ContentDigest, u64>,
    /// Files that a change replaced or removed.
    pub destroyed: Vec<(String, ContentDigest)>,
    /// Runs before each message.
    pub hook: Option<Hook>,
}

#[derive(Clone, Copy, Debug)]
pub enum Fault {
    /// The machine never sees the message.
    Before(usize),
    /// The machine does what it says, and the answer is lost.
    After(usize),
}

pub struct FakeMachine {
    state: Mutex<State>,
    pub ceilings: FolderCeilings,
    messages: AtomicUsize,
    started: AtomicUsize,
    under_way: AtomicUsize,
    /// Messages that were under way at the same time.
    pub most_under_way: AtomicUsize,
    fault: Mutex<Option<Fault>>,
    broken: AtomicBool,
    /// Never answers these messages.
    pub hangs_at: Option<&'static str>,
    pub log: Mutex<Vec<&'static str>>,
}

fn answer(error: ProtocolError) -> ClientError {
    ClientError::Protocol(error)
}

fn refuse<T>(reason: PreconditionReason) -> Result<T, ClientError> {
    Err(answer(ProtocolError::failed_precondition(
        reason,
        format!("{reason:?}"),
    )))
}

/// Left behind by its mark, wherever it is.
fn stays(path: &str) -> bool {
    path.split('/').any(|name| name == "node_modules")
}

impl Default for FakeMachine {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            ceilings: FolderCeilings {
                max_folders: 10,
                max_entries: 100_000,
                max_file_bytes: 100_000,
                // Small, so that every test needs several pages.
                max_page_entries: 3,
                max_content_bytes: 64,
                max_left_behind: 100,
                max_counted_files: 1_000,
            },
            messages: AtomicUsize::new(0),
            started: AtomicUsize::new(0),
            under_way: AtomicUsize::new(0),
            most_under_way: AtomicUsize::new(0),
            fault: Mutex::default(),
            broken: AtomicBool::new(false),
            hangs_at: None,
            log: Mutex::default(),
        }
    }
}

struct Done<'a>(&'a AtomicUsize);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl FakeMachine {
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    pub fn write(&self, path: &str, content: &[u8]) {
        self.state().disk.write(path, content);
    }

    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        self.state().disk.read(path).map(<[u8]>::to_vec)
    }

    pub fn remove(&self, path: &str) {
        self.state().disk.remove(path);
    }

    /// Start counting messages again, and break one of them.
    pub fn connect_again(&self, fault: Option<Fault>) {
        self.messages.store(0, Ordering::SeqCst);
        self.broken.store(false, Ordering::SeqCst);
        *self.fault.lock().unwrap() = fault;
        self.log.lock().unwrap().clear();
    }

    pub fn lose_memory(&self) {
        self.state().folder = None;
    }

    /// The folder is another one, and empty.
    pub fn replace_disk(&self) {
        let mut state = self.state();
        state.disk.entries.clear();
        if let Some(folder) = &mut state.folder {
            folder.fresh = true;
            folder.state = None;
            folder.common.clear();
            folder.not_storable.clear();
            folder.pages.clear();
        }
    }

    /// Scans report this path from now on, as after a change that it was in the way of.
    pub fn stands_in_the_way(&self, path: &str) {
        let mut state = self.state();
        let folder = state.folder.as_mut().unwrap();
        folder.in_the_way.insert(path.to_owned());
    }

    pub fn common(&self) -> BTreeMap<String, TreeContent> {
        self.state()
            .folder
            .as_ref()
            .map(|folder| folder.common.clone())
            .unwrap_or_default()
    }

    /// What the folder holds and does not leave behind.
    pub fn tree(&self) -> BTreeMap<String, TreeContent> {
        let state = self.state();
        let common = |path: &String| {
            let folder = state.folder.as_ref();
            folder.is_some_and(|folder| folder.common.contains_key(path))
        };
        let entries = &state.disk.entries;
        entries
            .iter()
            .filter(|(path, _)| common(path) || reported(&state.disk, path))
            .map(|(path, node)| (path.clone(), node.describe()))
            .collect()
    }

    pub fn log(&self) -> Vec<&'static str> {
        self.log.lock().unwrap().clone()
    }

    async fn message<T>(
        &self,
        name: &'static str,
        handle: impl FnOnce(&mut State) -> Result<T, ClientError>,
    ) -> Result<T, ClientError> {
        // Another sync can come in between, and a later message can be faster.
        let started = self.started.fetch_add(1, Ordering::SeqCst);
        let peak = self.under_way.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_under_way.fetch_max(peak, Ordering::SeqCst);
        let _done = Done(&self.under_way);
        if self.hangs_at == Some(name) {
            std::future::pending::<()>().await;
        }
        for _ in 0..1 + (started * 7) % 4 {
            tokio::task::yield_now().await;
        }
        let lost = || ClientError::Closed {
            code: None,
            reason: None,
        };
        if self.broken.load(Ordering::SeqCst) {
            return Err(lost());
        }
        let number = self.messages.fetch_add(1, Ordering::SeqCst);
        let fault = *self.fault.lock().unwrap();
        self.log.lock().unwrap().push(name);
        if matches!(fault, Some(Fault::Before(at)) if at == number) {
            self.broken.store(true, Ordering::SeqCst);
            return Err(lost());
        }
        let result = {
            let mut state = self.state();
            if let Some(mut hook) = state.hook.take() {
                hook(&mut state.disk);
                state.hook = Some(hook);
            }
            handle(&mut state)
        };
        if matches!(fault, Some(Fault::After(at)) if at == number) {
            self.broken.store(true, Ordering::SeqCst);
            return Err(lost());
        }
        tokio::task::yield_now().await;
        result
    }
}

/// Whether a scan of an `edit` folder reports an entry without a common state.
fn reported(disk: &Disk, path: &str) -> bool {
    if stays(path) {
        return false;
    }
    let below = disk.below(path);
    below.is_empty()
        || below.iter().any(|path| {
            let folder = disk.entries[path].content.is_none();
            !stays(path) && (!folder || disk.below(path).is_empty())
        })
}

impl State {
    fn folder(&mut self, connection: u64) -> Result<(&mut Folder, &mut Disk), ClientError> {
        let connected = self.folder.as_ref().map(|folder| folder.connection);
        match (&mut self.folder, connected) {
            (Some(folder), Some(number)) if number == connection => Ok((folder, &mut self.disk)),
            (_, Some(number)) if number > connection => {
                refuse(PreconditionReason::FolderSuperseded)
            }
            _ => Err(answer(ProtocolError::not_found(
                "the folder is not connected",
            ))),
        }
    }

    fn status(&self) -> FolderStatus {
        let folder = self.folder.as_ref().unwrap();
        FolderStatus {
            folder_id: "folder".to_owned(),
            connection: folder.connection,
            epoch: folder.epoch,
            path: EnvironmentPath::new("/work/folder").unwrap(),
            access: folder.access,
            condition: if folder.fresh {
                FolderCondition::Fresh
            } else {
                FolderCondition::Known
            },
            state: folder.state,
            change_count: folder.change_count,
            watched: false,
            message: None,
        }
    }

    fn compare(&mut self, all: bool, complete: bool) {
        let disk = &self.disk;
        let folder = self.folder.as_mut().unwrap();
        let storable: Vec<String> = folder
            .not_storable
            .iter()
            .filter(|path| !self.refuses_names.contains(*path))
            .cloned()
            .collect();
        for path in &storable {
            folder.common.remove(path);
        }
        folder.held.clear();
        let paths: BTreeSet<String> = folder
            .common
            .keys()
            .chain(disk.entries.keys())
            .chain(&storable)
            .cloned()
            .collect();
        folder.pages = paths
            .into_iter()
            .filter_map(|path| {
                let path = &path;
                let common = folder.common.get(path).cloned();
                let mut current = disk.entries.get(path).map(Node::describe);
                if common.is_some()
                    && let Some(TreeContent::File {
                        digest: Some(digest),
                        ..
                    }) = &current
                    && common != current
                {
                    let (times, last) = folder.reports.entry(path.clone()).or_insert((0, *digest));
                    let too_often = *times >= MAX_REPORTS && last != digest && !complete;
                    if self.unreadable.contains(path) {
                        folder
                            .held
                            .push((path.clone(), LeftBehindReason::Unreadable));
                        current = common.clone();
                    } else if too_often && !folder.in_the_way.contains(path) {
                        let reason = LeftBehindReason::ChangesTooOften;
                        folder.held.push((path.clone(), reason));
                        current = common.clone();
                    } else if last != digest || *times == 0 {
                        (*times, *last) = (*times + 1, *digest);
                    }
                }
                if folder.not_storable.contains(path) {
                    current = common.clone();
                } else if common.is_none()
                    && !folder.in_the_way.contains(path)
                    && (folder.access == FolderAccess::Read || !reported(disk, path))
                {
                    return None;
                }
                (all || common != current || storable.contains(path)).then(|| FolderEntry {
                    path: TreePath::new(path.as_str()).unwrap(),
                    common,
                    current,
                })
            })
            .collect();
    }

    fn content(&self, digest_wanted: &ContentDigest) -> Option<Vec<u8>> {
        let folder = self.folder.as_ref()?;
        folder.received.get(digest_wanted).cloned().or_else(|| {
            self.disk
                .entries
                .values()
                .filter_map(|node| node.content.as_ref())
                .find(|bytes| digest(bytes) == *digest_wanted)
                .cloned()
        })
    }

    fn change(&mut self, change: &FolderChange) -> Result<(), NotAppliedReason> {
        let path = change.path.as_str();
        let current = self.disk.entries.get(path).map(Node::describe);
        let target = change.target.clone();
        let folder = self.folder.as_mut().unwrap();
        let only_common = match &change.expected {
            ExpectedEntry::Entry { content } => target.as_ref() == Some(content),
            ExpectedEntry::Absent {} => target.is_none(),
            ExpectedEntry::Common {} => false,
        };
        let gone_already = target.is_none() && folder.not_storable.contains(path);
        if only_common || current == target || gone_already {
            folder.set_common(path, target);
            return Ok(());
        }
        let as_expected = match &change.expected {
            ExpectedEntry::Common {} => {
                folder.not_storable.contains(path) || folder.common.get(path) == current.as_ref()
            }
            ExpectedEntry::Entry { content } => Some(content) == current.as_ref(),
            ExpectedEntry::Absent {} => current.is_none(),
        };
        if !as_expected {
            folder.in_the_way.insert(path.to_owned());
            return Err(NotAppliedReason::Changed);
        }
        if self.locked.contains(path) {
            return Err(NotAppliedReason::Refused);
        }
        let below = self.disk.below(path);
        let Some(target) = target else {
            let folder = self.folder.as_mut().unwrap();
            if below.iter().any(|path| folder.common.contains_key(path)) {
                return Err(NotAppliedReason::Changed);
            }
            folder.set_common(path, None);
            if below.is_empty() {
                self.destroy(path);
                self.disk.remove(path);
            }
            return Ok(());
        };
        if self.refuses_names.contains(path) {
            let folder = self.folder.as_mut().unwrap();
            folder.set_common(path, Some(target));
            folder.not_storable.insert(path.to_owned());
            return Err(NotAppliedReason::NotStorable);
        }
        let node = match &target {
            TreeContent::Directory {} => Node {
                content: None,
                executable: false,
            },
            TreeContent::File {
                digest, executable, ..
            } => Node {
                content: Some(
                    self.content(&digest.unwrap())
                        .ok_or(NotAppliedReason::MissingContent)?,
                ),
                executable: *executable,
            },
        };
        if !below.is_empty() && node.content.is_some() {
            // What stays on the machine is not destroyed for a file.
            let folder = self.folder.as_ref().unwrap();
            let own = |path: &String| {
                !folder.common.contains_key(path)
                    && (folder.access == FolderAccess::Read || !reported(&self.disk, path))
            };
            return Err(if below.iter().any(own) {
                NotAppliedReason::Refused
            } else {
                NotAppliedReason::Changed
            });
        }
        for parent in parents(path) {
            match self.disk.entries.get(&parent) {
                Some(Node { content: None, .. }) => {}
                Some(_) => return Err(NotAppliedReason::Changed),
                None => self.disk.make_directory(&parent),
            }
        }
        self.destroy(path);
        self.disk.put(path, node);
        self.folder.as_mut().unwrap().set_common(path, Some(target));
        Ok(())
    }

    fn destroy(&mut self, path: &str) {
        if let Some(bytes) = self.disk.read(path) {
            let version = (path.to_owned(), digest(bytes));
            self.destroyed.push(version);
        }
    }
}

impl Folder {
    fn set_common(&mut self, path: &str, entry: Option<TreeContent>) {
        self.not_storable.remove(path);
        self.in_the_way.remove(path);
        let Some(entry) = entry else {
            self.common.remove(path);
            return;
        };
        // What both sides have in common is a tree.
        for parent in parents(path) {
            self.in_the_way.remove(&parent);
            self.common.insert(parent, TreeContent::Directory {});
        }
        self.common.insert(path.to_owned(), entry);
    }

    fn check_epoch(&self, epoch: u64) -> Result<(), ClientError> {
        if epoch != self.epoch || self.finished.is_some() {
            return refuse(PreconditionReason::FolderSuperseded);
        }
        Ok(())
    }
}

#[async_trait]
impl FolderRemote for FakeMachine {
    fn capabilities(&self) -> Option<FolderCapabilities> {
        Some(FolderCapabilities { edit: true })
    }

    fn ceilings(&self) -> Option<FolderCeilings> {
        Some(self.ceilings)
    }

    async fn connect(&self, params: &ConnectFolderParams) -> Result<FolderStatus, ClientError> {
        self.message("connect", |state| {
            match &mut state.folder {
                Some(folder) if folder.connection > params.connection => {
                    return refuse(PreconditionReason::FolderSuperseded);
                }
                Some(folder) if folder.connection == params.connection => {
                    folder.access = params.access;
                }
                _ => {
                    if !params.adopt && !state.disk.entries.is_empty() {
                        return refuse(PreconditionReason::NotEmpty);
                    }
                    state.folder = Some(Folder {
                        connection: params.connection,
                        access: params.access,
                        epoch: 0,
                        finished: None,
                        state: None,
                        highest_state: 0,
                        fresh: true,
                        common: BTreeMap::new(),
                        not_storable: BTreeSet::new(),
                        in_the_way: HashSet::new(),
                        received: HashMap::new(),
                        parts: HashMap::new(),
                        pages: Vec::new(),
                        held: Vec::new(),
                        reports: HashMap::new(),
                        change_count: 0,
                    });
                }
            }
            Ok(state.status())
        })
        .await
    }

    async fn scan(&self, params: &ScanFolderParams) -> Result<ScanFolderResponse, ClientError> {
        assert!(params.limit <= self.ceilings.max_page_entries);
        self.message("scan", |state| {
            let (folder, _) = state.folder(params.connection)?;
            if params.epoch < folder.epoch
                || (params.epoch == folder.epoch && folder.finished.is_some())
            {
                return refuse(PreconditionReason::FolderSuperseded);
            }
            if params.epoch > folder.epoch {
                folder.epoch = params.epoch;
                folder.finished = None;
            }
            let start: usize = match &params.cursor {
                Some(cursor) => cursor.parse().unwrap(),
                None => {
                    folder.change_count += 1;
                    state.compare(params.all, params.complete);
                    0
                }
            };
            let status = state.status();
            let held = &state.folder.as_ref().unwrap().held;
            let left_behind = state
                .disk
                .entries
                .keys()
                .filter(|path| path.rsplit('/').next() == Some("node_modules"))
                .map(|path| LeftBehind {
                    path: path.clone(),
                    reason: LeftBehindReason::Generated,
                    file_count: state.disk.below(path).len() as u32,
                    file_count_truncated: false,
                    unreported_change: false,
                });
            let held = held.iter().map(|(path, reason)| LeftBehind {
                path: path.clone(),
                reason: *reason,
                file_count: 1,
                file_count_truncated: false,
                unreported_change: true,
            });
            let unreported_count = held.len() as u32;
            let left_behind = held.chain(left_behind).collect();
            let folder = state.folder.as_ref().unwrap();
            let end = (start + params.limit as usize).min(folder.pages.len());
            if super::trace() {
                println!("scan {params:?} -> {status:?} {:?}", folder.pages);
            }
            let mut entries = folder.pages[start.min(end)..end].to_vec();
            let contents = entries
                .iter_mut()
                .flat_map(|entry| [&mut entry.common, &mut entry.current]);
            for content in contents.flatten() {
                if let TreeContent::File {
                    size_bytes,
                    digest: Some(digest),
                    ..
                } = content
                    && let Some(wrong) = state.wrong_sizes.get(digest)
                {
                    *size_bytes = *wrong;
                }
            }
            Ok(ScanFolderResponse {
                status,
                entries,
                next_cursor: (end < folder.pages.len()).then(|| end.to_string()),
                left_behind,
                unreported_count,
            })
        })
        .await
    }

    async fn read_content(
        &self,
        params: &ReadFolderContentParams,
    ) -> Result<ReadFolderContentResponse, ClientError> {
        assert!(!params.files.is_empty());
        assert!(params.files.len() <= self.ceilings.max_page_entries as usize);
        assert!((1..=self.ceilings.max_content_bytes).contains(&params.max_bytes));
        self.message("readContent", |state| {
            let (_, disk) = state.folder(params.connection)?;
            let mut left = params.max_bytes as usize;
            let mut contents = Vec::new();
            for file in &params.files {
                if left == 0 && !contents.is_empty() {
                    break;
                }
                let content = match disk.read(file.path.as_str()) {
                    Some(bytes) if digest(bytes) == file.digest => {
                        let rest = &bytes[(file.offset as usize).min(bytes.len())..];
                        let length = rest.len().min(left);
                        left -= length;
                        FolderContent::Data {
                            data: ByteChunk::from(&rest[..length]),
                            truncated: length < rest.len(),
                        }
                    }
                    _ => FolderContent::Changed {},
                };
                contents.push(content);
            }
            Ok(ReadFolderContentResponse { contents })
        })
        .await
    }

    async fn list_missing(
        &self,
        params: &ListMissingContentParams,
    ) -> Result<ListMissingContentResponse, ClientError> {
        assert!(params.digests.len() <= self.ceilings.max_page_entries as usize);
        self.message("listMissing", |state| {
            state.folder(params.connection)?;
            let mut missing = Vec::new();
            for digest in &params.digests {
                match state.content(digest) {
                    Some(bytes) => {
                        let folder = state.folder.as_mut().unwrap();
                        folder.received.insert(*digest, bytes);
                    }
                    None => missing.push(*digest),
                }
            }
            let folder = state.folder.as_mut().unwrap();
            let mut partial = Vec::new();
            for digest in &missing {
                let Some(parts) = folder.parts.remove(digest) else {
                    continue;
                };
                let beginning = parts.beginning();
                if !beginning.is_empty() {
                    partial.push(PartialContent {
                        digest: *digest,
                        offset: beginning.len() as u64,
                    });
                    let parts = Partial(BTreeMap::from([(0, beginning)]));
                    folder.parts.insert(*digest, parts);
                }
            }
            Ok(ListMissingContentResponse {
                digests: missing,
                partial,
            })
        })
        .await
    }

    async fn write_content(
        &self,
        params: &WriteFolderContentParams,
    ) -> Result<WriteFolderContentResponse, ClientError> {
        assert!(params.parts.len() <= self.ceilings.max_page_entries as usize);
        let bytes: usize = params.parts.iter().map(|part| part.data.len()).sum();
        assert!(bytes as u64 <= self.ceilings.max_content_bytes);
        self.message("writeContent", |state| {
            let (folder, _) = state.folder(params.connection)?;
            folder.check_epoch(params.epoch)?;
            for part in &params.parts {
                if folder.received.contains_key(&part.digest) {
                    continue;
                }
                let partial = folder.parts.entry(part.digest).or_default();
                partial.0.insert(part.offset, part.data.as_slice().to_vec());
                let whole = partial.beginning();
                if whole.len() as u64 == part.size_bytes {
                    folder.parts.remove(&part.digest);
                    if digest(&whole) != part.digest {
                        return refuse(PreconditionReason::DigestMismatch);
                    }
                    folder.received.insert(part.digest, whole);
                }
            }
            Ok(WriteFolderContentResponse {})
        })
        .await
    }

    async fn apply(
        &self,
        params: &ApplyFolderChangesParams,
    ) -> Result<ApplyFolderChangesResponse, ClientError> {
        assert!(params.changes.len() <= self.ceilings.max_page_entries as usize);
        self.message("apply", |state| {
            let (folder, _) = state.folder(params.connection)?;
            folder.check_epoch(params.epoch)?;
            folder.state = None;
            let mut not_applied = Vec::new();
            for (index, change) in params.changes.iter().enumerate() {
                let result = state.change(change);
                if super::trace() {
                    println!("{change:?} -> {result:?}");
                }
                if let Err(reason) = result {
                    not_applied.push(NotApplied {
                        index: index as u32,
                        reason,
                        message: None,
                    });
                }
            }
            let folder = state.folder.as_mut().unwrap();
            if let Some(finish) = params.finish {
                if finish <= folder.highest_state {
                    return Err(answer(ProtocolError::invalid_params(
                        "the state is not higher",
                    )));
                }
                folder.highest_state = finish;
                folder.state = Some(finish);
                folder.finished = Some(params.clone());
                folder.fresh = false;
                folder.received.clear();
                folder.parts.clear();
            }
            Ok(ApplyFolderChangesResponse {
                status: state.status(),
                not_applied,
            })
        })
        .await
    }
}
