//! The whole family against a real directory, the way the runtime uses it.

use environment_protocol::{
    data::folder::{
        AwaitedFolder, ContentPart, FolderChange, FolderLimits, NotAppliedReason,
        WaitFoldersParams, WaitFoldersResponse,
    },
    error::ErrorData,
};

use super::*;
use crate::dispatch::RequestContext;

mod failures;
#[cfg(any(target_os = "macos", windows))]
mod spelling;
#[cfg(windows)]
mod windows;

const MIB: u64 = 1024 * 1024;

struct Fixture {
    temp: tempfile::TempDir,
    manager: FolderManager,
    epoch: u64,
    /// Scans have to bring everything.
    complete: bool,
    limits: FolderLimits,
    patterns: Vec<String>,
    access: FolderAccess,
}

fn digest(data: &[u8]) -> ContentDigest {
    ContentDigest::from_sha256(Sha256::digest(data).into())
}

fn file(data: &[u8]) -> TreeContent {
    TreeContent::File {
        size_bytes: data.len() as u64,
        executable: false,
        digest: Some(digest(data)),
    }
}

fn directory() -> TreeContent {
    TreeContent::Directory {}
}

fn tree(path: &str) -> TreePath {
    TreePath::new(path).unwrap()
}

/// A change of something that nobody changed here.
fn make(path: &str, target: TreeContent) -> FolderChange {
    FolderChange {
        path: tree(path),
        expected: ExpectedEntry::Common {},
        target: Some(target),
    }
}

fn remove(path: &str) -> FolderChange {
    FolderChange {
        path: tree(path),
        expected: ExpectedEntry::Common {},
        target: None,
    }
}

/// Instead of what a scan reported.
fn replace(path: &str, current: Option<TreeContent>, target: Option<TreeContent>) -> FolderChange {
    FolderChange {
        path: tree(path),
        expected: current.map_or(ExpectedEntry::Absent {}, |content| ExpectedEntry::Entry {
            content,
        }),
        target,
    }
}

/// Both sides have had it.
fn agree(path: &str, content: Option<TreeContent>) -> FolderChange {
    replace(path, content.clone(), content)
}

fn manager(base: &Path) -> FolderManager {
    let root = base.join("root");
    let state = base.join("state");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let confinement = Arc::new(Confinement::new(root, state.clone()).unwrap());
    FolderManager::new(FolderConfig {
        cwd: confinement.root_path().clone(),
        confinement,
        state_dir: state,
        limits: crate::data_limits().folder.unwrap(),
        max_wait_ms: 60_000,
    })
    .unwrap()
}

impl Fixture {
    async fn new() -> Self {
        Self::with(|_| {}).await
    }

    async fn with(adjust: impl FnOnce(&mut Self)) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let mut fixture = Self {
            manager: manager(&temp.path().canonicalize().unwrap()),
            temp,
            epoch: 0,
            complete: false,
            limits: FolderLimits {
                max_entries: 1000,
                max_new_files: 100,
                max_new_bytes: MIB,
                max_file_bytes: MIB,
            },
            patterns: Vec::new(),
            access: FolderAccess::Edit,
        };
        adjust(&mut fixture);
        fixture.connect(1, false).await.unwrap();
        fixture
    }

    fn base(&self) -> PathBuf {
        self.temp.path().canonicalize().unwrap()
    }

    async fn connect(&self, connection: u64, adopt: bool) -> Result<FolderStatus, ProtocolError> {
        self.manager
            .connect(ConnectFolderParams {
                folder_id: "f".into(),
                connection,
                path: FolderPath::Relative {
                    path: tree("home/folder"),
                },
                adopt,
                access: self.access,
                patterns: self.patterns.clone(),
                limits: self.limits,
            })
            .await
    }

    /// Another daemon, with what the last one stored.
    fn restart(&mut self) {
        self.manager = manager(&self.base());
    }

    fn at(&self, path: &str) -> PathBuf {
        let folder = self.base().join("root/home/folder");
        if path.is_empty() {
            folder
        } else {
            folder.join(path)
        }
    }

    fn write(&self, path: &str, data: &[u8]) {
        let path = self.at(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }

    fn read(&self, path: &str) -> Vec<u8> {
        std::fs::read(self.at(path)).unwrap()
    }

    async fn scan_as(&self, all: bool, limit: u32, cursor: Option<String>) -> ScanFolderResponse {
        self.manager
            .scan(ScanFolderParams {
                folder_id: "f".into(),
                connection: 1,
                epoch: self.epoch,
                all,
                complete: self.complete,
                cursor,
                limit,
            })
            .await
            .unwrap()
    }

    /// Begins a sync.
    async fn scan(&mut self) -> ScanFolderResponse {
        self.epoch += 1;
        self.scan_as(false, 1000, None).await
    }

    async fn send(&self, contents: &[&[u8]]) {
        self.manager
            .write_content(WriteFolderContentParams {
                folder_id: "f".into(),
                connection: 1,
                epoch: self.epoch,
                parts: contents
                    .iter()
                    .map(|data| ContentPart {
                        digest: digest(data),
                        size_bytes: data.len() as u64,
                        offset: 0,
                        data: (*data).into(),
                    })
                    .collect(),
            })
            .await
            .unwrap();
    }

    fn params(&self, changes: Vec<FolderChange>, finish: bool) -> ApplyFolderChangesParams {
        ApplyFolderChangesParams {
            folder_id: "f".into(),
            connection: 1,
            epoch: self.epoch,
            changes,
            finish: finish.then_some(self.epoch),
        }
    }

    /// Ends a sync, and answers what was not made.
    async fn apply(&self, changes: Vec<FolderChange>) -> Vec<(u32, NotAppliedReason)> {
        let response = self
            .manager
            .apply(self.params(changes, true))
            .await
            .unwrap();
        response
            .not_applied
            .into_iter()
            .map(|entry| (entry.index, entry.reason))
            .collect()
    }

    /// One sync that takes everything the machine has.
    async fn take_all(&mut self) {
        let scan = self.scan().await;
        let changes = scan
            .entries
            .into_iter()
            .map(|entry| agree(entry.path.as_str(), entry.current))
            .collect();
        assert_eq!(self.apply(changes).await, []);
    }

    async fn require(&self, state: u64) -> Result<(), ProtocolError> {
        self.manager
            .require(&RequiredFolder {
                folder_id: "f".into(),
                connection: 1,
                state,
            })
            .await
    }

    /// Temporary files that are still in the folder.
    fn staged(&self) -> Vec<String> {
        fn visit(path: &Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(path).unwrap().flatten() {
                let name = entry.file_name().into_string().unwrap_or_default();
                if name.starts_with(compare::STAGE_PREFIX) {
                    found.push(name);
                } else if entry.file_type().unwrap().is_dir() {
                    visit(&entry.path(), found);
                }
            }
        }
        let mut found = Vec::new();
        visit(&self.at(""), &mut found);
        found
    }
}

