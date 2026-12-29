use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use environment_protocol::{
    data::{
        folder::{
            ConnectFolderParams, ExpectedEntry, FolderAccess, FolderChange, FolderCondition,
            FolderEntry, FolderLimits, FolderPath, FolderStatus, LeftBehind, LeftBehindReason,
            ListMissingContentResponse, NotAppliedReason,
        },
        fs::TreeContent,
    },
    paths::{ContentDigest, EnvironmentPath, TreePath},
};
use futures_util::{
    StreamExt as _, TryStreamExt as _,
    stream::{self, FuturesOrdered},
};
use harness::{
    BlobRef,
    storage::{BlobGraphStore, BlobStore},
};
use tokio_util::sync::CancellationToken;
use vfs::{
    CommitWorkspace, EditedTree, NewRevision, RevisionAuthor, RevisionKind, TreeEdit, TreeEntry,
    TreeReader, VfsCatalogError, VfsError, VfsPath, VfsWorkspaceId, VfsWorkspaceRecord,
    VfsWorkspaceRevision, VfsWorkspaceStore, diff_trees, edit_tree, list_tree,
};

use crate::{
    SyncError, SyncFailure, SyncStats, WorkspaceChange,
    content::{self, Needed, TransferLimits},
    entry::{Entry, File, parents},
    merge::{Decision, Differences, Lost, Rule, Sides, machine_version, merge},
    remote::{FolderRemote, Machine},
};

/// How often a sync merges again because the workspace got another revision or a
/// file changed meanwhile.
const MAX_ATTEMPTS: usize = 20;
/// Revisions to look through for what this machine did before.
const HISTORY: usize = 100;
/// Kept versions to look through before another one is made.
const KEPT_VERSIONS: usize = 5;
/// Contents that are sent without asking whether the machine has them.
const SEND_UNASKED_BYTES: u64 = 256 * 1024;
/// Most contents that are sent before the changes that need them are made. The
/// daemon stores them twice for that long.
const CHUNK_BYTES: u64 = 32 * 1024 * 1024;
/// Most bytes of paths in one message with changes.
const CHUNK_PATH_BYTES: usize = 2 * 1024 * 1024;
/// Chunks whose contents are sent while an earlier one is applied.
const CHUNKS_IN_FLIGHT: usize = 3;

/// A workspace and the folder that is connected to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderTarget {
    pub folder_id: String,
    pub connection: u64,
    pub path: FolderPath,
    pub access: FolderAccess,
    pub patterns: Vec<String>,
    /// `max_entries` counts files and folders. The daemon has a ceiling for it.
    pub limits: FolderLimits,
    /// Most files that the workspace and the folder may have.
    pub max_files: u64,
    pub workspace_id: VfsWorkspaceId,
    /// The author of the revisions.
    pub environment_id: String,
}

/// What the last finished sync of a connection left. Store it, and give it to the
/// next one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Synced {
    /// The number that the daemon knows this state by.
    pub state: u64,
    /// The revision of the workspace that the folder has.
    pub revision: u64,
    /// What both have in common, as a tree. It is the one of `revision` unless the
    /// machine could not take everything.
    pub snapshot_ref: BlobRef,
}

/// A file on the machine whose version did not count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplacedFile {
    /// Relative to the folder.
    pub path: String,
    pub workspace: WorkspaceChange,
    /// The revision that has the machine's version. `None` if the machine had
    /// deleted the file, or may not change it; see
    /// [`WorkspaceSync::keeping_replaced`].
    pub kept_revision: Option<u64>,
}

/// See [`SyncOutcome::unsaved`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unsaved {
    /// At most [`Unsaved::MAX_NAMED`] of them.
    pub files: Vec<UnsavedFile>,
    /// How many more there are.
    pub others: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsavedFile {
    /// Relative to the folder. A folder stands for what is in it.
    pub path: String,
    pub reason: LeftBehindReason,
}

impl Unsaved {
    pub const MAX_NAMED: usize = 50;

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.others == 0
    }

    fn of(left_behind: &[LeftBehind], count: u32) -> Self {
        let files: Vec<UnsavedFile> = left_behind
            .iter()
            .filter(|left| left.unreported_change)
            .take(Self::MAX_NAMED)
            .map(|left| UnsavedFile {
                path: left.path.clone(),
                reason: left.reason,
            })
            .collect();
        let others = count.saturating_sub(files.len() as u32);
        Self { files, others }
    }
}

/// A change that the machine did not make, and will not make as long as nothing
/// changes there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusedChange {
    /// Relative to the folder.
    pub path: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncOutcome {
    pub synced: Synced,
    /// Where the folder is on the machine.
    pub folder_path: EnvironmentPath,
    pub replaced: Vec<ReplacedFile>,
    /// What stays on the machine only.
    pub left_behind: Vec<LeftBehind>,
    /// Files of the workspace that have another version on the machine which is not
    /// saved, or nobody can tell. If there are none and `again` is false, everything
    /// that the machine had is in a revision, apart from new files that stay behind.
    pub unsaved: Unsaved,
    /// What the machine is missing. Try again later, with growing pauses.
    pub refused: Vec<RefusedChange>,
    /// For `folder/wait`: everything after this sync's comparison is news.
    pub change_count: u64,
    /// Something changed during the sync and was left out. Sync again soon.
    pub again: bool,
    pub stats: SyncStats,
}

/// The first step of a new connection, before any sync. Refuses a folder that is
/// not empty.
///
/// Store that it succeeded, and only then call [`WorkspaceSync::sync_folder`]. A
/// sync takes the folder as it is, also if the daemon has lost its memory, so
/// it must not be the first to look at it.
pub async fn connect_folder(
    remote: &dyn FolderRemote,
    target: &FolderTarget,
) -> Result<FolderStatus, SyncFailure> {
    let machine = machine_of(remote, target, 0, TransferLimits::default())?;
    connect(&machine, target, false).await
}

