//! How long a large folder takes: 50,000 files of 3 KB in 1,000 directories.
//!
//! ```bash
//! cargo test --release -p environment-daemon --test folders_speed -- --ignored --nocapture
//! ```

use std::{
    alloc::{GlobalAlloc, Layout, System},
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

use environment_client::{ConnectOptions, DataClient};
use environment_daemon::{DaemonRuntime, config::DaemonConfig, server};
use environment_protocol::{
    data::{
        folder::{
            ApplyFolderChangesParams, ConnectFolderParams, ContentPart, ExpectedEntry,
            FolderAccess, FolderChange, FolderEntry, FolderLimits, FolderPath,
            ListMissingContentParams, ReadFolderContentParams, ScanFolderParams, WantedContent,
            WriteFolderContentParams,
        },
        fs::TreeContent,
    },
    handshake::ImplementationInfo,
    paths::TreePath,
};

const DIRECTORIES: usize = 1_000;
const FILES: usize = 50;
const PER_MESSAGE: usize = 10_000;
const BYTES_PER_MESSAGE: u64 = 8 * 1024 * 1024;

struct Machine {
    _temp: tempfile::TempDir,
    runtime: DaemonRuntime,
    client: DataClient,
    epoch: u64,
}

async fn machine() -> Machine {
    let temp = tempfile::tempdir().expect("temp");
    let base = temp.path().canonicalize().expect("canonical");
    #[cfg(windows)]
    let base = std::path::PathBuf::from(base.to_str().expect("UTF-8").trim_start_matches(r"\\?\"));
    std::fs::create_dir(base.join("root")).expect("root");
    let runtime = DaemonRuntime::new(DaemonConfig {
        listen: None,
        cwd: base.join("root"),
        fs_root: base.join("root"),
        state_dir: base.join("state"),
        read_only_fs: false,
        registration: None,
        scrubbed_env: Vec::new(),
    })
    .expect("runtime");
    let (client_io, server_io) = tokio::io::duplex(1 << 20);
    tokio::spawn(server::serve_stream(runtime.clone(), server_io));
    let options = ConnectOptions::new(ImplementationInfo::new("speed").expect("name"));
    let (client, _) = DataClient::connect_initialized_over(client_io, options)
        .await
        .expect("initialized");
    client
        .connect_folder(&ConnectFolderParams {
            folder_id: "f".into(),
            connection: 1,
            path: FolderPath::Relative {
                path: TreePath::new("folder").expect("path"),
            },
            adopt: false,
            access: FolderAccess::Edit,
            patterns: Vec::new(),
            limits: FolderLimits {
                max_entries: 100_000,
                max_new_files: 100_000,
                max_new_bytes: 1 << 40,
                max_file_bytes: 1 << 30,
            },
        })
        .await
        .expect("connected");
    Machine {
        _temp: temp,
        runtime,
        client,
        epoch: 0,
    }
}

impl Machine {
    fn folder(&self) -> std::path::PathBuf {
        self.runtime.config().cwd.join("folder")
    }

    async fn scan(&mut self) -> Vec<FolderEntry> {
        self.epoch += 1;
        let mut params = ScanFolderParams {
            folder_id: "f".into(),
            connection: 1,
            epoch: self.epoch,
            all: false,
            complete: false,
            cursor: None,
            limit: PER_MESSAGE as u32,
        };
        let mut entries = Vec::new();
        loop {
            let page = self.client.scan_folder(&params).await.expect("scan");
            entries.extend(page.entries);
            params.cursor = page.next_cursor;
            if params.cursor.is_none() {
                return entries;
            }
        }
    }

    async fn apply(&self, changes: Vec<FolderChange>) {
        let mut pages = changes.chunks(PER_MESSAGE).peekable();
        while let Some(page) = pages.next() {
            let answer = self
                .client
                .apply_folder_changes(&ApplyFolderChangesParams {
                    folder_id: "f".into(),
                    connection: 1,
                    epoch: self.epoch,
                    changes: page.to_vec(),
                    finish: pages.peek().is_none().then_some(self.epoch),
                })
                .await
                .expect("apply");
            assert_eq!(answer.not_applied, []);
        }
    }
}

fn fill(folder: &Path) {
    for directory in 0..DIRECTORIES {
        let path = folder.join(format!("directory-{directory}"));
        std::fs::create_dir(&path).expect("directory");
        for file in 0..FILES {
            let mut data = format!("{directory}/{file}\n").into_bytes();
            data.resize(3_000, b'x');
            std::fs::write(path.join(format!("file-{file}.md")), data).expect("file");
        }
    }
}

/// Counts what is allocated: a system says more, because memory that was freed
/// is not always given back at once.
struct Counting;

static HELD: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes to the system's allocator as it is.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let held = HELD.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        MOST.fetch_max(held, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Both sides and the test's own data are in one process, so the difference
/// between the two numbers is what the step needed meanwhile.
fn say(what: &str, began: Instant) {
    let megabytes = |bytes: usize| bytes / (1024 * 1024);
    let held = HELD.load(Ordering::Relaxed);
    let most = MOST.swap(held, Ordering::Relaxed);
    println!(
        "{what:<44} {:>8.3} s   {:>4} MB, at most {:>4} MB",
        began.elapsed().as_secs_f64(),
        megabytes(held),
        megabytes(most),
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement; needs --release"]
async fn a_folder_of_fifty_thousand_files() {
    let mut from = machine().await;
    let began = Instant::now();
    assert!(from.scan().await.is_empty());
    say("scan, empty", began);
    fill(&from.folder());

    let began = Instant::now();
    let entries = from.scan().await;
    say("first scan: read everything", began);
    assert_eq!(entries.len(), DIRECTORIES * (FILES + 1));

    let files: Vec<WantedContent> = entries
        .iter()
        .filter_map(|entry| match entry.current.as_ref()? {
            TreeContent::File { digest, .. } => Some(WantedContent {
                path: entry.path.clone(),
                digest: (*digest)?,
                offset: 0,
            }),
            TreeContent::Directory {} => None,
        })
        .collect();
    let began = Instant::now();
    let mut contents = Vec::new();
    while contents.len() < files.len() {
        let rest = &files[contents.len()..];
        let answer = from
            .client
            .read_folder_content(&ReadFolderContentParams {
                folder_id: "f".into(),
                connection: 1,
                files: rest[..rest.len().min(PER_MESSAGE)].to_vec(),
                max_bytes: BYTES_PER_MESSAGE,
            })
            .await
            .expect("contents");
        contents.extend(answer.contents);
    }
    // The last one of a message can be cut; the measurement can do without.
    say("read all contents", began);

    let agree = |entry: &FolderEntry| FolderChange {
        path: entry.path.clone(),
        expected: ExpectedEntry::Entry {
            content: entry.current.clone().expect("current"),
        },
        target: entry.current.clone(),
    };
    let began = Instant::now();
    from.apply(entries.iter().map(agree).collect()).await;
    say("store the common state", began);

    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    for _ in 0..3 {
        let began = Instant::now();
        assert!(from.scan().await.is_empty());
        say("scan without a change", began);
    }
    let began = Instant::now();
    for _ in 0..30 {
        assert!(from.scan().await.is_empty());
    }
    say("30 more, which must not need more memory", began);
    std::fs::write(from.folder().join("directory-7/file-7.md"), "changed").expect("write");
    let began = Instant::now();
    assert_eq!(from.scan().await.len(), 1);
    say("scan with one change", began);

    let mut to = machine().await;
    to.scan().await;
    let began = Instant::now();
    let digests: Vec<_> = files.iter().map(|file| file.digest).collect();
    for page in digests.chunks(PER_MESSAGE) {
        let missing = to
            .client
            .list_missing_folder_content(&ListMissingContentParams {
                folder_id: "f".into(),
                connection: 1,
                digests: page.to_vec(),
            })
            .await
            .expect("missing");
        assert_eq!(missing.digests.len(), page.len());
    }
    let mut parts = Vec::new();
    for (index, wanted) in files.iter().enumerate() {
        let path = from.folder().join(wanted.path.as_str());
        // It was changed above.
        let data = if wanted.path.as_str() == "directory-7/file-7.md" {
            let mut data = b"7/7\n".to_vec();
            data.resize(3_000, b'x');
            data
        } else {
            std::fs::read(path).expect("file")
        };
        parts.push(ContentPart {
            digest: wanted.digest,
            size_bytes: data.len() as u64,
            offset: 0,
            data: data.into(),
        });
        if parts.len() == 2_500 || index + 1 == files.len() {
            to.client
                .write_folder_content(&WriteFolderContentParams {
                    folder_id: "f".into(),
                    connection: 1,
                    epoch: to.epoch,
                    parts: std::mem::take(&mut parts),
                })
                .await
                .expect("sent");
        }
    }
    say("send all contents", began);
    let began = Instant::now();
    let changes = entries.iter().map(|entry| FolderChange {
        path: entry.path.clone(),
        expected: ExpectedEntry::Absent {},
        target: entry.current.clone(),
    });
    to.apply(changes.collect()).await;
    say("apply everything", began);
    let began = Instant::now();
    assert!(to.scan().await.is_empty());
    say("scan right after it", began);
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    let began = Instant::now();
    assert!(to.scan().await.is_empty());
    say("scan without a change", began);
    let began = Instant::now();
    std::fs::remove_dir_all(to.folder().join("directory-1")).expect("remove");
    assert_eq!(to.scan().await.len(), FILES + 1);
    say("scan with a directory removed", began);
}