type Reported<'a> = (&'a str, Option<&'a TreeContent>, Option<&'a TreeContent>);

fn entries(scan: &ScanFolderResponse) -> Vec<Reported<'_>> {
    scan.entries
        .iter()
        .map(|entry| {
            (
                entry.path.as_str(),
                entry.common.as_ref(),
                entry.current.as_ref(),
            )
        })
        .collect()
}

fn paths(scan: &ScanFolderResponse) -> Vec<&str> {
    scan.entries
        .iter()
        .map(|entry| entry.path.as_str())
        .collect()
}

fn left(scan: &ScanFolderResponse) -> Vec<(&str, LeftBehindReason, u32)> {
    let mut left: Vec<_> = scan
        .left_behind
        .iter()
        .map(|left| (left.path.as_str(), left.reason, left.file_count))
        .collect();
    left.sort_unstable();
    left
}

fn reason(error: &ProtocolError) -> Option<PreconditionReason> {
    match error.data {
        ErrorData::FailedPrecondition { reason } => Some(reason),
        _ => None,
    }
}

#[tokio::test]
async fn changes_go_both_ways() {
    let mut folder = Fixture::new().await;
    let scan = folder.scan().await;
    assert_eq!(scan.status.condition, FolderCondition::Fresh);
    assert_eq!(entries(&scan), []);

    folder.send(&[b"one", b"two"]).await;
    let refused = folder
        .apply(vec![
            make("a", directory()),
            make("a/one", file(b"one")),
            make("deep/er/two", file(b"two")),
            make("empty", file(b"")),
        ])
        .await;
    assert_eq!(refused, []);
    assert_eq!(folder.read("a/one"), b"one");
    assert_eq!(folder.read("deep/er/two"), b"two");
    assert_eq!(folder.read("empty"), b"");
    folder.require(1).await.unwrap();

    let scan = folder.scan().await;
    assert_eq!(scan.status.condition, FolderCondition::Known);
    assert_eq!(scan.status.state, Some(1));
    assert_eq!(entries(&scan), []);

    folder.write("a/one", b"ONE");
    folder.write("new/file", b"new");
    std::fs::remove_file(folder.at("empty")).unwrap();
    let scan = folder.scan().await;
    assert_eq!(
        entries(&scan),
        [
            ("a/one", Some(&file(b"one")), Some(&file(b"ONE"))),
            ("empty", Some(&file(b"")), None),
            ("new", None, Some(&directory())),
            ("new/file", None, Some(&file(b"new"))),
        ]
    );
    let wanted = |path, data: &[u8], offset| WantedContent {
        path: tree(path),
        digest: digest(data),
        offset,
    };
    let read = folder
        .manager
        .read_content(ReadFolderContentParams {
            folder_id: "f".into(),
            connection: 1,
            files: vec![
                wanted("a/one", b"ONE", 0),
                wanted("a/one", b"one", 0),
                wanted("new/file", b"new", 1),
                wanted("new/file", b"new", 0),
            ],
            max_bytes: 4,
        })
        .await
        .unwrap();
    assert_eq!(
        read.contents,
        [
            FolderContent::Data {
                data: b"ONE".as_slice().into(),
                truncated: false
            },
            FolderContent::Changed {},
            FolderContent::Data {
                data: b"e".as_slice().into(),
                truncated: true
            },
        ]
    );
    // Nothing was agreed on, so everything is reported again.
    assert_eq!(folder.apply(vec![]).await, []);
    assert_eq!(paths(&folder.scan().await), paths(&scan));
}

/// Large folders are looked at on several threads.
#[tokio::test]
async fn every_kind_of_change_is_found_in_a_large_folder() {
    let mut folder = Fixture::with(|fixture| fixture.limits.max_new_files = 1000).await;
    for index in 0..700 {
        folder.write(&format!("{}/{index}", index % 7), b"x");
    }
    folder.take_all().await;
    assert_eq!(entries(&folder.scan().await), []);
    folder.write("1/8", b"y");
    std::fs::remove_file(folder.at("2/9")).unwrap();
    std::fs::remove_dir_all(folder.at("3")).unwrap();
    folder.write("3", b"file");
    std::fs::remove_file(folder.at("4/11")).unwrap();
    folder.write("4/11/in", b"x");
    folder.write("5/new", b"x");
    let scan = folder.scan().await;
    let found: Vec<_> = paths(&scan)
        .into_iter()
        .filter(|path| !path.starts_with("3/"))
        .collect();
    assert_eq!(found, ["1/8", "2/9", "3", "4/11", "4/11/in", "5/new"]);
    assert_eq!(scan.entries.len(), found.len() + 100);
}

#[tokio::test]
async fn a_local_change_is_never_replaced() {
    let mut folder = Fixture::new().await;
    folder.write("mine", b"mine");
    folder.write("both", b"one");
    folder.take_all().await;
    folder.write("both", b"two");
    folder.write("new", b"local");
    folder.scan().await;
    folder.send(&[b"theirs"]).await;
    let refused = folder
        .apply(vec![
            make("both", file(b"theirs")),
            make("new", file(b"theirs")),
            remove("mine"),
        ])
        .await;
    use NotAppliedReason::Changed;
    assert_eq!(refused, [(0, Changed), (1, Changed)]);
    assert_eq!(folder.read("both"), b"two");
    assert_eq!(folder.read("new"), b"local");
    assert!(!folder.at("mine").exists());

    // With the right expectation both are.
    let scan = folder.scan().await;
    assert_eq!(paths(&scan), ["both", "new"]);
    folder.send(&[b"theirs"]).await;
    let refused = folder
        .apply(vec![
            replace("both", Some(file(b"two")), Some(file(b"theirs"))),
            replace("new", Some(file(b"local")), Some(file(b"theirs"))),
        ])
        .await;
    assert_eq!(refused, []);
    assert_eq!(folder.read("both"), b"theirs");
    assert_eq!(entries(&folder.scan().await), []);
}

