//! Files that `fs/writeFile` gets in parts, until they are complete.
//!
//! Each has a file of its own below the state directory, where the parts are appended and
//! hashed. Nothing appears next to the target before all of it is here. A complete one
//! stays until it was written to its target, so nobody has to send it again if that fails.
//!
//! A daemon that starts begins with an empty directory: nobody knows the state of a hash
//! any more, so whoever sent the parts begins again. It also removes the copies that an
//! earlier daemon left next to their targets, because it was stopped in between.

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{self, Read as _, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use environment_protocol::{
    data::fs::{FilePart, FileVersion},
    error::{PreconditionReason, ProtocolError},
    paths::{ContentDigest, EnvironmentPath},
};
use sha2::{Digest as _, Sha256};

use super::{Confinement, Lookup, io_error, is_write_stage};

/// Parts that nobody continued for so long are dropped.
const IDLE: Duration = Duration::from_secs(60 * 60);
pub(super) const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// What is copied until somebody looks whether it is still wanted.
const COPY_BYTES: u64 = 64 * 1024 * 1024;
const NOTE_EXTENSION: &str = "stage";
/// Files at the same time. One more drops the one that waits longest.
const MAX_UPLOADS: usize = 64;

pub(super) struct Uploads {
    directory: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    uploads: HashMap<(EnvironmentPath, ContentDigest), Entry>,
    next: u64,
    sweeping: bool,
}

struct Entry {
    upload: Arc<Mutex<Upload>>,
    touched: Instant,
}

/// One file. It is deleted from the state directory when this is dropped.
pub(super) struct Upload {
    file: File,
    path: PathBuf,
    hash: Sha256,
    received: u64,
    size: u64,
    /// All of it is here, and has the right digest.
    complete: bool,
    /// The version of the target, once it was written.
    pub published: Option<FileVersion>,
}

/// Says where a copy is that has not taken the place of its target yet.
pub(super) struct StageNote(PathBuf);

impl Drop for StageNote {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(super) enum Progress {
    /// So much is here. The next part begins there.
    Received(u64),
    /// Everything is here and has the right digest. It stays until [`Uploads::forget`].
    Complete(Arc<Mutex<Upload>>),
}

impl Uploads {
    pub fn open(confinement: &Confinement) -> Result<Self, ProtocolError> {
        let directory = confinement.state_dir().join("uploads");
        let failed = |error| io_error(error, directory.display());
        remove_stages(confinement, &directory);
        match std::fs::remove_dir_all(&directory) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(failed(error)),
            _ => {}
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(super::os::PRIVATE_DIRECTORY_MODE)
                .create(&directory)
                .map_err(failed)?;
        }
        #[cfg(windows)]
        crate::windows_security::prepare_private_directory(&directory).map_err(failed)?;
        Ok(Self {
            directory,
            state: Mutex::default(),
        })
    }

    /// Takes a part of the file for `path`.
    pub fn add(
        &self,
        path: &EnvironmentPath,
        part: &FilePart,
        data: &[u8],
    ) -> Result<Progress, ProtocolError> {
        let end = part.offset.checked_add(data.len() as u64);
        if end.is_none_or(|end| end > part.size_bytes) {
            return Err(ProtocolError::invalid_field(
                "part",
                "the part ends after sizeBytes",
            ));
        }
        let key = (path.clone(), part.digest);
        let Some(shared) = self.find_or_begin(&key, part)? else {
            return Ok(Progress::Received(0));
        };
        let mut upload = lock(&shared);
        if upload.size != part.size_bytes {
            return Err(ProtocolError::invalid_field(
                "part",
                format!("{} had {} bytes before", part.digest, upload.size),
            ));
        }
        if upload.complete {
            drop(upload);
            return Ok(Progress::Complete(shared));
        }
        if part.offset > upload.received {
            return Ok(Progress::Received(upload.received));
        }
        let known = (upload.received - part.offset).min(data.len() as u64) as usize;
        if let Err(error) = upload.append(&data[known..]) {
            // How much of it was written is unknown.
            self.forget(path, &part.digest, &shared);
            return Err(io_error(error, path));
        }
        if upload.received < upload.size {
            return Ok(Progress::Received(upload.received));
        }
        let actual = ContentDigest::from_sha256(upload.hash.clone().finalize().into());
        if actual != part.digest {
            self.forget(path, &part.digest, &shared);
            return Err(ProtocolError::failed_precondition(
                PreconditionReason::DigestMismatch,
                format!("the parts of {path} have the digest {actual}"),
            ));
        }
        upload.complete = true;
        drop(upload);
        Ok(Progress::Complete(shared))
    }

    /// `None` if the beginning of the file is missing.
    fn find_or_begin(
        &self,
        key: &(EnvironmentPath, ContentDigest),
        part: &FilePart,
    ) -> Result<Option<Arc<Mutex<Upload>>>, ProtocolError> {
        let _oldest;
        let mut state = lock(&self.state);
        if let Some(entry) = state.uploads.get_mut(key) {
            entry.touched = Instant::now();
            return Ok(Some(entry.upload.clone()));
        }
        if part.offset > 0 {
            return Ok(None);
        }
        if state.uploads.len() >= MAX_UPLOADS {
            let oldest = state.uploads.iter().min_by_key(|(_, entry)| entry.touched);
            let oldest = oldest.map(|(key, _)| key.clone());
            // Its file is deleted after the lock is free again.
            _oldest = state.uploads.remove(&oldest.expect("there are some"));
        }
        let file = self.directory.join(state.next.to_string());
        state.next += 1;
        let upload = Upload::create(file, part.size_bytes)
            .map_err(|error| io_error(error, "the directory for incomplete files"))?;
        let upload = Arc::new(Mutex::new(upload));
        state.uploads.insert(
            key.clone(),
            Entry {
                upload: upload.clone(),
                touched: Instant::now(),
            },
        );
        Ok(Some(upload))
    }

    /// Unless another one has begun under the same name.
    pub fn forget(
        &self,
        path: &EnvironmentPath,
        digest: &ContentDigest,
        upload: &Arc<Mutex<Upload>>,
    ) {
        let key = (path.clone(), *digest);
        let mut state = lock(&self.state);
        if let Some(entry) = state.uploads.get(&key)
            && Arc::ptr_eq(&entry.upload, upload)
        {
            state.uploads.remove(&key);
        }
    }

    /// Notes a copy before it is made, until the answer is dropped.
    pub fn note_stage(&self, stage: &EnvironmentPath) -> io::Result<StageNote> {
        let number = {
            let mut state = lock(&self.state);
            state.next += 1;
            state.next - 1
        };
        let note = self.directory.join(format!("{number}.{NOTE_EXTENSION}"));
        let mut file = File::create_new(&note)?;
        let note = StageNote(note);
        file.write_all(stage.as_str().as_bytes())?;
        file.sync_all()?;
        Ok(note)
    }

    /// True if there is something to sweep and nobody does it. The caller then does,
    /// until [`Self::sweep`] says that nothing is left.
    pub fn needs_sweeper(&self) -> bool {
        let mut state = lock(&self.state);
        let needed = !state.uploads.is_empty() && !state.sweeping;
        state.sweeping |= needed;
        needed
    }

    /// Drops what nobody continues. False once nothing is left.
    pub fn sweep(&self) -> bool {
        let mut state = lock(&self.state);
        let is_idle = |entry: &Entry| entry.touched.elapsed() >= IDLE;
        let idle: Vec<Entry> = state
            .uploads
            .extract_if(|_, entry| is_idle(entry))
            .map(|(_, entry)| entry)
            .collect();
        state.sweeping = !state.uploads.is_empty();
        let sweeping = state.sweeping;
        // Their files are deleted after the lock is free again.
        drop(state);
        drop(idle);
        sweeping
    }
}

impl Upload {
    fn create(path: PathBuf, size: u64) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok(Self {
            file,
            path,
            hash: Sha256::new(),
            received: 0,
            size,
            complete: false,
            published: None,
        })
    }

    fn append(&mut self, data: &[u8]) -> io::Result<()> {
        self.file.write_all(data)?;
        self.hash.update(data);
        self.received += data.len() as u64;
        Ok(())
    }

    pub fn copy_to(
        &mut self,
        target: &mut File,
        is_cancelled: impl Fn() -> bool,
    ) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        let mut copied = 0;
        while copied < self.size {
            if is_cancelled() {
                return Err(io::Error::other("cancelled"));
            }
            let count = io::copy(&mut (&self.file).take(COPY_BYTES), target)?;
            if count == 0 {
                return Err(io::Error::other("the received file is not complete"));
            }
            copied += count;
        }
        Ok(())
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Removes what an earlier daemon has noted in `directory`.
fn remove_stages(confinement: &Confinement, directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for note in entries.flatten().map(|entry| entry.path()) {
        if note.extension().is_none_or(|part| part != NOTE_EXTENSION) {
            continue;
        }
        let stage = std::fs::read_to_string(&note)
            .ok()
            .and_then(|path| EnvironmentPath::new(path).ok());
        let lookup = Lookup {
            no_symlinks: true,
            ..Lookup::NO_FOLLOW
        };
        let found = stage.and_then(|path| confinement.lookup(&path, lookup).ok());
        if let Some(found) = found
            && found.stat.is_some_and(|stat| stat.is_file())
            && found.name.to_str().is_some_and(is_write_stage)
            && let Err(error) = found.parent.unlink(&found.name)
        {
            eprintln!("lightspeed-envd: could not remove an incomplete copy: {error}");
        }
    }
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(content: &[u8], offset: usize) -> FilePart {
        FilePart {
            digest: ContentDigest::from_sha256(Sha256::digest(content).into()),
            size_bytes: content.len() as u64,
            offset: offset as u64,
        }
    }

    fn path(name: &str) -> EnvironmentPath {
        EnvironmentPath::new(format!("/{name}")).unwrap()
    }

    fn received(progress: Result<Progress, ProtocolError>) -> u64 {
        match progress.unwrap() {
            Progress::Received(bytes) => bytes,
            Progress::Complete(_) => panic!("complete too early"),
        }
    }

    fn open(root: &Path) -> Uploads {
        let state = root.join("state");
        Uploads::open(&Confinement::new(root.to_owned(), state).unwrap()).unwrap()
    }

    fn files(root: &Path) -> usize {
        std::fs::read_dir(root.join("state/uploads"))
            .unwrap()
            .count()
    }

    #[test]
    fn parts_can_be_repeated_and_say_where_to_go_on() {
        let state = tempfile::tempdir().unwrap();
        let uploads = open(state.path());
        let (content, at) = (b"0123456789", path("file"));
        let add = |offset: usize, end: usize| {
            uploads.add(&at, &part(content, offset), &content[offset..end])
        };
        assert_eq!(received(add(4, 8)), 0, "the beginning is missing");
        assert_eq!(received(add(0, 4)), 4);
        assert_eq!(received(add(6, 10)), 4, "there is a gap");
        assert_eq!(received(add(0, 4)), 4, "nothing new");
        assert_eq!(received(add(2, 7)), 7, "some of it is new");
        let Progress::Complete(upload) = add(7, 10).unwrap() else {
            panic!("everything is here");
        };
        let copy = state.path().join("copy");
        let mut target = File::create(&copy).unwrap();
        assert!(lock(&upload).copy_to(&mut target, || true).is_err());
        lock(&upload).copy_to(&mut target, || false).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), content);
        assert!(
            matches!(add(0, 4).unwrap(), Progress::Complete(again) if Arc::ptr_eq(&again, &upload))
        );
        uploads.forget(&at, &part(content, 0).digest, &upload);
        drop(upload);
        assert_eq!(files(state.path()), 0);
    }

    #[test]
    fn wrong_content_is_refused_and_forgotten() {
        let state = tempfile::tempdir().unwrap();
        let uploads = open(state.path());
        let expected = part(b"right", 0);
        let error = uploads.add(&path("file"), &expected, b"wrong").err();
        assert!(error.is_some());
        let too_long = uploads.add(&path("file"), &expected, b"longer");
        assert!(too_long.is_err());
        assert_eq!(files(state.path()), 0);
    }

    #[test]
    fn the_longest_waiting_file_makes_room_and_a_restart_forgets_all() {
        let state = tempfile::tempdir().unwrap();
        let uploads = open(state.path());
        let begin = |name: &str| received(uploads.add(&path(name), &part(b"ab", 0), b"a"));
        for number in 0..=MAX_UPLOADS {
            assert_eq!(begin(&number.to_string()), 1);
        }
        assert_eq!(files(state.path()), MAX_UPLOADS);
        let first = uploads.add(&path("0"), &part(b"ab", 1), b"b");
        assert_eq!(received(first), 0);
        assert!(uploads.needs_sweeper());
        assert!(!uploads.needs_sweeper(), "somebody does it already");
        assert!(uploads.sweep(), "none of them is old");
        std::mem::forget(uploads);
        let uploads = open(state.path());
        assert_eq!(files(state.path()), 0);
        assert!(!uploads.needs_sweeper());
    }
}
