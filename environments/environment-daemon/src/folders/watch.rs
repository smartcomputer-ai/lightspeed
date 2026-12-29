//! Hearing of changes as they happen.
//!
//! It only says that a folder has to be compared, and never what has changed.
//! So a lost event costs time and nothing else, and where a folder cannot be
//! watched, it is compared more often.
//!
//! Linux needs one watch for each directory, and has few of them. Only
//! directories that a comparison walks get one. macOS and Windows watch the
//! whole folder with one, and events from what is left behind are skipped.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};

use notify::{
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode, ModifyKind},
};

use super::compare::is_stage;

/// One watch covers a whole tree here.
const WHOLE_TREE: bool = cfg!(any(target_os = "macos", windows));

pub(super) struct Watch {
    watcher: RecommendedWatcher,
    root: PathBuf,
    /// Relative paths of the directories that have a watch.
    watched: HashSet<String>,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    /// Nobody wants to hear about these, and what is in them.
    skipped: Mutex<HashSet<PathBuf>>,
    /// Removed or renamed: a watch of such a path is gone, also if there is
    /// a new directory.
    lost: Mutex<HashSet<PathBuf>>,
    lost_events: AtomicBool,
    failed: AtomicBool,
}

impl Watch {
    /// `None` where changes are not reported, such as on a network drive.
    pub fn start(root: &Path, heard: impl Fn() + Send + 'static) -> Option<Self> {
        if !reports_changes(root) {
            return None;
        }
        let shared = Arc::new(Shared::default());
        let events = shared.clone();
        let watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
            if events.hears(event) {
                heard();
            }
        })
        .ok()?;
        Some(Self {
            watcher,
            root: root.to_owned(),
            watched: HashSet::new(),
            shared,
        })
    }

    /// Watches the folder and the directories in `walked`, and none in
    /// `skipped`. Answers whether there are new watches: something may have
    /// changed before they began. `None` if not everything can be watched.
    pub fn cover(&mut self, walked: &[String], skipped: HashSet<String>) -> Option<bool> {
        if self.shared.failed.load(Ordering::Relaxed) {
            return None;
        }
        *lock(&self.shared.skipped) = skipped.iter().map(|path| self.root.join(path)).collect();
        if WHOLE_TREE {
            if !self.watched.insert(String::new()) {
                return Some(false);
            }
            self.watcher
                .watch(&self.root, RecursiveMode::Recursive)
                .ok()?;
            return Some(true);
        }
        let mut lost = std::mem::take(&mut *lock(&self.shared.lost));
        if self.shared.lost_events.swap(false, Ordering::Relaxed) {
            lost.extend(self.watched.iter().map(|path| self.root.join(path)));
        }
        let wanted: HashSet<&str> = walked
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(""))
            .collect();
        let gone: Vec<String> = self
            .watched
            .iter()
            .filter(|path| !wanted.contains(path.as_str()) || lost.contains(&self.root.join(path)))
            .cloned()
            .collect();
        for path in gone {
            let _ = self.watcher.unwatch(&self.root.join(&path));
            self.watched.remove(&path);
        }
        let mut added = false;
        for path in wanted {
            if self.watched.contains(path) {
                continue;
            }
            match self
                .watcher
                .watch(&self.root.join(path), RecursiveMode::NonRecursive)
            {
                Ok(()) => {
                    self.watched.insert(path.to_owned());
                }
                // Removed meanwhile, which its own directory reports.
                Err(error) if is_missing(&error) => {}
                Err(_) => return None,
            }
            added = true;
        }
        Some(added)
    }
}

impl Shared {
    fn hears(&self, event: notify::Result<Event>) -> bool {
        let Ok(event) = event else {
            self.failed.store(true, Ordering::Relaxed);
            return true;
        };
        if event.need_rescan() {
            self.lost_events.store(true, Ordering::Relaxed);
            return true;
        }
        match event.kind {
            EventKind::Access(AccessKind::Close(AccessMode::Write)) => {}
            // Comparisons read files themselves.
            EventKind::Access(_) => return false,
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)) if !WHOLE_TREE => {
                lock(&self.lost).extend(event.paths.iter().cloned());
            }
            _ => {}
        }
        if event.paths.is_empty() {
            return true;
        }
        let skipped = lock(&self.skipped);
        event.paths.iter().any(|path| {
            let own = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_stage);
            !own && (skipped.is_empty() || !path.ancestors().any(|around| skipped.contains(around)))
        })
    }
}

fn is_missing(error: &notify::Error) -> bool {
    match &error.kind {
        notify::ErrorKind::PathNotFound => true,
        notify::ErrorKind::Io(error) => {
            matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            )
        }
        _ => false,
    }
}

/// Whether the system hears of every change there. A network drive does not
/// say what others change on it.
#[cfg(target_os = "linux")]
fn reports_changes(root: &Path) -> bool {
    // Filesystems whose files another machine or program can change.
    const REMOTE: [u32; 9] = [
        0x6969,      // NFS
        0x517b,      // SMB
        0xff53_4d42, // CIFS
        0xfe53_4d42, // SMB 2
        0x6573_5546, // FUSE, virtiofs
        0x0102_1997, // 9p
        0x00c3_6400, // Ceph
        0x7461_636f, // OCFS2
        0x786f_4256, // VirtualBox
    ];
    rustix::fs::statfs(root).is_ok_and(|stat| !REMOTE.contains(&(stat.f_type as u32)))
}

#[cfg(target_os = "macos")]
fn reports_changes(root: &Path) -> bool {
    rustix::fs::statfs(root).is_ok_and(|stat| stat.f_flags & libc::MNT_LOCAL as u32 != 0)
}

/// Folders are on local drives only.
#[cfg(windows)]
fn reports_changes(_: &Path) -> bool {
    true
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn reports_changes(_: &Path) -> bool {
    false
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}