#[tokio::test]
async fn what_both_sides_had_moves_the_common_state_whatever_is_there_now() {
    let mut folder = Fixture::new().await;
    folder.write("file", b"a");
    folder.write("gone", b"x");
    folder.scan().await;
    folder.write("file", b"b");
    let refused = folder
        .apply(vec![agree("file", Some(file(b"a"))), agree("gone", None)])
        .await;
    assert_eq!(refused, []);
    assert_eq!(
        entries(&folder.scan().await),
        [
            ("file", Some(&file(b"a")), Some(&file(b"b"))),
            ("gone", None, Some(&file(b"x"))),
        ]
    );
}

#[tokio::test]
async fn two_changes_of_the_same_size_within_a_moment_are_both_found() {
    let mut folder = Fixture::new().await;
    for round in 0..5u8 {
        folder.write("file", &[round]);
        let scan = folder.scan().await;
        let content = file(&[round]);
        assert_eq!(
            scan.entries.last().and_then(|entry| entry.current.as_ref()),
            Some(&content),
            "round {round}"
        );
        folder.apply(vec![agree("file", Some(content))]).await;
    }
}

#[tokio::test]
async fn a_folder_that_is_gone_or_replaced_begins_anew() {
    let mut folder = Fixture::new().await;
    folder.write("file", b"data");
    folder.take_all().await;
    std::fs::remove_dir_all(folder.at("")).unwrap();
    let scan = folder.scan().await;
    assert_eq!(scan.status.condition, FolderCondition::Fresh);
    assert_eq!(scan.status.state, None);
    assert_eq!(entries(&scan), [], "nobody deleted the file");
    folder.send(&[b"data"]).await;
    assert_eq!(folder.apply(vec![make("file", file(b"data"))]).await, []);
    assert_eq!(folder.read("file"), b"data");

    // Replaced between the scan and the changes.
    folder.scan().await;
    std::fs::rename(folder.at(""), folder.base().join("root/home/away")).unwrap();
    std::fs::create_dir(folder.at("")).unwrap();
    let error = folder
        .manager
        .apply(folder.params(vec![remove("file")], true))
        .await
        .unwrap_err();
    assert_eq!(reason(&error), Some(PreconditionReason::FolderNotReady));
    let error = folder.require(1).await.unwrap_err();
    assert_eq!(reason(&error), Some(PreconditionReason::FolderNotReady));
    let scan = folder.scan().await;
    assert_eq!(scan.status.condition, FolderCondition::Fresh);
    assert_eq!(entries(&scan), []);
}

#[tokio::test]
async fn the_common_state_survives_the_daemon_and_an_adopted_folder_is_fresh() {
    let mut folder = Fixture::new().await;
    folder.write("file", b"data");
    folder.take_all().await;
    folder.restart();
    let scan = folder.scan().await;
    assert_eq!(scan.status.condition, FolderCondition::Known);
    assert_eq!(scan.status.state, Some(1));
    assert_eq!(entries(&scan), []);

    // A daemon that lost its memory.
    let elsewhere = tempfile::tempdir().unwrap();
    folder.manager = manager(&elsewhere.path().canonicalize().unwrap());
    std::fs::remove_dir_all(folder.base().join("state/folders")).unwrap();
    folder.restart();
    assert!(folder.manager.list().await.folders.is_empty());
    let error = folder.connect(1, false).await.unwrap_err();
    assert_eq!(reason(&error), Some(PreconditionReason::NotEmpty));
    let status = folder.connect(1, true).await.unwrap();
    assert_eq!(status.condition, FolderCondition::Fresh);
    let scan = folder.scan().await;
    assert_eq!(entries(&scan), [("file", None, Some(&file(b"data")))]);
}