/// Syncs workspaces of one store.
#[derive(Clone)]
pub struct WorkspaceSync {
    blobs: Arc<dyn BlobStore>,
    blob_graph: Option<Arc<dyn BlobGraphStore>>,
    workspaces: Arc<dyn VfsWorkspaceStore>,
    saves_all: bool,
    compares_all: bool,
    keeps_replaced: bool,
    limits: TransferLimits,
}

/// What a sync commits is always one of two things: a [`RevisionKind::Change`], or
/// before it a [`RevisionKind::KeptVersion`] with everything that the machine had. All
/// contents are stored before the commit, and the machine is only changed after it.
impl WorkspaceSync {
    pub fn new(
        blobs: Arc<dyn BlobStore>,
        blob_graph: Option<Arc<dyn BlobGraphStore>>,
        workspaces: Arc<dyn VfsWorkspaceStore>,
    ) -> Self {
        Self {
            blobs,
            blob_graph,
            workspaces,
            saves_all: false,
            compares_all: false,
            keeps_replaced: false,
            limits: TransferLimits::default(),
        }
    }

    /// With access `read`, also save what the workspace's versions replace on the
    /// machine, as with `edit`. The workspace itself stays as it is. For a folder that
    /// could be changed until now, until the first sync that finishes and does not ask
    /// for [another](SyncOutcome::again): the machine only tells what it has in the
    /// place of a file once it was asked to change it.
    pub fn keeping_replaced(mut self) -> Self {
        self.keeps_replaced = true;
        self
    }

    /// Share these with all syncs of the process.
    pub fn with_limits(mut self, limits: TransferLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Also bring files that are rewritten again and again, which otherwise come less
    /// often. For the last sync of something: the end of a run, or before the machine
    /// may not change the workspace any more. See [`SyncOutcome::unsaved`].
    pub fn saving_all(mut self) -> Self {
        self.saves_all = true;
        self
    }

    /// Read every entry on both sides, instead of what has changed since the last sync.
    /// Slow for many files. For when several syncs in a row ask for another one.
    pub fn comparing_all(mut self) -> Self {
        self.compares_all = true;
        self
    }

    /// Make the folder and the workspace the same, once.
    ///
    /// `synced` is what the last finished sync of this connection returned, and `None`
    /// only if there was none, or after [`SyncFailure::FolderIsFresh`]: without it, a sync cannot always tell an ordinary change
    /// from a conflict. `epoch` has to be higher than that of any earlier call for this
    /// connection, also of one that failed.
    pub async fn sync_folder(
        &self,
        remote: &dyn FolderRemote,
        target: &FolderTarget,
        synced: Option<&Synced>,
        epoch: u64,
        cancel: &CancellationToken,
    ) -> Result<SyncOutcome, SyncError> {
        let machine =
            machine_of(remote, target, epoch, self.limits.clone()).map_err(|failure| {
                SyncError {
                    failure,
                    replaced: Vec::new(),
                    stats: SyncStats::default(),
                }
            })?;
        let replaced = Mutex::new(Vec::new());
        let run = Run {
            sync: self,
            machine: &machine,
            target,
            synced,
            replaced: &replaced,
        };
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(SyncFailure::Cancelled),
            result = run.run() => result,
        };
        let replaced = replaced.into_inner().expect("replaced files poisoned");
        let stats = machine.stats();
        match result {
            Ok(outcome) => Ok(SyncOutcome {
                replaced,
                stats,
                ..outcome
            }),
            Err(failure) => Err(SyncError {
                failure,
                replaced,
                stats,
            }),
        }
    }
}

fn machine_of<'a>(
    remote: &'a dyn FolderRemote,
    target: &'a FolderTarget,
    epoch: u64,
    limits: TransferLimits,
) -> Result<Machine<'a>, SyncFailure> {
    let (Some(capabilities), Some(ceilings)) = (remote.capabilities(), remote.ceilings()) else {
        return Err(SyncFailure::Unsupported(
            "it does not know connected folders".to_owned(),
        ));
    };
    if target.access == FolderAccess::Edit && !capabilities.edit {
        return Err(SyncFailure::Unsupported(
            "it can only receive changes".to_owned(),
        ));
    }
    Ok(Machine::new(
        remote,
        &target.folder_id,
        target.connection,
        epoch,
        ceilings,
        limits,
    ))
}

async fn connect(
    machine: &Machine<'_>,
    target: &FolderTarget,
    adopt: bool,
) -> Result<FolderStatus, SyncFailure> {
    let ceilings = &machine.ceilings;
    machine
        .connect(&ConnectFolderParams {
            folder_id: target.folder_id.clone(),
            connection: target.connection,
            path: target.path.clone(),
            adopt,
            access: target.access,
            patterns: target.patterns.clone(),
            limits: FolderLimits {
                max_entries: target.limits.max_entries.min(ceilings.max_entries),
                max_file_bytes: target.limits.max_file_bytes.min(ceilings.max_file_bytes),
                ..target.limits
            },
        })
        .await
}

/// What the machine said about its folder.
struct Scan {
    status: FolderStatus,
    /// Every entry, or only those with a local change.
    all: bool,
    entries: Vec<FolderEntry>,
    left_behind: Vec<LeftBehind>,
    unreported: u32,
}

/// Both sides at once.
struct Compared {
    differences: Differences,
    /// Where the daemon's common state is behind; see [`Run::catch_up`].
    behind: HashMap<String, Behind>,
    media_types: HashMap<String, String>,
    /// In the workspace, if all of its entries were read.
    folders: Option<u64>,
}

impl Compared {
    /// What the daemon has as the common state.
    fn known_common(&self, path: &str) -> Option<Entry> {
        match self.behind.get(path) {
            Some(behind) => behind.daemon,
            None => self.differences.get(path).and_then(|sides| sides.common),
        }
    }
}