#[tokio::test]
async fn a_folder_whose_index_is_damaged_is_forgotten() {
    let mut folder = Fixture::new().await;
    for index in 0..50 {
        folder.write(&format!("{index}"), b"data");
    }
    folder.take_all().await;
    let elsewhere = tempfile::tempdir().unwrap();
    folder.manager = manager(&elsewhere.path().canonicalize().unwrap());
    let indexes = std::fs::read_dir(folder.base().join("state/folders")).unwrap();
    let index = indexes.flatten().next().unwrap().path();
    let database = index.join("index.sqlite3");
    // Work of the first daemon can still have it open. The last one to close it
    // takes the log along.
    tokio::time::timeout(Duration::from_secs(60), async {
        while index.join("index.sqlite3-wal").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first daemon lets go of the index");
    let mut bytes = std::fs::read(&database).unwrap();
    let length = bytes.len();
    bytes[length / 2..].fill(0x5a);
    std::fs::write(&database, bytes).unwrap();
    folder.restart();
    assert!(folder.manager.list().await.folders.is_empty());
    assert!(!index.exists());
    assert_eq!(folder.read("7"), b"data");
}

#[tokio::test]
async fn fences_refuse_what_came_too_late() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    folder.scan().await;
    let refused = |error: ProtocolError| {
        assert_eq!(reason(&error), Some(PreconditionReason::FolderSuperseded));
    };
    folder.epoch = 1;
    let old = folder.params(vec![make("a", directory())], false);
    refused(folder.manager.apply(old).await.unwrap_err());
    folder.epoch = 2;
    let finish = folder.params(vec![make("a", directory())], true);
    let first = folder.manager.apply(finish.clone()).await.unwrap();
    assert_eq!(folder.manager.apply(finish).await.unwrap(), first);
    let over = folder.params(vec![], false);
    refused(folder.manager.apply(over).await.unwrap_err());

    // A higher connection ends the earlier one, even if it fails itself.
    let error = folder.connect(2, false).await.unwrap_err();
    assert_eq!(reason(&error), Some(PreconditionReason::NotEmpty));
    assert!(folder.manager.list().await.folders.is_empty());
    folder.connect(2, true).await.unwrap();
    refused(folder.connect(1, true).await.unwrap_err());
    let disconnect = |connection| {
        folder.manager.disconnect(DisconnectFolderParams {
            folder_id: "f".into(),
            connection,
        })
    };
    disconnect(1).await.unwrap();
    assert_eq!(folder.manager.list().await.folders.len(), 1);
    disconnect(2).await.unwrap();
    assert!(folder.manager.list().await.folders.is_empty());
    assert!(folder.at("a").exists());
}

#[tokio::test]
async fn folders_do_not_overlap() {
    let folder = Fixture::new().await;
    for (path, fits) in [
        ("home/folder/in", false),
        ("home/folders", true),
        ("home", false),
    ] {
        let connected = folder
            .manager
            .connect(ConnectFolderParams {
                folder_id: format!("other-{}", path.len()),
                connection: 1,
                path: FolderPath::Relative { path: tree(path) },
                adopt: true,
                access: FolderAccess::Edit,
                patterns: Vec::new(),
                limits: folder.limits,
            })
            .await;
        assert_eq!(connected.is_ok(), fits, "{path}: {connected:?}");
    }
    assert!(!folder.at("in").exists(), "a refusal leaves nothing");
}

#[tokio::test]
async fn pages_come_from_one_comparison() {
    let mut folder = Fixture::new().await;
    for index in 0..10 {
        folder.write(&format!("{index}"), b"x");
    }
    folder.epoch = 1;
    let first = folder.scan_as(false, 4, None).await;
    let cursor = first.next_cursor.clone().unwrap();
    folder.write("55", b"later");
    let second = folder.scan_as(false, 4, Some(cursor.clone())).await;
    let third = folder.scan_as(false, 4, second.next_cursor.clone()).await;
    assert_eq!(third.next_cursor, None);
    let found: Vec<_> = [&first, &second, &third]
        .into_iter()
        .flat_map(paths)
        .collect();
    assert_eq!(found, ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"]);
    folder.scan_as(false, 4, None).await;
    let error = folder
        .manager
        .scan(ScanFolderParams {
            folder_id: "f".into(),
            connection: 1,
            epoch: 1,
            all: false,
            complete: false,
            cursor: Some(cursor),
            limit: 4,
        })
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ProtocolErrorKind::Expired);
}

#[tokio::test]
async fn generated_and_ignored_entries_stay_behind() {
    let mut folder = Fixture::with(|fixture| fixture.patterns = vec!["*.tmp".into()]).await;
    folder.write("tracked.log", b"known");
    folder.write("build/known", b"known");
    folder.take_all().await;

    folder.write(".gitignore", b"*.log\nbuild/\n");
    folder.write("tracked.log", b"changed");
    folder.write("other.log", b"x");
    folder.write("build/known", b"changed");
    folder.write("build/other", b"x");
    folder.write("node_modules/a/b.js", b"x");
    folder.write("node_modules/c.js", b"x");
    folder.write("env/pyvenv.cfg", b"");
    folder.write("env/bin/python", b"");
    folder.write("x.tmp", b"");
    folder.write("build/.DS_Store", b"");
    folder.write("Thumbs.db", b"");
    // Nothing in it is reported, so neither is the directory.
    folder.write("only/ignored/y.tmp", b"");
    std::fs::create_dir(folder.at("empty")).unwrap();
    let scan = folder.scan().await;
    assert_eq!(
        paths(&scan),
        [".gitignore", "build/known", "empty", "tracked.log"]
    );
    use LeftBehindReason::{Generated, Ignored};
    assert_eq!(
        left(&scan),
        [
            ("Thumbs.db", Generated, 1),
            ("build", Ignored, 3),
            ("env", Generated, 2),
            ("node_modules", Generated, 2),
            ("only/ignored/y.tmp", Ignored, 1),
            ("other.log", Ignored, 1),
            ("x.tmp", Ignored, 1),
        ]
    );

    folder.write(".lightspeedignore", b"!env\n!other.log\n");
    let scan = folder.scan().await;
    assert!(paths(&scan).contains(&"env/bin/python"));
    assert!(paths(&scan).contains(&"other.log"));
    assert!(!paths(&scan).contains(&"node_modules"));
}

#[tokio::test]
async fn a_directory_that_grows_too_fast_waits_and_the_rest_goes_on() {
    let mut folder = Fixture::new().await;
    folder.write("known/file", b"x");
    folder.take_all().await;
    for index in 0..150 {
        folder.write(&format!("many/deep/{index}"), b"x");
        folder.write(&format!("known/{index}"), b"x");
    }
    folder.write("known/file", b"changed");
    folder.write("few/a", b"x");
    let scan = folder.scan().await;
    assert_eq!(paths(&scan), ["few", "few/a", "known/file"]);
    assert_eq!(
        left(&scan),
        [
            ("known", LeftBehindReason::TooManyNew, 151),
            ("many", LeftBehindReason::TooManyNew, 150),
        ]
    );
    // One directory is let through, and the other gets below the limit.
    folder.patterns = vec!["!/many/".into(), "/known/1*".into()];
    folder.connect(1, false).await.unwrap();
    let scan = folder.scan().await;
    assert_eq!(scan.entries.len(), 2 + 1 + 152 + (150 - 61));
}

#[tokio::test]
async fn a_folder_has_no_more_entries_than_its_limit() {
    let mut folder = Fixture::with(|fixture| fixture.limits.max_entries = 60).await;
    for index in 0..40 {
        folder.write(&format!("large/{index}"), b"x");
        if index < 20 {
            folder.write(&format!("small/{index}"), b"x");
        }
    }
    let scan = folder.scan().await;
    assert_eq!(scan.entries.len(), 21);
    assert_eq!(left(&scan), [("large", LeftBehindReason::TooManyNew, 40)]);
}

#[tokio::test]
async fn what_the_runtime_has_too_is_reported_whatever_the_rules_say() {
    let mut folder = Fixture::with(|fixture| fixture.patterns = vec!["*.log".into()]).await;
    folder.write("a.log", b"mine");
    assert_eq!(entries(&folder.scan().await), []);
    folder.send(&[b"theirs"]).await;
    let refused = folder.apply(vec![make("a.log", file(b"theirs"))]).await;
    assert_eq!(refused, [(0, NotAppliedReason::Changed)]);
    let scan = folder.scan().await;
    assert_eq!(entries(&scan), [("a.log", None, Some(&file(b"mine")))]);
}

#[cfg(unix)]
#[tokio::test]
async fn links_are_neither_followed_nor_taken_for_a_removal() {
    use std::os::unix::fs::symlink;
    let mut folder = Fixture::new().await;
    folder.write("dir/file", b"data");
    folder.write("file", b"data");
    folder.take_all().await;
    let outside = folder.base().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("file"), b"untouched").unwrap();
    std::fs::remove_dir_all(folder.at("dir")).unwrap();
    symlink(&outside, folder.at("dir")).unwrap();
    std::fs::remove_file(folder.at("file")).unwrap();
    symlink(outside.join("file"), folder.at("file")).unwrap();
    symlink("nowhere", folder.at("new")).unwrap();
    let scan = folder.scan().await;
    assert_eq!(entries(&scan), []);
    use LeftBehindReason::NotAFile;
    assert_eq!(
        left(&scan),
        [
            ("dir", NotAFile, 1),
            ("file", NotAFile, 1),
            ("new", NotAFile, 1)
        ]
    );
    let all = folder.scan_as(true, 1000, None).await;
    assert_eq!(paths(&all), ["dir", "dir/file", "file"]);
    assert!(
        all.entries
            .iter()
            .all(|entry| entry.common == entry.current)
    );
    folder.send(&[b"theirs"]).await;
    let refused = folder
        .apply(vec![
            make("dir/file", file(b"theirs")),
            make("dir/new", file(b"theirs")),
            make("file", file(b"theirs")),
            remove("dir/file"),
        ])
        .await;
    use NotAppliedReason::Refused;
    assert_eq!(
        refused,
        [(0, Refused), (1, Refused), (2, Refused), (3, Refused)]
    );
    assert_eq!(std::fs::read(outside.join("file")).unwrap(), b"untouched");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);

    // A folder that takes nothing from the machine puts its own back.
    folder.access = FolderAccess::Read;
    folder.connect(1, false).await.unwrap();
    let scan = folder.scan().await;
    assert_eq!(paths(&scan), ["dir", "dir/file", "file"]);
    assert!(scan.entries.iter().all(|entry| entry.current.is_none()));
    folder.send(&[b"data"]).await;
    let refused = folder
        .apply(vec![
            replace("dir", None, Some(directory())),
            replace("dir/file", None, Some(file(b"data"))),
            replace("file", None, Some(file(b"data"))),
        ])
        .await;
    assert_eq!(refused, []);
    assert_eq!(folder.read("dir/file"), b"data");
    assert_eq!(std::fs::read(outside.join("file")).unwrap(), b"untouched");
}

#[cfg(unix)]
#[tokio::test]
async fn what_cannot_be_read_is_not_taken_for_a_removal() {
    use std::os::unix::fs::PermissionsExt;
    assert!(
        !rustix::process::geteuid().is_root(),
        "run this test as another user: root can read everything"
    );
    let mut folder = Fixture::new().await;
    folder.write("dir/file", b"data");
    folder.write("file", b"data");
    folder.take_all().await;
    folder.epoch += 1;
    let set = |path: &str, mode| {
        std::fs::set_permissions(folder.at(path), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set("dir", 0o000);
    set("file", 0o000);
    let scan = folder.scan_as(false, 1000, None).await;
    set("dir", 0o755);
    set("file", 0o644);
    assert_eq!(entries(&scan), []);
    use LeftBehindReason::Unreadable;
    let names: Vec<_> = left(&scan)
        .into_iter()
        .map(|(path, reason, _)| (path, reason))
        .collect();
    assert_eq!(names, [("dir", Unreadable), ("file", Unreadable)]);

    set("", 0o000);
    let scan = folder.scan_as(false, 1000, None).await;
    set("", 0o755);
    assert_eq!(scan.status.condition, FolderCondition::Unavailable);
    assert_eq!(entries(&scan), []);
    assert!(scan.status.message.is_some());
    let scan = folder.scan_as(false, 1000, None).await;
    assert_eq!(scan.status.condition, FolderCondition::Known);
    assert_eq!(entries(&scan), []);
}

#[tokio::test]
async fn a_directory_leaves_with_what_is_known_and_stays_with_the_rest() {
    let mut folder = Fixture::new().await;
    folder.write("dir/known", b"x");
    folder.write("empty/known", b"x");
    folder.take_all().await;
    folder.write("dir/node_modules/a.js", b"x");
    folder.scan().await;
    assert_eq!(
        folder.apply(vec![remove("dir")]).await,
        [(0, NotAppliedReason::Changed)]
    );
    folder.scan().await;
    let refused = folder
        .apply(vec![
            remove("dir/known"),
            remove("dir"),
            remove("empty/known"),
            remove("empty"),
        ])
        .await;
    assert_eq!(refused, []);
    assert!(folder.at("dir/node_modules/a.js").exists());
    assert!(!folder.at("empty").exists());
    // It does not come back because of what stayed in it.
    assert_eq!(entries(&folder.scan().await), []);

    // Nor is that destroyed for a file with its name.
    folder.send(&[b"file"]).await;
    let refused = folder.apply(vec![make("dir", file(b"file"))]).await;
    assert_eq!(refused, [(0, NotAppliedReason::Changed)]);
    let scan = folder.scan().await;
    assert_eq!(entries(&scan), [("dir", None, Some(&directory()))]);
    folder.send(&[b"file"]).await;
    let change = replace("dir", Some(directory()), Some(file(b"file")));
    let refused = folder.apply(vec![change]).await;
    assert_eq!(refused, [(0, NotAppliedReason::Refused)]);
    assert!(folder.at("dir/node_modules/a.js").exists());
}

#[tokio::test]
async fn files_and_directories_take_each_others_place() {
    let mut folder = Fixture::new().await;
    folder.write("a", b"x");
    folder.write("b/c", b"x");
    folder.take_all().await;
    folder.scan().await;
    folder.send(&[b"new"]).await;
    let refused = folder
        .apply(vec![
            make("a", directory()),
            make("a/inner", file(b"new")),
            remove("b/c"),
            make("b", file(b"new")),
        ])
        .await;
    assert_eq!(refused, []);
    assert_eq!(folder.read("a/inner"), b"new");
    assert_eq!(folder.read("b"), b"new");
    assert_eq!(entries(&folder.scan().await), []);
}

#[tokio::test]
async fn the_common_state_is_always_a_tree() {
    let mut folder = Fixture::with(|fixture| fixture.access = FolderAccess::Read).await;
    folder.scan().await;
    folder.send(&[b"file"]).await;
    folder.apply(vec![make("a", file(b"file"))]).await;
    folder.scan().await;
    std::fs::remove_file(folder.at("a")).unwrap();
    std::fs::create_dir(folder.at("a")).unwrap();
    folder.send(&[b"in"]).await;
    assert_eq!(folder.apply(vec![make("a/b", file(b"in"))]).await, []);
    assert_eq!(entries(&folder.scan().await), []);
    std::fs::remove_dir_all(folder.at("a")).unwrap();
    let scan = folder.scan().await;
    assert_eq!(
        entries(&scan),
        [
            ("a", Some(&directory()), None),
            ("a/b", Some(&file(b"in")), None),
        ]
    );
}

#[tokio::test]
async fn a_moved_file_needs_no_content() {
    let mut folder = Fixture::new().await;
    folder.write("from", b"content");
    folder.take_all().await;
    folder.scan().await;
    let missing = folder
        .manager
        .list_missing(ListMissingContentParams {
            folder_id: "f".into(),
            connection: 1,
            digests: vec![digest(b"content"), digest(b"other"), digest(b"")],
        })
        .await
        .unwrap();
    assert_eq!(missing.digests, [digest(b"other")]);
    let refused = folder
        .apply(vec![
            remove("from"),
            make("to", file(b"content")),
            make("else", file(b"other")),
        ])
        .await;
    assert_eq!(refused, [(2, NotAppliedReason::MissingContent)]);
    assert_eq!(folder.read("to"), b"content");
}

#[tokio::test]
async fn large_contents_come_in_parts() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    let content: Vec<u8> = (0..100_000u32).flat_map(u32::to_le_bytes).collect();
    let send = |from: usize, to: usize, digest| {
        folder.manager.write_content(WriteFolderContentParams {
            folder_id: "f".into(),
            connection: 1,
            epoch: 1,
            parts: vec![ContentPart {
                digest,
                size_bytes: content.len() as u64,
                offset: from as u64,
                data: content[from..to].into(),
            }],
        })
    };
    let right = digest(&content);
    send(0, 150_000, right).await.unwrap();
    send(150_000, content.len(), right).await.unwrap();
    let wrong = digest(b"something else");
    send(0, 150_000, wrong).await.unwrap();
    let error = send(150_000, content.len(), wrong).await.unwrap_err();
    assert_eq!(reason(&error), Some(PreconditionReason::DigestMismatch));
    let never_arrived = TreeContent::File {
        size_bytes: content.len() as u64,
        executable: false,
        digest: Some(wrong),
    };
    let refused = folder
        .apply(vec![
            make("right", file(&content)),
            make("wrong", never_arrived),
        ])
        .await;
    assert_eq!(refused, [(1, NotAppliedReason::MissingContent)]);
    assert_eq!(folder.read("right"), content);
}

#[cfg(unix)]
#[tokio::test]
async fn files_keep_being_executable() {
    use std::os::unix::fs::PermissionsExt;
    let mut folder = Fixture::new().await;
    folder.scan().await;
    folder.send(&[b"#!/bin/sh"]).await;
    let script = |executable| TreeContent::File {
        size_bytes: 9,
        executable,
        digest: Some(digest(b"#!/bin/sh")),
    };
    assert_eq!(folder.apply(vec![make("run", script(true))]).await, []);
    let run = folder.at("run");
    let mode = || run.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(), 0o755);
    std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o600)).unwrap();
    let scan = folder.scan().await;
    assert_eq!(
        entries(&scan),
        [("run", Some(&script(true)), Some(&script(false)))]
    );
    let back = replace("run", Some(script(false)), Some(script(true)));
    assert_eq!(folder.apply(vec![back]).await, []);
    assert_eq!(mode(), 0o700);
    assert_eq!(entries(&folder.scan().await), []);
}