/// As the common state, it means that both sides have changed the file.
fn unknown_version() -> Entry {
    Entry::File(File {
        digest: ContentDigest::from_sha256([0; 32]),
        size_bytes: 0,
        executable: false,
    })
}

/// What happened to one entry of the workspace since the last finished sync.
#[derive(Default)]
struct History {
    /// The last version that came from this machine.
    made: Option<Option<Entry>>,
    /// Versions that the workspace had before that, and after it.
    before: Vec<Option<Entry>>,
    later: Vec<Option<Entry>>,
}

impl History {
    fn add(&mut self, is_own: bool, from: Option<Entry>, to: Option<Entry>) {
        if is_own {
            self.before.append(&mut self.later);
            self.before.extend(self.made.replace(to));
            self.before.push(from);
        } else if self.made.is_some() {
            self.later.push(to);
        } else {
            self.before.push(from);
        }
    }
}

/// An entry whose last version from this machine the daemon does not know as common.
#[derive(Clone, Copy)]
struct Behind {
    daemon: Option<Entry>,
    made: Option<Entry>,
}

/// A sync whose workspace side is done.
struct Settled {
    head: VfsWorkspaceRecord,
    compared: Compared,
    decisions: BTreeMap<String, Decision>,
    lost: Vec<Lost>,
    kept_revision: Option<u64>,
    /// Files changed while they were read.
    again: bool,
}

struct PlannedChange {
    change: FolderChange,
    needed: Option<Needed>,
    /// Another one for the same path follows.
    is_first_step: bool,
}

#[derive(Default)]
struct Chunk {
    changes: Vec<PlannedChange>,
    contents: Vec<Needed>,
}

#[derive(Default)]
struct Applied {
    /// Entries that kept their old common state.
    failed: HashSet<String>,
    refused: Vec<RefusedChange>,
    not_storable: Vec<LeftBehind>,
    again: bool,
}

struct Run<'a> {
    sync: &'a WorkspaceSync,
    machine: &'a Machine<'a>,
    target: &'a FolderTarget,
    synced: Option<&'a Synced>,
    replaced: &'a Mutex<Vec<ReplacedFile>>,
}