/// Some filesystems have one name for both, on any system.
#[tokio::test]
async fn names_that_differ_only_in_case_wait_until_there_is_room() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    folder.send(&[b"one", b"two"]).await;
    let refused = folder
        .apply(vec![make("Read", file(b"one")), make("read", file(b"two"))])
        .await;
    folder.write("PROBE", b"x");
    let ignores_case = folder.at("probe").exists();
    std::fs::remove_file(folder.at("PROBE")).unwrap();
    println!("this filesystem ignores case: {ignores_case}");
    if !ignores_case {
        assert_eq!(refused, []);
        assert_eq!(folder.read("Read"), b"one");
        assert_eq!(folder.read("read"), b"two");
        return;
    }
    assert_eq!(refused, [(1, NotAppliedReason::NotStorable)]);
    assert_eq!(folder.read("Read"), b"one");
    let scan = folder.scan().await;
    assert_eq!(entries(&scan), []);
    assert_eq!(left(&scan), [("read", LeftBehindReason::NotStorable, 1)]);
    let all = folder.scan_as(true, 1000, None).await;
    assert_eq!(
        entries(&all),
        [
            ("Read", Some(&file(b"one")), Some(&file(b"one"))),
            ("read", Some(&file(b"two")), Some(&file(b"two"))),
        ]
    );
    assert_eq!(folder.apply(vec![remove("Read")]).await, []);
    let scan = folder.scan().await;
    if scan.entries.is_empty() && folder.at("read").exists() {
        // A folder shared with a virtual machine goes on finding the other
        // spelling after the file is gone. Then there is no room yet.
        assert_eq!(left(&scan), [("read", LeftBehindReason::NotStorable, 1)]);
        return;
    }
    assert_eq!(entries(&scan), [("read", None, None)]);
    folder.send(&[b"two"]).await;
    assert_eq!(folder.apply(vec![make("read", file(b"two"))]).await, []);
    assert_eq!(folder.read("read"), b"two");
    assert_eq!(entries(&folder.scan().await), []);
}

#[tokio::test]
async fn a_folder_that_only_receives_reports_only_what_it_received() {
    let mut folder = Fixture::with(|fixture| fixture.access = FolderAccess::Read).await;
    folder.scan().await;
    folder.send(&[b"skill"]).await;
    folder.apply(vec![make("skill", file(b"skill"))]).await;
    folder.require(1).await.unwrap();
    folder.write("own/file", b"mine");
    assert_eq!(entries(&folder.scan().await), []);
    folder.require(1).await.unwrap();
    folder.write("skill", b"changed");
    folder.manager.touch();
    let error = folder.require(1).await.unwrap_err();
    assert_eq!(reason(&error), Some(PreconditionReason::FolderNotReady));
    let scan = folder.scan().await;
    assert_eq!(paths(&scan), ["skill"]);
    folder.send(&[b"skill"]).await;
    let back = replace("skill", Some(file(b"changed")), Some(file(b"skill")));
    assert_eq!(folder.apply(vec![back]).await, []);
    folder.require(folder.epoch).await.unwrap();
    assert_eq!(folder.read("own/file"), b"mine");
}

#[tokio::test]
async fn a_file_that_changes_all_the_time_is_reported_less_often() {
    let mut folder = Fixture::new().await;
    folder.write("index", b"");
    folder.take_all().await;
    let mut reported = 0;
    for round in 1..10u8 {
        folder.write("index", &vec![b'x'; round.into()]);
        let scan = folder.scan().await;
        if let Some(entry) = scan.entries.first() {
            reported += 1;
            folder
                .apply(vec![agree("index", entry.current.clone())])
                .await;
        } else {
            assert_eq!(
                left(&scan),
                [("index", LeftBehindReason::ChangesTooOften, 1)]
            );
            folder.apply(vec![]).await;
        }
    }
    assert_eq!(reported, MAX_REPORTS + 1);
}

/// A command relies on it that a changed file has its content back.
#[tokio::test]
async fn a_folder_that_only_receives_reports_every_change_and_wakes_nobody_for_it() {
    let mut folder = Fixture::with(|fixture| fixture.access = FolderAccess::Read).await;
    folder.scan().await;
    folder.send(&[b"theirs"]).await;
    folder.apply(vec![make("index", file(b"theirs"))]).await;
    let mut woken = 0;
    for round in 1..12u8 {
        let before = folder.manager.list().await.folders[0].change_count;
        let mine = vec![b'x'; round.into()];
        folder.write("index", &mine);
        folder.manager.touch();
        let error = folder.require(folder.epoch).await.unwrap_err();
        assert_eq!(reason(&error), Some(PreconditionReason::FolderNotReady));
        let scan = folder.scan().await;
        assert_eq!(paths(&scan), ["index"], "round {round}");
        assert_eq!(left(&scan), []);
        woken += usize::from(scan.status.change_count != before);
        folder.send(&[b"theirs"]).await;
        let back = replace("index", Some(file(&mine)), Some(file(b"theirs")));
        assert_eq!(folder.apply(vec![back]).await, []);
        folder.require(folder.epoch).await.unwrap();
    }
    assert_eq!(woken, MAX_REPORTS + 1);

    // It is told once the minute is over, if the change is still there.
    folder.write("index", b"mine");
    let connected = folder.manager.find("f").unwrap();
    let compare = || folder.manager.compare_since(&connected, Instant::now());
    let count = || lock(&connected.live).status.change_count;
    let before = count();
    compare().await.unwrap();
    assert_eq!(count(), before);
    assert!(lock(&connected.live).due.is_some());
    connected.work.lock().await.reports.clear();
    compare().await.unwrap();
    assert_ne!(count(), before);
}

#[tokio::test]
async fn a_content_that_could_not_be_used_need_not_be_sent_again() {
    let mut folder = Fixture::new().await;
    folder.write("large/node_modules/a.js", b"x");
    folder.write("small/node_modules/a.js", b"x");
    folder.take_all().await;
    let large = vec![7; 300_000];
    let part = |from: usize, to: usize| ContentPart {
        digest: digest(&large),
        size_bytes: large.len() as u64,
        offset: from as u64,
        data: large[from..to].into(),
    };
    folder.scan().await;
    folder.send(&[b"small", b"used"]).await;
    for (from, to) in [(0, 100_000), (100_000, large.len())] {
        folder
            .manager
            .write_content(WriteFolderContentParams {
                folder_id: "f".into(),
                connection: 1,
                epoch: folder.epoch,
                parts: vec![part(from, to)],
            })
            .await
            .unwrap();
    }
    // The first answers make the scan report the directories.
    let changes = |expected: Option<TreeContent>| {
        vec![
            replace("large", expected.clone(), Some(file(&large))),
            replace("small", expected, Some(file(b"small"))),
        ]
    };
    let mut first = changes(None);
    first.push(make("used", file(b"used")));
    use NotAppliedReason::{Changed, Refused};
    assert_eq!(folder.apply(first).await, [(0, Changed), (1, Changed)]);
    std::fs::remove_file(folder.at("used")).unwrap();

    folder.restart();
    folder.scan().await;
    let answer = folder
        .manager
        .list_missing(ListMissingContentParams {
            folder_id: "f".into(),
            connection: 1,
            digests: vec![digest(&large), digest(b"small"), digest(b"used")],
        })
        .await
        .unwrap();
    assert_eq!(answer.digests, [digest(b"used")]);
    let refused = folder.apply(changes(Some(directory()))).await;
    assert_eq!(refused, [(0, Refused), (1, Refused)]);

    std::fs::remove_dir_all(folder.at("large/node_modules")).unwrap();
    std::fs::remove_dir_all(folder.at("small/node_modules")).unwrap();
    folder.scan().await;
    assert_eq!(folder.apply(changes(Some(directory()))).await, []);
    assert_eq!(folder.read("large"), large);
    assert_eq!(folder.read("small"), b"small");
    let connected = folder.manager.find("f").unwrap();
    let work = connected.work.lock().await;
    assert_eq!(work.index.all_received().unwrap(), []);
    let files = std::fs::read_dir(connected.directory.join("received")).unwrap();
    assert_eq!(files.count(), 0);
}