impl Run<'_> {
    async fn run(&self) -> Result<SyncOutcome, SyncFailure> {
        let status = connect(self.machine, self.target, true).await?;
        self.check_memory(&status)?;
        let all = self.sync.compares_all || self.is_known(&status).is_none();
        let mut scan = self.scan(all).await?;
        if !scan.all && self.is_known(&scan.status).is_none() {
            scan = self.scan(true).await?;
        }
        self.check_memory(&scan.status)?;
        let rule = match (self.target.access, scan.status.condition) {
            (FolderAccess::Read, _) => Rule::Read,
            (FolderAccess::Edit, FolderCondition::Fresh) => Rule::Fresh,
            (FolderAccess::Edit, _) => Rule::Edit,
        };
        let settled = self.settle(&mut scan, rule).await?;
        let plan = self.plan(&settled);
        let nothing_to_do = plan.changes.is_empty() && plan.failed.failed.is_empty();
        let (state, applied) = match self.is_known(&scan.status) {
            Some(synced) if nothing_to_do => (synced.state, plan.failed),
            _ => {
                let applied = self.apply(&settled, plan).await?;
                (self.machine.epoch, applied)
            }
        };
        let snapshot_ref = self.common_tree(&settled, &applied.failed).await?;
        let mut left_behind = scan.left_behind;
        left_behind.extend(applied.not_storable);
        Ok(SyncOutcome {
            synced: Synced {
                state,
                revision: settled.head.revision,
                snapshot_ref,
            },
            folder_path: scan.status.path,
            replaced: Vec::new(),
            unsaved: Unsaved::of(&left_behind, scan.unreported),
            left_behind,
            refused: applied.refused,
            change_count: scan.status.change_count,
            again: settled.again || applied.again,
            stats: SyncStats::default(),
        })
    }

    fn check_memory(&self, status: &FolderStatus) -> Result<(), SyncFailure> {
        if self.synced.is_some() && status.condition == FolderCondition::Fresh {
            return Err(SyncFailure::FolderIsFresh);
        }
        Ok(())
    }

    /// The last sync, if the daemon has exactly its state.
    fn is_known(&self, status: &FolderStatus) -> Option<&Synced> {
        self.synced.filter(|synced| {
            status.condition == FolderCondition::Known && status.state == Some(synced.state)
        })
    }

    async fn scan(&self, all: bool) -> Result<Scan, SyncFailure> {
        let first = self.machine.scan(all, self.sync.saves_all, None).await?;
        if !matches!(
            first.status.condition,
            FolderCondition::Known | FolderCondition::Fresh
        ) {
            return Err(SyncFailure::FolderUnavailable(
                first
                    .status
                    .message
                    .unwrap_or_else(|| "the machine gives no reason".to_owned()),
            ));
        }
        let mut entries = first.entries;
        let mut cursor = first.next_cursor;
        while let Some(next) = cursor {
            let page = self
                .machine
                .scan(all, self.sync.saves_all, Some(next))
                .await?;
            entries.extend(page.entries);
            cursor = page.next_cursor;
        }
        Ok(Scan {
            status: first.status,
            all,
            entries,
            left_behind: first.left_behind,
            unreported: first.unreported_count,
        })
    }

    /// Bring the machine's changes into the workspace.
    async fn settle(&self, scan: &mut Scan, rule: Rule) -> Result<Settled, SyncFailure> {
        let workspaces = &self.sync.workspaces;
        let mut head = workspaces.read_workspace(&self.target.workspace_id).await?;
        // Files that are not what the scan reported any more.
        let mut skipped = HashSet::new();
        for _ in 0..MAX_ATTEMPTS {
            let compared = match self.compare(scan, &head, rule, &skipped).await? {
                Some(compared) => compared,
                // The tree of the last sync is not what the daemon remembers.
                None => {
                    let condition = scan.status.condition;
                    *scan = self.scan(true).await?;
                    if scan.status.condition != condition {
                        return Err(SyncFailure::Interrupted(
                            "the folder was replaced".to_owned(),
                        ));
                    }
                    continue;
                }
            };
            let merged = merge(&compared.differences, rule);
            self.check_limits(&head, &compared, &merged.decisions)
                .await?;

            let result = edits(
                merged.decisions.iter().map(|(path, decision)| {
                    let sides = &compared.differences[path];
                    (path.as_str(), sides.workspace, decision.workspace)
                }),
                &compared.media_types,
            );
            let to_keep = (rule != Rule::Read || self.sync.keeps_replaced)
                && merged.lost.iter().any(|lost| lost.version.is_some());
            let kept = if to_keep {
                edits(
                    machine_version(&compared.differences, rule)
                        .map(|(path, entry)| (path, compared.differences[path].workspace, entry)),
                    &compared.media_types,
                )
            } else {
                Vec::new()
            };

            let gone = content::take(
                self.machine,
                &*self.sync.blobs,
                result.iter().chain(&kept).filter_map(|(path, _)| {
                    let file = compared.differences[*path].machine?.file()?;
                    Some((TreePath::new(*path).ok()?, file.digest, file.size_bytes))
                }),
            )
            .await?;
            if !gone.is_empty() {
                skipped.extend(compared.differences.iter().filter_map(|(path, sides)| {
                    let file = sides.machine?.file()?;
                    gone.contains(&(file.digest, file.size_bytes))
                        .then(|| path.clone())
                }));
                continue;
            }

            let result = self.edit(&head.head_snapshot_ref, result).await?;
            let mut kept_revision = None;
            let mut revisions = Vec::new();
            if to_keep {
                let kept = self.edit(&head.head_snapshot_ref, kept).await?;
                kept_revision = self.find_kept(&kept, &merged.lost).await?;
                if kept_revision.is_none() {
                    revisions.push(NewRevision {
                        kind: RevisionKind::KeptVersion,
                        ..NewRevision::change(kept, self.author())
                    });
                }
            }
            if !revisions.is_empty() || result.snapshot_ref != head.head_snapshot_ref {
                let keeps = !revisions.is_empty();
                revisions.push(NewRevision::change(result, self.author()));
                let commit = workspaces
                    .commit_workspace(CommitWorkspace {
                        workspace_id: self.target.workspace_id.clone(),
                        expected_revision: Some(head.revision),
                        display_name: None,
                        revisions,
                        updated_at_ms: now_ms(),
                    })
                    .await;
                match commit {
                    Ok(record) => {
                        if keeps {
                            kept_revision = Some(record.revision - 1);
                        }
                        head = record;
                    }
                    // Somebody was faster. Their version counts.
                    Err(VfsCatalogError::RevisionConflict { .. }) => {
                        head = workspaces.read_workspace(&self.target.workspace_id).await?;
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            return Ok(Settled {
                head,
                compared,
                decisions: merged.decisions,
                lost: merged.lost,
                kept_revision,
                again: !skipped.is_empty(),
            });
        }
        Err(SyncFailure::Interrupted(
            "the workspace or the folder keeps changing".to_owned(),
        ))
    }

    fn author(&self) -> RevisionAuthor {
        RevisionAuthor::Environment {
            id: self.target.environment_id.clone(),
        }
    }

    async fn edit(
        &self,
        base: &BlobRef,
        edits: Vec<(&str, TreeEdit)>,
    ) -> Result<EditedTree, SyncFailure> {
        let edits = edits.into_iter().map(|(_, edit)| edit).collect();
        Ok(edit_tree(
            &*self.sync.blobs,
            self.sync.blob_graph.as_deref(),
            Some(base),
            edits,
        )
        .await?)
    }

    /// `None` if the tree of the last sync contradicts the daemon.
    async fn compare(
        &self,
        scan: &Scan,
        head: &VfsWorkspaceRecord,
        rule: Rule,
        skipped: &HashSet<String>,
    ) -> Result<Option<Compared>, SyncFailure> {
        let blobs = &*self.sync.blobs;
        let mut differences = Differences::new();
        let mut media_types = HashMap::new();
        for entry in &scan.entries {
            let sides = Sides {
                common: machine_entry(entry.common.as_ref())?,
                workspace: None,
                machine: machine_entry(entry.current.as_ref())?,
            };
            differences.insert(entry.path.as_str().to_owned(), sides);
        }
        let mut set_workspace = |sides: &mut Sides, path: &str, entry: Option<&TreeEntry>| {
            sides.workspace = entry.map(Entry::from_tree);
            if let Some(TreeEntry::File(file)) = entry
                && let Some(media_type) = &file.media_type
            {
                media_types.insert(path.to_owned(), media_type.clone());
            }
        };
        let mut folders = None;
        if scan.all {
            for (path, entry) in list_tree(blobs, &head.head_snapshot_ref).await? {
                *folders.get_or_insert(0) += u64::from(entry.is_directory());
                let path = relative(&path);
                let sides = differences.entry(path.to_owned()).or_default();
                set_workspace(sides, path, Some(&entry));
            }
        } else {
            let Some(synced) = self.synced else {
                return Ok(None);
            };
            // What the scan does not report is the same on the machine as in the
            // tree of the last sync, and what the trees do not differ in is the
            // same in the workspace.
            let trees = TreeReader::new(self.sync.blobs.clone());
            for entry in &scan.entries {
                let path = entry.path.as_str();
                let entry = lookup(&trees, &head.head_snapshot_ref, path).await?;
                if let Some(sides) = differences.get_mut(path) {
                    set_workspace(sides, path, entry.as_ref());
                }
            }
            let changed = diff_trees(
                blobs,
                Some(&synced.snapshot_ref),
                Some(&head.head_snapshot_ref),
            )
            .await?;
            for difference in changed {
                let path = relative(&difference.path);
                let common = difference.left.as_ref().map(Entry::from_tree);
                let sides = differences.entry(path.to_owned()).or_insert(Sides {
                    common,
                    workspace: None,
                    machine: common,
                });
                let unknown = sides.common.is_none() && sides.machine.is_none();
                if sides.common != common && !unknown {
                    return Ok(None);
                }
                set_workspace(sides, path, difference.right.as_ref());
            }
        }
        // What is there is in a folder, also if the daemon has not named that one, for
        // example because it only has entries that stay on the machine.
        for entry in scan.entries.iter().filter(|entry| entry.current.is_some()) {
            for parent in parents(entry.path.as_str()) {
                if let Some(sides) = differences.get_mut(parent)
                    && sides.machine.is_none()
                {
                    sides.machine = Some(Entry::Directory);
                }
            }
        }
        // As if nothing had changed there. The daemon refuses to replace the file.
        let skip = |differences: &mut Differences| {
            for path in skipped {
                if let Some(sides) = differences.get_mut(path) {
                    sides.machine = sides.common;
                }
            }
        };
        skip(&mut differences);
        differences.retain(|_, sides| !sides.all_equal());
        let mut behind = if rule == Rule::Edit {
            self.catch_up(&scan.status, head, &mut differences).await?
        } else {
            HashMap::new()
        };
        for path in skipped {
            if let Some(sides) = differences.get_mut(path)
                && sides.common == Some(unknown_version())
                && let Some(behind) = behind.remove(path)
            {
                sides.common = behind.daemon;
            }
        }
        skip(&mut differences);
        Ok(Some(Compared {
            differences,
            behind,
            media_types,
            folders,
        }))
    }

    /// Correct the common state after a sync that stopped between its commit and
    /// the daemon's answer.
    ///
    /// The workspace then has versions that came from this machine, and the daemon
    /// doesn't know. If a file has changed there since, both sides would seem to
    /// have changed it, and the machine would lose against its own older version.
    /// So whatever this machine brought into the workspace since the last finished
    /// sync is common, unless the daemon has got something later.
    ///
    /// Whether it has cannot always be told: somebody may have put back the version
    /// that the daemon remembers. Then the file is a conflict.
    ///
    /// Returns what the daemon has instead.
    async fn catch_up(
        &self,
        status: &FolderStatus,
        head: &VfsWorkspaceRecord,
        differences: &mut Differences,
    ) -> Result<HashMap<String, Behind>, SyncFailure> {
        let since = self.synced.map(|synced| synced.revision);
        if since == Some(head.revision) || differences.is_empty() {
            return Ok(HashMap::new());
        }
        let mut revisions = self.revisions().await?;
        revisions.retain(|revision| {
            revision.kind != RevisionKind::KeptVersion
                && revision.revision <= head.revision
                && since.is_none_or(|since| revision.revision >= since)
        });
        revisions.reverse();
        let author = self.author();
        let is_own = |revision: &VfsWorkspaceRevision| {
            revision.author == author && revision.kind == RevisionKind::Change
        };
        if !revisions.iter().skip(1).any(is_own) {
            return Ok(HashMap::new());
        }
        let mut histories: HashMap<String, History> = HashMap::new();
        for pair in revisions.windows(2) {
            let changed = diff_trees(
                &*self.sync.blobs,
                Some(&pair[0].snapshot_ref),
                Some(&pair[1].snapshot_ref),
            )
            .await?;
            for difference in changed {
                histories
                    .entry(relative(&difference.path).to_owned())
                    .or_default()
                    .add(
                        is_own(&pair[1]),
                        difference.left.as_ref().map(Entry::from_tree),
                        difference.right.as_ref().map(Entry::from_tree),
                    );
            }
        }
        // The first change of a sync takes the state away.
        let nothing_applied = self.is_known(status).is_some();
        let trees = TreeReader::new(self.sync.blobs.clone());
        let mut behind = HashMap::new();
        for (path, history) in histories {
            let Some(made) = history.made else { continue };
            let Some(sides) = differences.get_mut(&path) else {
                continue;
            };
            if sides.common == made {
                continue;
            }
            let common = if nothing_applied || !history.later.contains(&sides.common) {
                made
            } else {
                let was_common_before = history.before.contains(&sides.common)
                    || match self.synced {
                        Some(synced) => {
                            let entry = lookup(&trees, &synced.snapshot_ref, &path).await?;
                            entry.as_ref().map(Entry::from_tree) == sides.common
                        }
                        None => true,
                    };
                if !was_common_before {
                    continue;
                }
                match made {
                    // Folders have no versions that could be lost.
                    Some(Entry::Directory) => made,
                    _ => Some(unknown_version()),
                }
            };
            let daemon = sides.common;
            behind.insert(path, Behind { daemon, made });
            sides.common = common;
        }
        Ok(behind)
    }

    async fn revisions(&self) -> Result<Vec<VfsWorkspaceRevision>, SyncFailure> {
        Ok(self
            .sync
            .workspaces
            .list_revisions(&self.target.workspace_id, None, HISTORY)
            .await?)
    }

    /// Before anything is changed: a folder that the machine can only take a part
    /// of is worse than one that stays as it is.
    async fn check_limits(
        &self,
        head: &VfsWorkspaceRecord,
        compared: &Compared,
        decisions: &BTreeMap<String, Decision>,
    ) -> Result<(), SyncFailure> {
        let is_file = |entry: Option<Entry>| u64::from(entry.and_then(Entry::file).is_some());
        let is_folder = |entry: Option<Entry>| u64::from(entry == Some(Entry::Directory));
        let (mut files, mut gone_files) = (head.head_totals.files, 0);
        let (mut new_folders, mut gone_folders) = (0, 0);
        for (path, decision) in decisions {
            let before = compared.differences[path].workspace;
            files += is_file(decision.workspace);
            gone_files += is_file(before);
            new_folders += is_folder(decision.workspace);
            gone_folders += is_folder(before);
        }
        files = files.saturating_sub(gone_files);
        let check = |limit, value, max| {
            if value > max {
                return Err(SyncFailure::LimitExceeded { limit, value, max });
            }
            Ok(())
        };
        check("files", files, self.target.max_files)?;

        // The workspace does not know how many folders it has. They are counted if
        // everything was compared, if the workspace has changed, or if there are new
        // ones.
        let is_same = self
            .synced
            .is_some_and(|synced| synced.revision == head.revision);
        let folders = match compared.folders {
            Some(folders) => folders,
            None if is_same && new_folders <= gone_folders => return Ok(()),
            None => {
                let entries = list_tree(&*self.sync.blobs, &head.head_snapshot_ref).await?;
                let folders = entries.iter().filter(|(_, entry)| entry.is_directory());
                folders.count() as u64
            }
        };
        let max = self
            .target
            .limits
            .max_entries
            .min(self.machine.ceilings.max_entries);
        let entries = files + (folders + new_folders).saturating_sub(gone_folders);
        check("files and folders", entries, u64::from(max))
    }

    /// An earlier revision that this machine made with the same lost versions. A
    /// sync that is repeated, or that a file refuses again and again, would
    /// otherwise make one each time.
    async fn find_kept(
        &self,
        kept: &EditedTree,
        lost: &[Lost],
    ) -> Result<Option<u64>, SyncFailure> {
        let author = self.author();
        let candidates = self
            .revisions()
            .await?
            .into_iter()
            .filter(|revision| {
                revision.kind == RevisionKind::KeptVersion && revision.author == author
            })
            .take(KEPT_VERSIONS);
        for revision in candidates {
            let other: HashSet<String> = diff_trees(
                &*self.sync.blobs,
                Some(&revision.snapshot_ref),
                Some(&kept.snapshot_ref),
            )
            .await?
            .into_iter()
            .map(|difference| relative(&difference.path).to_owned())
            .collect();
            if lost
                .iter()
                .all(|lost| lost.version.is_none() || !other.contains(&lost.path))
            {
                return Ok(Some(revision.revision));
            }
        }
        Ok(None)
    }

    /// What the machine has to change, in the order it has to.
    fn plan(&self, settled: &Settled) -> Plan {
        let mut moves = Vec::new();
        let mut removals = Vec::new();
        let mut others = Vec::new();
        let mut failed = Applied::default();
        for (path, decision) in &settled.decisions {
            let machine = settled.compared.differences[path].machine;
            let mut common = settled.compared.known_common(path);
            if machine == decision.machine && common == decision.workspace {
                continue;
            }
            let target = decision.machine;
            // The daemon learns what was common before it changes the file. If it
            // cannot do that, the next sync would otherwise not know any more that
            // the machine's version has lost already.
            if machine != target
                && let Some(behind) = settled.compared.behind.get(path)
                && let Ok(path) = TreePath::new(path.as_str())
            {
                let made = behind.made.map(Entry::to_machine);
                moves.push(PlannedChange {
                    change: FolderChange {
                        path,
                        expected: match &made {
                            Some(content) => ExpectedEntry::Entry {
                                content: content.clone(),
                            },
                            None => ExpectedEntry::Absent {},
                        },
                        target: made,
                    },
                    needed: None,
                    is_first_step: true,
                });
                common = behind.made;
            }
            let refusal = match (TreePath::new(path.as_str()), target) {
                (Err(error), _) => Err(error.to_string()),
                (Ok(_), Some(Entry::File(file)))
                    if file.size_bytes > self.machine.ceilings.max_file_bytes =>
                {
                    Err("the file is larger than the machine accepts".to_owned())
                }
                (Ok(tree_path), _) => Ok(tree_path),
            };
            let tree_path = match refusal {
                Ok(tree_path) => tree_path,
                Err(message) => {
                    failed.failed.insert(path.clone());
                    failed.refused.push(RefusedChange {
                        path: path.clone(),
                        message,
                    });
                    continue;
                }
            };
            // If this is the target already, only the common state moves, whatever is
            // there by now.
            let expected = match machine {
                None => ExpectedEntry::Absent {},
                Some(_) if machine == common && machine != target => ExpectedEntry::Common {},
                Some(machine) => ExpectedEntry::Entry {
                    content: machine.to_machine(),
                },
            };
            let has = machine.and_then(Entry::file).map(|file| file.digest);
            let needed = target
                .and_then(Entry::file)
                .filter(|file| has != Some(file.digest))
                .map(|file| Needed {
                    digest: file.digest,
                    size_bytes: file.size_bytes,
                    begins_at: 0,
                });
            let change = PlannedChange {
                change: FolderChange {
                    path: tree_path,
                    expected,
                    target: target.map(Entry::to_machine),
                },
                needed,
                is_first_step: false,
            };
            if target.is_none() {
                removals.push(change);
            } else {
                others.push(change);
            }
        }
        // What is in a folder before the folder, and all of it before something else
        // takes the place.
        removals.reverse();
        // Like the others, those without a target begin at the end.
        let (mut changes, rest): (Vec<_>, Vec<_>) = moves
            .into_iter()
            .partition(|step| step.change.target.is_none());
        changes.reverse();
        changes.extend(rest);
        changes.extend(removals);
        changes.extend(others);
        Plan { changes, failed }
    }

    /// Change the machine and finish the sync there.
    async fn apply(&self, settled: &Settled, plan: Plan) -> Result<Applied, SyncFailure> {
        let mut applied = plan.failed;
        let mut missing = self.missing(&plan.changes).await?;
        let chunks = self.chunks(plan.changes, |needed| missing.remove(&needed.digest));
        let finish = Some(self.machine.epoch);
        if chunks.is_empty() {
            self.machine.apply(Vec::new(), finish).await?;
            return Ok(applied);
        }

        let last = chunks.len() - 1;
        let mut without_content = Vec::new();
        let mut chunks = VecDeque::from(chunks);
        let mut sent = FuturesOrdered::new();
        for index in 0..=last {
            while sent.len() < CHUNKS_IN_FLIGHT
                && let Some(chunk) = chunks.pop_front()
            {
                let bytes = content::batch_bytes(self.machine);
                let Some(room) = self.machine.limits.room(sent.len(), bytes) else {
                    chunks.push_front(chunk);
                    break;
                };
                sent.push_back(async move {
                    let _room = room;
                    self.send(chunk).await
                });
            }
            let chunk = sent.next().await.expect("one of the chunks is under way");
            let finish = finish.filter(|_| index == last && without_content.is_empty());
            let missing = self
                .apply_chunk(settled, chunk?, finish, &mut applied)
                .await?;
            if finish.is_some() {
                for change in missing {
                    applied
                        .failed
                        .insert(change.change.path.as_str().to_owned());
                    applied.again = true;
                }
            } else {
                without_content.extend(missing);
            }
        }
        drop(sent);

        // The daemon had these contents when it was asked, and lost them.
        let mut chunks = self
            .chunks(without_content, |needed| {
                Some(Needed {
                    begins_at: 0,
                    ..needed
                })
            })
            .into_iter()
            .peekable();
        while let Some(chunk) = chunks.next() {
            let finish = finish.filter(|_| chunks.peek().is_none());
            let chunk = self.send(chunk).await?;
            for change in self
                .apply_chunk(settled, chunk, finish, &mut applied)
                .await?
            {
                applied
                    .failed
                    .insert(change.change.path.as_str().to_owned());
                applied.again = true;
            }
        }
        Ok(applied)
    }

    async fn send(&self, mut chunk: Chunk) -> Result<Chunk, SyncFailure> {
        let contents = std::mem::take(&mut chunk.contents);
        content::send(self.machine, &*self.sync.blobs, contents).await?;
        Ok(chunk)
    }

    /// Returns the changes that lack their content.
    async fn apply_chunk(
        &self,
        settled: &Settled,
        chunk: Chunk,
        finish: Option<u64>,
        applied: &mut Applied,
    ) -> Result<Vec<PlannedChange>, SyncFailure> {
        let changes = chunk
            .changes
            .iter()
            .map(|change| change.change.clone())
            .collect();
        let response = self.machine.apply(changes, finish).await?;
        let mut not_applied: HashMap<usize, _> = response
            .not_applied
            .into_iter()
            .map(|not_applied| (not_applied.index as usize, not_applied))
            .collect();
        let mut without_content = Vec::new();
        let mut made = HashSet::new();
        for (index, change) in chunk.changes.into_iter().enumerate() {
            let path = change.change.path.as_str().to_owned();
            let Some(not_applied) = not_applied.remove(&index) else {
                if !change.is_first_step {
                    made.insert(path);
                }
                continue;
            };
            match not_applied.reason {
                NotAppliedReason::MissingContent => without_content.push(change),
                NotAppliedReason::NotStorable => applied.not_storable.push(LeftBehind {
                    path,
                    reason: LeftBehindReason::NotStorable,
                    file_count: 1,
                    file_count_truncated: false,
                    unreported_change: false,
                }),
                NotAppliedReason::Changed => {
                    applied.failed.insert(path);
                    applied.again = true;
                }
                NotAppliedReason::Refused | NotAppliedReason::Unknown => {
                    applied.failed.insert(path.clone());
                    applied.refused.push(RefusedChange {
                        path,
                        message: not_applied
                            .message
                            .unwrap_or_else(|| "the system of the machine refused it".to_owned()),
                    });
                }
            }
        }
        self.replaced
            .lock()
            .expect("replaced files poisoned")
            .extend(
                settled
                    .lost
                    .iter()
                    .filter(|lost| made.contains(&lost.path))
                    .map(|lost| ReplacedFile {
                        path: lost.path.clone(),
                        workspace: lost.workspace,
                        kept_revision: settled.kept_revision.filter(|_| lost.version.is_some()),
                    }),
            );
        Ok(without_content)
    }

    /// The contents that the daemon has nowhere.
    async fn missing(
        &self,
        changes: &[PlannedChange],
    ) -> Result<HashMap<ContentDigest, Needed>, SyncFailure> {
        let mut needed: HashMap<ContentDigest, Needed> = changes
            .iter()
            .filter_map(|change| change.needed)
            .map(|needed| (needed.digest, needed))
            .collect();
        let page = self.machine.ceilings.max_page_entries as usize;
        // Asking costs a message. A few small contents cost less.
        let bytes: u64 = needed.values().map(|needed| needed.size_bytes).sum();
        if bytes <= SEND_UNASKED_BYTES && needed.len() <= page {
            return Ok(needed);
        }
        let digests: Vec<ContentDigest> = needed.keys().copied().collect();
        let pages: Vec<Vec<ContentDigest>> = digests
            .chunks(page)
            .map(<[ContentDigest]>::to_vec)
            .collect();
        let answers: Vec<ListMissingContentResponse> = stream::iter(pages)
            .map(|page| self.machine.list_missing(page))
            .buffer_unordered(CHUNKS_IN_FLIGHT)
            .try_collect()
            .await?;
        let mut missing = HashMap::new();
        for answer in answers {
            for digest in answer.digests {
                missing.extend(needed.remove_entry(&digest));
            }
            // From a sync that was interrupted.
            for partial in answer.partial {
                if let Some(needed) = missing.get_mut(&partial.digest) {
                    needed.begins_at = partial.offset;
                }
            }
        }
        Ok(missing)
    }

    /// Messages with changes, each with the contents that have to be there first.
    fn chunks(
        &self,
        changes: Vec<PlannedChange>,
        mut send: impl FnMut(Needed) -> Option<Needed>,
    ) -> Vec<Chunk> {
        let max_changes = self.machine.ceilings.max_page_entries as usize;
        let mut chunks = Vec::new();
        let mut chunk = Chunk::default();
        let mut path_bytes = 0;
        let mut content_bytes = 0;
        for change in changes {
            let content = change.needed.and_then(&mut send);
            let size = content.map_or(0, |needed| needed.size_bytes);
            let path = change.change.path.as_str().len();
            if !chunk.changes.is_empty()
                && (chunk.changes.len() == max_changes
                    || path_bytes + path > CHUNK_PATH_BYTES
                    || content_bytes + size > CHUNK_BYTES)
            {
                chunks.push(std::mem::take(&mut chunk));
                path_bytes = 0;
                content_bytes = 0;
            }
            path_bytes += path;
            content_bytes += size;
            chunk.contents.extend(content);
            chunk.changes.push(change);
        }
        if !chunk.changes.is_empty() {
            chunks.push(chunk);
        }
        chunks
    }

    /// What both sides have in common now.
    async fn common_tree(
        &self,
        settled: &Settled,
        failed: &HashSet<String>,
    ) -> Result<BlobRef, SyncFailure> {
        let head = &settled.head.head_snapshot_ref;
        if failed.is_empty() {
            return Ok(head.clone());
        }
        let around: HashSet<&str> = settled
            .compared
            .behind
            .iter()
            .filter(|(path, behind)| {
                let machine = settled.compared.differences.get(*path);
                let changes = machine.map(|sides| sides.machine)
                    != settled
                        .decisions
                        .get(*path)
                        .map(|decision| decision.machine);
                behind.made.is_some() && changes
            })
            .flat_map(|(path, _)| parents(path))
            .collect();
        // A folder has to be there for what is in it, whatever the daemon has for
        // the folder itself. The next sync sees that the two differ.
        let in_use: HashSet<&str> = settled
            .decisions
            .iter()
            .filter(|(path, decision)| decision.workspace.is_some() && !failed.contains(*path))
            .flat_map(|(path, _)| parents(path))
            .collect();
        let mut edits = edits(
            settled
                .decisions
                .iter()
                .filter(|(path, _)| failed.contains(*path) && !in_use.contains(path.as_str()))
                .map(|(path, decision)| {
                    let common = match settled.compared.behind.get(path) {
                        // It was told in the first step, and with it what is around.
                        Some(behind) => behind.made,
                        None if around.contains(path.as_str()) => Some(Entry::Directory),
                        None => settled.compared.known_common(path),
                    };
                    (path.as_str(), decision.workspace, common)
                }),
            &settled.compared.media_types,
        );
        // The daemon said what was common. If the store does not have it, or with
        // another size, the tree cannot either. The next sync sees that the two differ.
        let files = edits.iter_mut().filter_map(|(_, edit)| {
            let file = edit.entry.as_ref()?.file()?;
            Some((file.blob_ref.clone(), file.size_bytes, &mut edit.entry))
        });
        let (refs, files): (Vec<_>, Vec<_>) = files
            .map(|(blob, size_bytes, entry)| (blob, (size_bytes, entry)))
            .unzip();
        let stored = content::retain(&*self.sync.blobs, &refs).await?;
        for ((size_bytes, entry), stored) in files.into_iter().zip(stored) {
            if stored != Some(size_bytes) {
                *entry = None;
            }
        }
        Ok(self.edit(head, edits).await?.snapshot_ref)
    }
}

struct Plan {
    changes: Vec<PlannedChange>,
    /// Changes that the machine cannot be asked for.
    failed: Applied,
}

/// Edits that turn `before` into `after`, for paths in their order.
fn edits<'a>(
    entries: impl Iterator<Item = (&'a str, Option<Entry>, Option<Entry>)>,
    media_types: &HashMap<String, String>,
) -> Vec<(&'a str, TreeEdit)> {
    // Nothing is below these afterwards, and the edit of the path itself says so.
    let mut closed = HashSet::new();
    let mut edits = Vec::new();
    for (path, before, after) in entries {
        let below_closed = parents(path).any(|parent| closed.contains(parent));
        if after != Some(Entry::Directory) && before != after {
            closed.insert(path);
        }
        if before == after || below_closed {
            continue;
        }
        // The machine knows no media types. The name of a file still says the same.
        let entry = after.map(|entry| entry.to_tree(media_types.get(path).cloned()));
        let path_in_tree =
            VfsPath::parse(path).expect("a tree path without its slash is a valid tree path");
        edits.push((
            path,
            TreeEdit {
                path: path_in_tree,
                entry,
            },
        ));
    }
    edits
}

fn machine_entry(content: Option<&TreeContent>) -> Result<Option<Entry>, SyncFailure> {
    content
        .map(|content| {
            Entry::from_machine(content).ok_or_else(|| {
                SyncFailure::Unsupported("it reported a file without its digest".to_owned())
            })
        })
        .transpose()
}

async fn lookup(
    trees: &TreeReader,
    tree: &BlobRef,
    path: &str,
) -> Result<Option<TreeEntry>, SyncFailure> {
    let path = VfsPath::parse(path).map_err(VfsError::from)?;
    match trees.lookup(tree, &path).await {
        Ok(entry) => Ok(Some(entry)),
        Err(VfsError::NotFound { .. } | VfsError::NotADirectory { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The spelling of the machine, without the slash in front.
fn relative(path: &VfsPath) -> &str {
    path.as_str().trim_start_matches('/')
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}