#[tokio::test]
async fn unused_contents_go_after_a_day() {
    let mut folder = Fixture::new().await;
    folder.scan().await;
    folder.send(&[b"unused"]).await;
    let connected = folder.manager.find("f").unwrap();
    let work = connected.work.lock().await;
    let (unused, none) = (HashSet::from([digest(b"unused")]), HashSet::new());
    let keep = |unused, now| {
        work.received
            .keep_unused(&work.index, unused, &HashSet::new(), now)
            .unwrap()
    };
    assert_eq!(keep(&none, 5), []);
    let kept = keep(&unused, 5);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].1.kept_ms, Some(5));
    drop(work);
    let mut work = connected.work.lock().await;
    work.index
        .write(|writer| writer.received(&kept[0].0, kept[0].1))
        .unwrap();
    let day = 24 * 60 * 60 * 1000;
    let keep = |now| {
        work.received
            .keep_unused(&work.index, &unused, &HashSet::new(), now)
            .unwrap()
    };
    assert_eq!(keep(day), kept, "since the first time");
    assert_eq!(keep(day + 5), []);
}

#[tokio::test]
async fn waiting_ends_with_a_change_that_has_settled_and_not_with_our_own() {
    wait_for_a_change(true).await;
}

#[tokio::test]
async fn waiting_works_where_nobody_reports_changes() {
    wait_for_a_change(false).await;
}

async fn wait_for_a_change(watched: bool) {
    let mut folder = Fixture::new().await;
    if !watched {
        let connected = folder.manager.find("f").unwrap();
        connected.work.lock().await.unwatchable = true;
    }
    let scan = folder.scan().await;
    folder.send(&[b"theirs"]).await;
    folder.apply(vec![make("theirs", file(b"theirs"))]).await;
    assert_eq!(folder.manager.list().await.folders[0].watched, watched);
    let context = RequestContext::detached();
    let wait = |wait_ms| {
        folder.manager.wait(
            &context,
            WaitFoldersParams {
                folders: vec![AwaitedFolder {
                    folder_id: "f".into(),
                    connection: 1,
                    change_count: scan.status.change_count,
                }],
                settle_ms: 200,
                wait_ms,
            },
        )
    };
    assert_eq!(wait(4_000).await.unwrap(), WaitFoldersResponse::default());
    let write = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        folder.write("mine", b"mine");
    };
    let began = Instant::now();
    let (changed, ()) = tokio::join!(wait(20_000), write);
    let changed = changed.unwrap();
    assert_eq!(changed.folders.len(), 1);
    assert_ne!(changed.folders[0].change_count, scan.status.change_count);
    assert!(began.elapsed() >= Duration::from_millis(300));
    assert!(began.elapsed() < Duration::from_secs(18));
}

#[tokio::test]
async fn a_folder_that_was_disconnected_is_gone_for_those_who_wait() {
    let folder = Fixture::new().await;
    let context = RequestContext::detached();
    let wait = folder.manager.wait(
        &context,
        WaitFoldersParams {
            folders: vec![AwaitedFolder {
                folder_id: "f".into(),
                connection: 1,
                change_count: folder.manager.list().await.folders[0].change_count,
            }],
            settle_ms: 60_000,
            wait_ms: 20_000,
        },
    );
    let disconnect = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        folder
            .manager
            .disconnect(DisconnectFolderParams {
                folder_id: "f".into(),
                connection: 1,
            })
            .await
            .unwrap();
    };
    let (gone, ()) = tokio::join!(wait, disconnect);
    assert_eq!(gone.unwrap().gone, ["f"]);
    assert!(folder.at("").exists());
}

/// Stops the daemon at every step of an apply, one after the other, and
/// starts it again. The next scan has to tell the truth each time.
#[tokio::test]
async fn the_next_scan_tells_the_truth_wherever_the_daemon_stopped() {
    let mut stops = 0;
    for stop in 0.. {
        let mut folder = Fixture::new().await;
        for path in ["replaced", "removed", "dir/file", "untouched"] {
            folder.write(path, b"old");
        }
        folder.take_all().await;
        folder.scan().await;
        folder.send(&[b"new", b"added"]).await;
        let changes = vec![
            make("added/deep/file", file(b"added")),
            make("replaced", file(b"new")),
            remove("removed"),
            remove("dir/file"),
            make("dir", file(b"new")),
        ];
        let steps = AtomicUsize::new(0);
        let result = folder
            .manager
            .apply_with(folder.params(changes.clone(), true), move |_| {
                if steps.fetch_add(1, Ordering::Relaxed) == stop {
                    Err(ProtocolError::internal("stopped"))
                } else {
                    Ok(())
                }
            })
            .await;
        if result.is_ok() {
            stops = stop;
            break;
        }
        folder.restart();
        folder.epoch += 1;
        let all = folder.scan_as(true, 1000, None).await;
        assert_eq!(all.status.state, None, "stop {stop}");
        assert_eq!(all.status.condition, FolderCondition::Known);
        assert_eq!(folder.staged(), Vec::<String>::new(), "stop {stop}");
        for entry in &all.entries {
            let path = folder.at(entry.path.as_str());
            let there = std::fs::symlink_metadata(&path).ok().map(|found| {
                if found.is_dir() {
                    directory()
                } else {
                    file(&std::fs::read(&path).unwrap())
                }
            });
            assert_eq!(entry.current, there, "stop {stop}: {}", entry.path);
            // The common state is never ahead of the disk.
            if [Some(file(b"new")), Some(file(b"added"))].contains(&entry.common) {
                assert_eq!(entry.common, entry.current, "stop {stop}: {}", entry.path);
            }
        }
        // The same changes again finish it, with the contents that are left.
        let changes = changes
            .into_iter()
            .map(|change| {
                let entry = all.entries.iter().find(|entry| entry.path == change.path);
                let current = entry.and_then(|entry| entry.current.clone());
                replace(change.path.as_str(), current, change.target)
            })
            .collect();
        assert_eq!(folder.apply(changes).await, [], "stop {stop}");
        assert_eq!(folder.read("replaced"), b"new");
        assert_eq!(folder.read("dir"), b"new");
        assert_eq!(folder.read("added/deep/file"), b"added");
        assert!(!folder.at("removed").exists());
        assert_eq!(entries(&folder.scan().await), []);
    }
    assert!(stops > 10, "{stops} steps");
}
