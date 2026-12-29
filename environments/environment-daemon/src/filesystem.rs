//! envd's filesystem: the `fs/*` handlers.
//!
//! Every path goes through one [`Confinement`]: resolved beneath the root's
//! directory descriptor, following a symlink only while its target stays
//! inside the root, and never addressing the daemon state directory, a
//! kernel filesystem or the registration key ([`Protected`]). Every
//! later operation names the resolved entry by its parent descriptor and
//! name, so nothing follows a link swapped in after resolution. Handlers do
//! their I/O on blocking threads; walks poll the request's cancellation
//! token between entries.

mod confinement;
#[cfg(unix)]
#[path = "filesystem/os_unix.rs"]
mod os;
#[cfg(windows)]
#[path = "filesystem/os_windows.rs"]
mod os;
mod protected;
mod scan;
mod search;
mod uploads;
mod walk;
#[cfg(all(test, windows))]
#[path = "filesystem/windows_tests.rs"]
mod windows_tests;

use std::{
    ffi::OsString,
    fmt::Display,
    io::{self, Read as _, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

pub use confinement::Confinement;
#[cfg(windows)]
pub(crate) use confinement::PinnedDirectory;
pub(crate) use confinement::{Lookup, Resolved};
use environment_protocol::{
    data::{
        fs::{
            CreateDirectoryParams, CreateDirectoryResponse, DirectoryEntry, FileKind, FileMetadata,
            FileVersion, GetMetadataParams, GetMetadataResponse, GlobFilesParams,
            GlobFilesResponse, ReadDirectoryParams, ReadDirectoryResponse, ReadFileParams,
            ReadFileResponse, RemoveParams, RemoveResponse, RenameParams, RenameResponse,
            SearchTextParams, SearchTextResponse, WriteCondition, WriteFileParams,
            WriteFileResponse,
        },
        handshake::FilesystemLimits,
        scan::{ScanParams, ScanResponse},
    },
    error::{Capability, PermissionReason, PreconditionReason, ProtocolError},
    ids::DirectoryCursor,
    paths::{ContentDigest, EntryName, EnvironmentPath},
};
pub(crate) use os::{
    DEFAULT_DIRECTORY_MODE, DEFAULT_FILE_MODE, Directory, EntryStat, PRIVATE_FILE_MODE, RenameMode,
    flush_file, is_not_directory, read_up_to, set_mode, utf8_name, with_execute_bits,
};
pub use protected::Protected;
pub(crate) use protected::ProtectedFiles;
#[cfg(unix)]
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uploads::{Progress, Uploads};

use crate::dispatch::RequestContext;

/// Prefix of `fs/writeFile` staging files next to their target.
const WRITE_STAGE_PREFIX: &str = ".lightspeed-write-";
/// What is read at a time to hash a file.
const HASH_BUFFER_BYTES: usize = 256 * 1024;
/// How often a file is hashed that changes meanwhile.
const HASH_ATTEMPTS: usize = 2;

/// What the filesystem handlers need from the daemon.
pub struct FilesystemConfig {
    /// The root and state directory. Files that arrive in parts wait under
    /// `<state_dir>/uploads`.
    pub confinement: Arc<Confinement>,
    /// Canonical working directory, inside the root.
    pub cwd: PathBuf,
    pub writable: bool,
    pub limits: FilesystemLimits,
}

/// The `fs/*` handlers. Cheap to clone.
#[derive(Clone)]
pub struct LocalFileSystem {
    inner: Arc<Inner>,
}

struct Inner {
    confinement: Arc<Confinement>,
    cwd: PathBuf,
    writable: bool,
    limits: FilesystemLimits,
    uploads: Uploads,
}

impl LocalFileSystem {
    pub fn new(config: FilesystemConfig) -> Result<Self, ProtocolError> {
        let uploads = Uploads::open(&config.confinement)?;
        Ok(Self {
            inner: Arc::new(Inner {
                confinement: config.confinement,
                cwd: config.cwd,
                writable: config.writable,
                limits: config.limits,
                uploads,
            }),
        })
    }

    pub fn confinement(&self) -> &Arc<Confinement> {
        &self.inner.confinement
    }

    pub fn cwd(&self) -> &Path {
        &self.inner.cwd
    }

    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Inner) -> Result<T, ProtocolError> + Send + 'static,
    ) -> Result<T, ProtocolError> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || work(&inner))
            .await
            .map_err(|error| ProtocolError::internal(format!("filesystem worker: {error}")))?
    }

    pub async fn read_file(
        &self,
        _: &RequestContext,
        params: ReadFileParams,
    ) -> Result<ReadFileResponse, ProtocolError> {
        self.blocking(move |inner| inner.read_file(params)).await
    }

    pub async fn write_file(
        &self,
        context: &RequestContext,
        params: WriteFileParams,
    ) -> Result<WriteFileResponse, ProtocolError> {
        let cancel = context.cancel.clone();
        let response = self
            .blocking(move |inner| inner.write_file(params, &cancel))
            .await?;
        if response.received_bytes.is_some() && self.inner.uploads.needs_sweeper() {
            tokio::spawn(sweep_uploads(Arc::downgrade(&self.inner)));
        }
        Ok(response)
    }

    pub async fn create_directory(
        &self,
        _: &RequestContext,
        params: CreateDirectoryParams,
    ) -> Result<CreateDirectoryResponse, ProtocolError> {
        self.blocking(move |inner| inner.create_directory(params))
            .await
    }

    pub async fn get_metadata(
        &self,
        context: &RequestContext,
        params: GetMetadataParams,
    ) -> Result<GetMetadataResponse, ProtocolError> {
        let cancel = context.cancel.clone();
        self.blocking(move |inner| inner.get_metadata(params, &cancel))
            .await
    }

    pub async fn read_directory(
        &self,
        _: &RequestContext,
        params: ReadDirectoryParams,
    ) -> Result<ReadDirectoryResponse, ProtocolError> {
        self.blocking(move |inner| inner.read_directory(params))
            .await
    }

    pub async fn remove(
        &self,
        _: &RequestContext,
        params: RemoveParams,
    ) -> Result<RemoveResponse, ProtocolError> {
        self.blocking(move |inner| inner.remove(params)).await
    }

    pub async fn rename(
        &self,
        _: &RequestContext,
        params: RenameParams,
    ) -> Result<RenameResponse, ProtocolError> {
        self.blocking(move |inner| inner.rename(params)).await
    }

    /// Bounded recursive regex search with the ripgrep engine crates.
    pub async fn search_text(
        &self,
        context: &RequestContext,
        params: SearchTextParams,
    ) -> Result<SearchTextResponse, ProtocolError> {
        search::check_search(&params, &self.inner.limits.search)?;
        let cancel = context.cancel.clone();
        self.blocking(move |inner| search::search_text(&inner.confinement, params, &cancel))
            .await
    }

    /// Bounded recursive enumeration of entries matching `filter.include`.
    pub async fn glob_files(
        &self,
        context: &RequestContext,
        params: GlobFilesParams,
    ) -> Result<GlobFilesResponse, ProtocolError> {
        search::check_glob(&params, &self.inner.limits.glob)?;
        let cancel = context.cancel.clone();
        self.blocking(move |inner| search::glob_files(&inner.confinement, params, &cancel))
            .await
    }

    pub async fn scan(
        &self,
        context: &RequestContext,
        params: ScanParams,
    ) -> Result<ScanResponse, ProtocolError> {
        scan::check_scan(&params, &self.inner.limits.scan)?;
        let cancel = context.cancel.clone();
        self.blocking(move |inner| scan::scan(&inner.confinement, params, &cancel))
            .await
    }
}

/// Drops incomplete files that nobody continues, as long as there are any.
async fn sweep_uploads(inner: Weak<Inner>) {
    loop {
        tokio::time::sleep(uploads::SWEEP_INTERVAL).await;
        let Some(inner) = inner.upgrade() else {
            return;
        };
        // Deleting large files can take a while.
        let sweep = tokio::task::spawn_blocking(move || inner.uploads.sweep());
        if !sweep.await.unwrap_or(false) {
            return;
        }
    }
}

/// Reads all of an open file. `None` if it changed meanwhile, or is no regular file.
pub(crate) fn hash_file(
    file: &mut std::fs::File,
    buffer: &mut [u8],
    is_cancelled: impl Fn() -> bool,
) -> io::Result<Option<(EntryStat, ContentDigest)>> {
    let before = EntryStat::of_file(file)?;
    if !before.is_file() {
        return Ok(None);
    }
    let mut hash = Sha256::new();
    let mut length = 0;
    loop {
        if is_cancelled() {
            return Err(io::Error::other("cancelled"));
        }
        match file.read(buffer) {
            Ok(0) => break,
            Ok(count) => {
                hash.update(&buffer[..count]);
                length += count as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let after = EntryStat::of_file(file)?;
    if length != before.size || !after.unchanged(&before) {
        return Ok(None);
    }
    let digest = ContentDigest::from_sha256(hash.finalize().into());
    Ok(Some((before, digest)))
}

/// A file that waits next to its target to be renamed. It is removed if that does not
/// happen.
struct Stage<'a> {
    parent: &'a Directory,
    name: OsString,
    path: &'a EnvironmentPath,
    file: std::fs::File,
    /// What a new file in this directory gets.
    #[cfg(windows)]
    inherited: crate::windows_security::FilePermissions,
    is_published: bool,
}

impl<'a> Stage<'a> {
    fn new_name() -> OsString {
        format!("{WRITE_STAGE_PREFIX}{:032x}", rand::random::<u128>()).into()
    }

    fn create(parent: &'a Directory, path: &'a EnvironmentPath) -> Result<Self, ProtocolError> {
        Self::create_as(parent, Self::new_name(), path)
    }

    fn create_as(
        parent: &'a Directory,
        name: OsString,
        path: &'a EnvironmentPath,
    ) -> Result<Self, ProtocolError> {
        let io = |error| io_error(error, path);
        let file = parent
            .create_file(&name, os::PRIVATE_FILE_MODE)
            .map_err(io)?;
        // An inherited ACL is read while the file is still empty, and replaced by a
        // private one before anything is written.
        #[cfg(windows)]
        let inherited =
            match crate::windows_security::FilePermissions::capture(&file).and_then(|inherited| {
                crate::windows_security::restrict_private_file(&file).map(|()| inherited)
            }) {
                Ok(inherited) => inherited,
                Err(error) => {
                    let _ = parent.unlink(&name);
                    return Err(io(error));
                }
            };
        Ok(Self {
            parent,
            name,
            path,
            file,
            #[cfg(windows)]
            inherited,
            is_published: false,
        })
    }

    /// Takes the place of `target`, in the same directory.
    fn publish(
        mut self,
        params: &WriteFileParams,
        target: &Resolved,
    ) -> Result<FileVersion, ProtocolError> {
        let base = target.stat.map_or(os::DEFAULT_FILE_MODE, |stat| stat.mode);
        let mode = if params.executable {
            os::with_execute_bits(base)
        } else {
            base
        };
        let rename = if params.create == WriteCondition::IfAbsent {
            RenameMode::NoReplace
        } else {
            RenameMode::Replace
        };
        let published = (|| {
            os::set_mode(&self.file, mode)?;
            // An existing target keeps its DACL.
            #[cfg(windows)]
            if target.stat.is_some() {
                target.parent.permissions(&target.name)?.apply(&self.file)?;
            } else {
                self.inherited.apply(&self.file)?;
            }
            self.file.sync_all()?;
            let parent = &target.parent;
            parent.rename(&self.name, parent, &target.name, rename)
        })();
        if let Err(error) = published {
            let exists = error.kind() == io::ErrorKind::AlreadyExists;
            return Err(if rename == RenameMode::NoReplace && exists {
                create_condition(self.path, true)
            } else {
                io_error(error, self.path)
            });
        }
        self.is_published = true;
        let io = |error| io_error(error, self.path);
        target.parent.sync().map_err(io)?;
        Ok(EntryStat::of_file(&self.file).map_err(io)?.version())
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if !self.is_published {
            let _ = self.parent.unlink(&self.name);
        }
    }
}

fn written_file(version: FileVersion) -> WriteFileResponse {
    WriteFileResponse {
        version: Some(version),
        received_bytes: None,
    }
}

fn is_same_directory(one: &Directory, other: &Directory) -> io::Result<bool> {
    Ok(EntryStat::of_directory(one)?.identity() == EntryStat::of_directory(other)?.identity())
}

/// The name of a [`Stage`].
pub(crate) fn is_write_stage(name: &str) -> bool {
    let rest = name.strip_prefix(WRITE_STAGE_PREFIX);
    rest.is_some_and(|rest| rest.len() == 32 && rest.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

impl Inner {
    fn ensure_writable(&self) -> Result<(), ProtocolError> {
        if self.writable {
            Ok(())
        } else {
            Err(ProtocolError::capability_unavailable(
                Capability::FilesystemWrite,
                "the filesystem is read-only",
            ))
        }
    }

    /// Open non-blocking, `fstat` the descriptor and refuse anything but a
    /// regular file before reading; read at most `maxBytes` (plus one byte
    /// to learn whether more follow).
    fn read_file(&self, params: ReadFileParams) -> Result<ReadFileResponse, ProtocolError> {
        let ceiling = self.limits.max_read_file_bytes;
        if params.max_bytes > ceiling {
            return Err(ProtocolError::above_ceiling(
                "maxBytes",
                params.max_bytes,
                ceiling,
            ));
        }
        let path = &params.path;
        let resolved = self.confinement.lookup(path, Lookup::FOLLOW)?;
        let stat = resolved.stat.expect("a followed lookup reports its target");
        require_regular(path, &stat)?;
        let mut file = resolved
            .parent
            .open_read(&resolved.name)
            .map_err(|error| io_error(error, path))?;
        let opened = EntryStat::of_file(&file).map_err(|error| io_error(error, path))?;
        require_regular(path, &opened)?;
        if params.offset > 0 {
            file.seek(SeekFrom::Start(params.offset))
                .map_err(|error| io_error(error, path))?;
        }
        let mut data = os::read_up_to(&mut file, params.max_bytes.saturating_add(1))
            .map_err(|error| io_error(error, path))?;
        let read = data.len() as u64;
        let more = read > params.max_bytes;
        data.truncate(params.max_bytes as usize);
        // A file some virtual filesystems generate on read reports size 0;
        // its size is what could be read. Every other file's size is what
        // `fstat` reported, also for an `offset` past its end.
        let file_size = if opened.size == 0 && read > 0 {
            params.offset.saturating_add(read)
        } else {
            opened.size
        };
        let truncated = more || params.offset.saturating_add(data.len() as u64) < file_size;
        Ok(ReadFileResponse {
            data: data.into(),
            file_size,
            truncated,
            version: opened.version(),
        })
    }

    /// Stage next to the final target, fsync, set the mode and rename over
    /// it. A part of a file waits for the others first.
    fn write_file(
        &self,
        params: WriteFileParams,
        cancel: &CancellationToken,
    ) -> Result<WriteFileResponse, ProtocolError> {
        self.ensure_writable()?;
        #[cfg(windows)]
        if params.executable {
            return Err(ProtocolError::capability_unavailable(
                Capability::FilesystemWrite,
                "Windows has no Unix executable mode; executable writes are unsupported",
            ));
        }
        let ceiling = self.limits.max_write_file_bytes;
        let size = params.data.len() as u64;
        if size > ceiling {
            return Err(ProtocolError::above_ceiling("data", size, ceiling));
        }
        let path = &params.path;
        let io = |error| io_error(error, path);
        let target = self.write_target(&params)?;
        let Some(part) = &params.part else {
            let parent = target.parent.try_clone().map_err(io)?;
            let mut stage = Stage::create(&parent, path)?;
            let written = stage.file.write_all(params.data.as_slice());
            written.map_err(io)?;
            return Ok(written_file(stage.publish(&params, &target)?));
        };
        let shared = match self.uploads.add(path, part, params.data.as_slice())? {
            Progress::Complete(upload) => upload,
            Progress::Received(bytes) => {
                return Ok(WriteFileResponse {
                    version: None,
                    received_bytes: Some(bytes),
                });
            }
        };
        // Whoever sends the last part once more waits here, and gets the same answer.
        let mut upload = uploads::lock(&shared);
        if let Some(version) = &upload.published {
            return Ok(written_file(version.clone()));
        }
        // The copy can take minutes. Others go on working in the directory meanwhile, so
        // the target is looked up and checked once more before it is replaced.
        let parent = target.parent.shared().map_err(io)?;
        let mut segments = target.segments.clone();
        drop(target);
        let name = Stage::new_name();
        segments.pop();
        segments.push(name.clone());
        let _note = match self.confinement.wire_path(&segments) {
            Some(stage) => Some(self.uploads.note_stage(&stage).map_err(io)?),
            None => None,
        };
        let mut stage = Stage::create_as(&parent, name, path)?;
        let copied = upload.copy_to(&mut stage.file, || cancel.is_cancelled());
        let cancelled = |error| {
            if cancel.is_cancelled() {
                ProtocolError::cancelled()
            } else {
                io_error(error, path)
            }
        };
        copied
            .and_then(|()| stage.file.sync_all())
            .map_err(cancelled)?;
        let target = self.write_target(&params)?;
        if !is_same_directory(&parent, &target.parent).map_err(io)? {
            return Err(ProtocolError::unavailable(format!(
                "the directory of {path} was replaced meanwhile"
            )));
        }
        if cancel.is_cancelled() {
            return Err(ProtocolError::cancelled());
        }
        let version = stage.publish(&params, &target)?;
        upload.published = Some(version.clone());
        self.uploads.forget(path, &part.digest, &shared);
        Ok(written_file(version))
    }

    /// The final target as it is now, if it may be written.
    fn write_target(&self, params: &WriteFileParams) -> Result<Resolved, ProtocolError> {
        let target = self
            .confinement
            .lookup(&params.path, Lookup::FOLLOW.allowing_missing())?;
        write_preconditions(
            &params.path,
            target.stat.as_ref(),
            params.create,
            params.if_match.as_ref(),
        )?;
        Ok(target)
    }

    fn create_directory(
        &self,
        params: CreateDirectoryParams,
    ) -> Result<CreateDirectoryResponse, ProtocolError> {
        self.ensure_writable()?;
        let path = &params.path;
        let lookup = if params.recursive {
            Lookup::FOLLOW.allowing_missing().creating_parents()
        } else {
            Lookup::FOLLOW.allowing_missing()
        };
        let resolved = self.confinement.lookup(path, lookup)?;
        match resolved.stat {
            Some(stat) if params.recursive && stat.is_dir() => {}
            Some(_) => {
                return Err(ProtocolError::already_exists(format!("{path} exists")));
            }
            None => match resolved
                .parent
                .mkdir(&resolved.name, os::DEFAULT_DIRECTORY_MODE)
            {
                Ok(()) => resolved
                    .parent
                    .sync()
                    .map_err(|error| io_error(error, path))?,
                Err(error)
                    if params.recursive
                        && error.kind() == io::ErrorKind::AlreadyExists
                        && resolved
                            .parent
                            .stat(&resolved.name)
                            .is_ok_and(|stat| stat.is_dir()) => {}
                Err(error) => return Err(io_error(error, path)),
            },
        }
        Ok(CreateDirectoryResponse {})
    }

    fn get_metadata(
        &self,
        params: GetMetadataParams,
        cancel: &CancellationToken,
    ) -> Result<GetMetadataResponse, ProtocolError> {
        let path = &params.path;
        let lookup = if params.follow_symlinks {
            Lookup::FOLLOW
        } else {
            Lookup::NO_FOLLOW
        };
        let resolved = self.confinement.lookup(path, lookup)?;
        let io = |error| {
            if cancel.is_cancelled() {
                ProtocolError::cancelled()
            } else {
                io_error(error, path)
            }
        };
        // Reading a large file takes a while, and others go on working in the directory.
        let parent = if params.include_digest {
            resolved.parent.shared().map_err(io)?
        } else {
            resolved.parent.try_clone().map_err(io)?
        };
        let name = resolved.name.clone();
        drop(resolved);
        let (parent, name) = (&parent, name.as_os_str());
        let mut stat = parent.stat_with_birth(name).map_err(io)?;
        let mut digest = None;
        if params.include_digest {
            let mut buffer = vec![0; HASH_BUFFER_BYTES];
            for _ in 0..HASH_ATTEMPTS {
                if stat.kind != FileKind::File {
                    break;
                }
                let mut file = parent.open_read(name).map_err(io)?;
                let hashed = hash_file(&mut file, &mut buffer, || cancel.is_cancelled());
                if let Some((read, found)) = hashed.map_err(io)?
                    && read.unchanged(&stat)
                {
                    digest = Some(found);
                    break;
                }
                stat = parent.stat_with_birth(name).map_err(io)?;
            }
        }
        Ok(GetMetadataResponse {
            metadata: metadata(parent, name, &stat),
            digest,
        })
    }

    fn read_directory(
        &self,
        params: ReadDirectoryParams,
    ) -> Result<ReadDirectoryResponse, ProtocolError> {
        let ceiling = self.limits.max_directory_entries;
        if params.limit == 0 {
            return Err(ProtocolError::invalid_field(
                "limit",
                "limit must be at least 1",
            ));
        }
        if params.limit > ceiling {
            return Err(ProtocolError::above_ceiling(
                "limit",
                params.limit.into(),
                ceiling.into(),
            ));
        }
        let position = params.cursor.as_ref().map(cursor::decode).transpose()?;
        let path = &params.path;
        let resolved = self.confinement.lookup(path, Lookup::FOLLOW)?;
        if !resolved.stat.is_some_and(|stat| stat.is_dir()) {
            return Err(ProtocolError::failed_precondition(
                PreconditionReason::NotDirectory,
                format!("{path} is not a directory"),
            ));
        }
        let directory = resolved
            .open_directory()
            .map_err(|error| io_error(error, path))?;
        let mut names = directory.names().map_err(|error| io_error(error, path))?;
        let protected = self.confinement.protected_files();
        if resolved
            .stat
            .is_some_and(|stat| self.confinement.holds_state(&stat))
        {
            names.retain(|name| {
                directory
                    .stat(name)
                    .map_or(true, |stat| !self.confinement.is_state(&stat))
            });
        }
        names.sort_by(|left, right| left.as_encoded_bytes().cmp(right.as_encoded_bytes()));
        let start = position.map_or(0, |position| position.start(&names));
        let end = start.saturating_add(params.limit as usize).min(names.len());
        let page = &names[start.min(end)..end];
        let mut response = ReadDirectoryResponse {
            entries: Vec::with_capacity(page.len()),
            next_cursor: (end < names.len())
                .then(|| {
                    page.last()
                        .map(|name| cursor::encode(name.as_encoded_bytes()))
                })
                .flatten(),
            skipped_entry_count: 0,
        };
        for name in page {
            let Some(entry_name) = os::utf8_name(name).and_then(|name| EntryName::new(name).ok())
            else {
                response.skipped_entry_count += 1;
                continue;
            };
            let stat = match directory.stat_with_birth(name) {
                Ok(stat) => stat,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(io_error(error, format!("{path}/{entry_name}"))),
            };
            // A mount point of a refused filesystem, or the registration
            // key: left out like the state directory. Told apart only here,
            // where every entry of the page is examined anyway, so a large
            // directory is not examined whole for the sake of one page.
            if self.confinement.refuses(&protected, &stat) {
                continue;
            }
            response.entries.push(DirectoryEntry {
                name: entry_name,
                metadata: metadata(&directory, name, &stat),
            });
        }
        Ok(response)
    }

    fn remove(&self, params: RemoveParams) -> Result<RemoveResponse, ProtocolError> {
        self.ensure_writable()?;
        let path = &params.path;
        let resolved = match self
            .confinement
            .lookup(path, Lookup::NO_FOLLOW.allowing_missing())
        {
            Ok(resolved) => resolved,
            Err(error)
                if params.force
                    && matches!(
                        error.data,
                        environment_protocol::error::ErrorData::NotFound { .. }
                    ) =>
            {
                return Ok(RemoveResponse {});
            }
            Err(error) => return Err(error),
        };
        if resolved.is_root() {
            return Err(filesystem_root());
        }
        self.confinement.refuse_containing_state(&resolved, path)?;
        let io = |error| io_error(error, path);
        match resolved.stat {
            None if params.force => return Ok(RemoveResponse {}),
            None => return Err(ProtocolError::not_found(format!("{path} does not exist"))),
            Some(stat) if stat.is_dir() => {
                if params.recursive {
                    resolved.parent.remove_tree(&resolved.name).map_err(io)?;
                } else {
                    resolved.parent.rmdir(&resolved.name).map_err(io)?;
                }
            }
            Some(_) => resolved.parent.unlink(&resolved.name).map_err(io)?,
        }
        resolved.parent.sync().map_err(io)?;
        Ok(RemoveResponse {})
    }

    fn rename(&self, params: RenameParams) -> Result<RenameResponse, ProtocolError> {
        self.ensure_writable()?;
        let source = self.confinement.lookup(&params.source, Lookup::NO_FOLLOW)?;
        let destination = self
            .confinement
            .lookup(&params.destination, Lookup::NO_FOLLOW.allowing_missing())?;
        if source.is_root() || destination.is_root() {
            return Err(filesystem_root());
        }
        self.confinement
            .refuse_containing_state(&source, &params.source)?;
        self.confinement
            .refuse_containing_state(&destination, &params.destination)?;
        let source_stat = source.stat.expect("an existing source has a stat");
        if let Some(expected) = &params.if_match
            && source_stat.version() != *expected
        {
            return Err(ProtocolError::failed_precondition(
                PreconditionReason::IfMatchFailed,
                format!("{} changed since that version", params.source),
            ));
        }
        if destination.segments.starts_with(&source.segments)
            && destination.segments != source.segments
        {
            return Err(ProtocolError::invalid_field(
                "destination",
                "a directory cannot move into itself",
            ));
        }
        if let Some(stat) = &destination.stat {
            if stat.is_dir() {
                return Err(ProtocolError::failed_precondition(
                    PreconditionReason::IsDirectory,
                    format!(
                        "{} is a directory and is never replaced",
                        params.destination
                    ),
                ));
            }
            if !params.overwrite {
                return Err(ProtocolError::already_exists(format!(
                    "{} exists",
                    params.destination
                )));
            }
        }
        let mode = if params.overwrite {
            RenameMode::Replace
        } else {
            RenameMode::NoReplace
        };
        source
            .parent
            .rename(&source.name, &destination.parent, &destination.name, mode)
            .map_err(|error| io_error(error, &params.destination))?;
        source
            .parent
            .sync()
            .and_then(|()| destination.parent.sync())
            .map_err(|error| io_error(error, &params.destination))?;
        Ok(RenameResponse {})
    }
}

fn require_regular(path: &EnvironmentPath, stat: &EntryStat) -> Result<(), ProtocolError> {
    match stat.kind {
        FileKind::File => Ok(()),
        FileKind::Directory => Err(ProtocolError::failed_precondition(
            PreconditionReason::IsDirectory,
            format!("{path} is a directory"),
        )),
        FileKind::Symlink | FileKind::Other => Err(ProtocolError::failed_precondition(
            PreconditionReason::NotRegularFile,
            format!("{path} is not a regular file"),
        )),
    }
}

/// The checks of `fs/writeFile` on the final target as it is now.
fn write_preconditions(
    path: &EnvironmentPath,
    current: Option<&EntryStat>,
    create: WriteCondition,
    if_match: Option<&FileVersion>,
) -> Result<(), ProtocolError> {
    if let Some(stat) = current {
        require_regular(path, stat)?;
    }
    match (current, create) {
        (Some(_), WriteCondition::IfAbsent) => return Err(create_condition(path, true)),
        (None, WriteCondition::IfPresent) => return Err(create_condition(path, false)),
        _ => {}
    }
    if let Some(expected) = if_match
        && current.is_none_or(|stat| stat.version() != *expected)
    {
        return Err(ProtocolError::failed_precondition(
            PreconditionReason::IfMatchFailed,
            format!("{path} is not at the expected version"),
        ));
    }
    Ok(())
}

fn create_condition(path: &EnvironmentPath, exists: bool) -> ProtocolError {
    ProtocolError::failed_precondition(
        PreconditionReason::CreateCondition,
        if exists {
            format!("{path} exists")
        } else {
            format!("{path} does not exist")
        },
    )
}

fn filesystem_root() -> ProtocolError {
    ProtocolError::failed_precondition(
        PreconditionReason::FilesystemRoot,
        "the filesystem root cannot be removed, renamed or replaced",
    )
}

fn metadata(parent: &Directory, name: &std::ffi::OsStr, stat: &EntryStat) -> FileMetadata {
    let symlink_target = (stat.kind == FileKind::Symlink)
        .then(|| parent.read_link(name).ok())
        .flatten()
        .and_then(|target| target.into_string().ok());
    FileMetadata {
        kind: stat.kind,
        size_bytes: stat.size,
        executable: stat.kind == FileKind::File && stat.executable(),
        modified_at_ms: stat.modified_ms(),
        created_at_ms: stat.birth_ms,
        symlink_target,
        version: stat.version(),
    }
}

/// Bytes `value` takes as a JSON string, quotes included: `"` and `\`
/// and the short control escapes take two bytes, every other control
/// character six (`\u00XX`). What response budgets charge, so an answer
/// within its budget also encodes within it.
pub(crate) fn json_string_len(value: &str) -> u64 {
    let escapes: u64 = value
        .bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 1,
            0x00..=0x1f => 5,
            _ => 0,
        })
        .sum();
    value.len() as u64 + escapes + 2
}

/// envd's one mapping of OS errors to protocol error kinds.
pub(crate) fn io_error(error: io::Error, subject: impl Display) -> ProtocolError {
    let message = format!("{subject}: {error}");
    let precondition = |reason| ProtocolError::failed_precondition(reason, message.clone());
    #[cfg(unix)]
    match Errno::from_io_error(&error) {
        Some(Errno::LOOP) => return precondition(PreconditionReason::SymlinkLoop),
        Some(Errno::NOTDIR) => return precondition(PreconditionReason::NotDirectory),
        Some(Errno::ISDIR) => return precondition(PreconditionReason::IsDirectory),
        Some(Errno::NOTEMPTY) => return precondition(PreconditionReason::NotEmpty),
        Some(Errno::NOSPC | Errno::DQUOT) => return precondition(PreconditionReason::NoSpace),
        Some(Errno::XDEV) => return precondition(PreconditionReason::CrossDevice),
        Some(Errno::ROFS) => {
            return ProtocolError::capability_unavailable(Capability::FilesystemWrite, message);
        }
        _ => {}
    }
    #[cfg(windows)]
    match error.raw_os_error().map(|code| code as u32) {
        Some(windows_sys::Win32::Foundation::ERROR_CANT_ACCESS_FILE) => {
            return precondition(PreconditionReason::SymlinkRejected);
        }
        Some(windows_sys::Win32::Foundation::ERROR_DIRECTORY) => {
            return precondition(PreconditionReason::NotDirectory);
        }
        Some(windows_sys::Win32::Foundation::ERROR_DIR_NOT_EMPTY) => {
            return precondition(PreconditionReason::NotEmpty);
        }
        Some(
            windows_sys::Win32::Foundation::ERROR_DISK_FULL
            | windows_sys::Win32::Foundation::ERROR_HANDLE_DISK_FULL,
        ) => return precondition(PreconditionReason::NoSpace),
        Some(windows_sys::Win32::Foundation::ERROR_NOT_SAME_DEVICE) => {
            return precondition(PreconditionReason::CrossDevice);
        }
        Some(
            windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION
            | windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION,
        ) => return ProtocolError::unavailable(message),
        _ => {}
    }
    match error.kind() {
        #[cfg(windows)]
        io::ErrorKind::Unsupported => {
            ProtocolError::capability_unavailable(Capability::Filesystem, message)
        }
        io::ErrorKind::NotFound => ProtocolError::not_found(message),
        io::ErrorKind::AlreadyExists => ProtocolError::already_exists(message),
        io::ErrorKind::PermissionDenied => {
            ProtocolError::permission_denied(Some(PermissionReason::FilePermission), message)
        }
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            ProtocolError::unavailable(message)
        }
        _ => ProtocolError::internal(message),
    }
}

/// `fs/readDirectory` cursors: the last name returned, as hex. Names too
/// long for the 255-byte cursor carry a prefix and the name's SHA-256.
mod cursor {
    use super::*;

    /// Longest name encoded in full (`x` and two hex digits per byte).
    const MAX_EXACT_NAME_BYTES: usize = 127;
    const PREFIX_BYTES: usize = 64;

    pub(super) enum Position {
        After(Vec<u8>),
        AfterHashed { prefix: Vec<u8>, sha256: Vec<u8> },
    }

    pub(super) fn encode(name: &[u8]) -> DirectoryCursor {
        let value = if name.len() <= MAX_EXACT_NAME_BYTES {
            format!("x{}", hex::encode(name))
        } else {
            format!(
                "h{}.{}",
                hex::encode(&name[..PREFIX_BYTES]),
                hex::encode(Sha256::digest(name))
            )
        };
        DirectoryCursor::new(value).expect("hex cursors are short and printable")
    }

    pub(super) fn decode(cursor: &DirectoryCursor) -> Result<Position, ProtocolError> {
        let malformed =
            || ProtocolError::invalid_field("cursor", "not a cursor this daemon minted");
        let value = cursor.as_str();
        if let Some(exact) = value.strip_prefix('x') {
            return hex::decode(exact)
                .map(Position::After)
                .map_err(|_| malformed());
        }
        let (prefix, sha256) = value
            .strip_prefix('h')
            .and_then(|hashed| hashed.split_once('.'))
            .ok_or_else(malformed)?;
        let prefix = hex::decode(prefix).map_err(|_| malformed())?;
        let sha256 = hex::decode(sha256).map_err(|_| malformed())?;
        if prefix.len() != PREFIX_BYTES || sha256.len() != 32 {
            return Err(malformed());
        }
        Ok(Position::AfterHashed { prefix, sha256 })
    }

    impl Position {
        /// Index of the first name after this position in sorted `names`.
        pub(super) fn start(&self, names: &[OsString]) -> usize {
            match self {
                Self::After(last) => {
                    names.partition_point(|name| name.as_encoded_bytes() <= last.as_slice())
                }
                Self::AfterHashed { prefix, sha256 } => names
                    .iter()
                    .position(|name| {
                        let bytes = name.as_encoded_bytes();
                        bytes.starts_with(prefix) && Sha256::digest(bytes).as_slice() == sha256
                    })
                    .map(|index| index + 1)
                    // The last name vanished: continue after its prefix.
                    .unwrap_or_else(|| {
                        names.partition_point(|name| name.as_encoded_bytes() <= prefix.as_slice())
                    }),
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use environment_protocol::{
        data::fs::FilePart,
        data::handshake::{GlobCeilings, ScanCeilings, SearchCeilings},
        error::{ErrorData, ProtocolErrorKind},
    };

    use super::*;

    pub(crate) fn limits() -> FilesystemLimits {
        FilesystemLimits {
            max_read_file_bytes: 8 * 1024 * 1024,
            max_write_file_bytes: 8 * 1024 * 1024,
            max_directory_entries: 1000,
            search: SearchCeilings {
                max_matches: 10_000,
                max_files: 100_000,
                max_bytes: 1 << 30,
                max_duration_ms: 60_000,
                max_line_bytes: 4096,
            },
            glob: GlobCeilings {
                max_matches: 100_000,
                max_files: 1_000_000,
                max_duration_ms: 60_000,
            },
            scan: ScanCeilings {
                max_roots: 32,
                max_patterns: 32,
                max_entries: 10_000,
                max_file_bytes: 256 * 1024,
                max_total_bytes: 4 * 1024 * 1024,
                max_duration_ms: 30_000,
            },
        }
    }

    pub(crate) fn context() -> RequestContext {
        RequestContext::detached()
    }

    /// A filesystem rooted at `root` with its state directory inside.
    pub(crate) fn filesystem(root: &Path, writable: bool) -> LocalFileSystem {
        let confinement =
            Arc::new(Confinement::new(root.to_path_buf(), root.join(".state")).unwrap());
        LocalFileSystem::new(FilesystemConfig {
            confinement,
            cwd: root.to_path_buf(),
            writable,
            limits: limits(),
        })
        .unwrap()
    }

    fn path(root: &Path, relative: &str) -> EnvironmentPath {
        EnvironmentPath::new(format!("{}/{relative}", root.display())).unwrap()
    }

    fn reason(error: &ProtocolError) -> Option<PreconditionReason> {
        match error.data {
            ErrorData::FailedPrecondition { reason } => Some(reason),
            _ => None,
        }
    }

    fn read(path: EnvironmentPath, max_bytes: u64) -> ReadFileParams {
        ReadFileParams {
            path,
            offset: 0,
            max_bytes,
        }
    }

    fn write(path: EnvironmentPath, data: &[u8]) -> WriteFileParams {
        WriteFileParams {
            path,
            data: data.into(),
            part: None,
            create: WriteCondition::Always,
            if_match: None,
            executable: false,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn special_files_are_refused_before_any_read() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        // The root is `/` so a workspace link to a device stays inside it.
        let confinement = Arc::new(Confinement::new("/".into(), base.join("state")).unwrap());
        let fs = LocalFileSystem::new(FilesystemConfig {
            confinement,
            cwd: base.clone(),
            writable: false,
            limits: limits(),
        })
        .unwrap();
        symlink("/dev/zero", base.join("zero")).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(base.join("fifo"))
            .status()
            .unwrap();
        assert!(status.success());
        for subject in [
            EnvironmentPath::new("/dev/zero").unwrap(),
            path(&base, "zero"),
            path(&base, "fifo"),
        ] {
            let error = fs
                .read_file(&context(), read(subject.clone(), 1024))
                .await
                .unwrap_err();
            assert_eq!(
                reason(&error),
                Some(PreconditionReason::NotRegularFile),
                "{subject}"
            );
        }
        let error = fs
            .read_file(
                &context(),
                read(EnvironmentPath::new(base.to_str().unwrap()).unwrap(), 1),
            )
            .await
            .unwrap_err();
        assert_eq!(reason(&error), Some(PreconditionReason::IsDirectory));
    }

    /// A filesystem over `/`, working in `base`, with `protected` refused.
    fn protected_filesystem(base: &Path, protected: Protected, writable: bool) -> LocalFileSystem {
        let confinement =
            Arc::new(Confinement::protecting("/".into(), base.join("state"), protected).unwrap());
        LocalFileSystem::new(FilesystemConfig {
            confinement,
            cwd: base.to_path_buf(),
            writable,
            limits: limits(),
        })
        .unwrap()
    }

    /// The refusal of the daemon's own state, which the protected locations
    /// share.
    fn is_daemon_state(error: &ProtocolError) -> bool {
        matches!(
            error.data,
            ErrorData::PermissionDenied {
                reason: Some(PermissionReason::DaemonState)
            }
        )
    }

    /// Every name `fs/readDirectory` reports for `path`, over all pages.
    async fn listed(fs: &LocalFileSystem, path: EnvironmentPath) -> Vec<String> {
        let mut names = Vec::new();
        let mut cursor = None;
        loop {
            let page = fs
                .read_directory(
                    &context(),
                    ReadDirectoryParams {
                        path: path.clone(),
                        limit: 2,
                        cursor: cursor.take(),
                    },
                )
                .await
                .unwrap();
            names.extend(
                page.entries
                    .iter()
                    .map(|entry| entry.name.as_str().to_owned()),
            );
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return names,
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "current_thread")]
    async fn kernel_filesystems_are_refused_whatever_the_root() {
        assert!(
            Path::new("/proc/self/status").exists() && Path::new("/sys/kernel").exists(),
            "this test needs /proc and /sys mounted"
        );
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let protected = Protected::for_daemon(None, &[Path::new("/"), &base]);
        let fs = protected_filesystem(&base, protected, true);
        symlink("/proc/self/environ", base.join("environ")).unwrap();
        symlink("/sys", base.join("system")).unwrap();
        std::fs::write(base.join("file"), b"file").unwrap();
        for subject in [
            EnvironmentPath::new("/proc/self/status").unwrap(),
            EnvironmentPath::new("/proc/self/environ").unwrap(),
            EnvironmentPath::new("/proc/1/cmdline").unwrap(),
            EnvironmentPath::new("/sys/kernel/ostype").unwrap(),
            path(&base, "environ"),
            path(&base, "system/kernel/ostype"),
        ] {
            let error = fs
                .read_file(&context(), read(subject.clone(), 1024))
                .await
                .unwrap_err();
            assert!(is_daemon_state(&error), "read {subject}: {error}");
            let error = fs
                .write_file(&context(), write(subject.clone(), b"x"))
                .await
                .unwrap_err();
            assert!(is_daemon_state(&error), "write {subject}: {error}");
        }
        for subject in ["/proc", "/proc/self", "/sys", "/sys/kernel"] {
            let subject = EnvironmentPath::new(subject).unwrap();
            let error = fs
                .read_directory(
                    &context(),
                    ReadDirectoryParams {
                        path: subject.clone(),
                        limit: 10,
                        cursor: None,
                    },
                )
                .await
                .unwrap_err();
            assert!(is_daemon_state(&error), "list {subject}: {error}");
            let error = fs
                .get_metadata(
                    &context(),
                    GetMetadataParams {
                        path: subject.clone(),
                        follow_symlinks: false,
                        include_digest: false,
                    },
                )
                .await
                .unwrap_err();
            assert!(is_daemon_state(&error), "stat {subject}: {error}");
        }
        // Listing the root leaves both mount points out.
        let root = listed(&fs, EnvironmentPath::new("/").unwrap()).await;
        assert!(!root.iter().any(|name| name == "proc" || name == "sys"));
        assert!(root.iter().any(|name| name == "dev"), "{root:?}");
        // The rest of the machine is as reachable as before.
        let response = fs
            .read_file(&context(), read(path(&base, "file"), 16))
            .await
            .unwrap();
        assert_eq!(response.data.as_slice(), b"file");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn every_file_operation_refuses_a_protected_filesystem_and_the_registration_key() {
        use std::os::unix::fs::MetadataExt;

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        // `/dev` stands in for a kernel filesystem: a mount of its own that
        // needs no privilege to reach.
        assert_ne!(
            std::fs::metadata("/dev").unwrap().dev(),
            std::fs::metadata(&base).unwrap().dev(),
            "this test needs /dev to be a filesystem of its own"
        );
        std::fs::create_dir_all(base.join("secrets")).unwrap();
        std::fs::write(base.join("secrets/key"), b"lsrk_secret").unwrap();
        std::fs::write(base.join("secrets/notes"), b"notes").unwrap();
        std::fs::write(base.join("plain"), b"plain").unwrap();
        symlink("/dev/null", base.join("null")).unwrap();
        symlink("secrets/key", base.join("key-link")).unwrap();
        let mut protected = Protected::default();
        protected.refuse_filesystem_at(Path::new("/dev")).unwrap();
        protected.refuse_file(&base.join("secrets/key"));
        let fs = protected_filesystem(&base, protected, true);

        let key = path(&base, "secrets/key");
        let device = EnvironmentPath::new("/dev/null").unwrap();
        for subject in [
            key.clone(),
            path(&base, "key-link"),
            device.clone(),
            path(&base, "null"),
        ] {
            let error = fs
                .read_file(&context(), read(subject.clone(), 1024))
                .await
                .unwrap_err();
            assert!(is_daemon_state(&error), "read {subject}: {error}");
            let error = fs
                .write_file(&context(), write(subject.clone(), b"overwritten"))
                .await
                .unwrap_err();
            assert!(is_daemon_state(&error), "write {subject}: {error}");
            let error = fs
                .get_metadata(
                    &context(),
                    GetMetadataParams {
                        path: subject.clone(),
                        follow_symlinks: true,
                        include_digest: false,
                    },
                )
                .await
                .unwrap_err();
            assert!(is_daemon_state(&error), "stat {subject}: {error}");
        }
        // Nothing is created on the refused filesystem either.
        for subject in ["/dev/lightspeed-absent", "/dev/lightspeed-absent/deeper"] {
            let subject = EnvironmentPath::new(subject).unwrap();
            let error = fs
                .write_file(&context(), write(subject.clone(), b"x"))
                .await
                .unwrap_err();
            assert!(is_daemon_state(&error), "create {subject}: {error}");
            let error = fs
                .create_directory(
                    &context(),
                    CreateDirectoryParams {
                        path: subject.clone(),
                        recursive: true,
                    },
                )
                .await
                .unwrap_err();
            assert!(is_daemon_state(&error), "mkdir {subject}: {error}");
        }
        let error = fs
            .read_directory(
                &context(),
                ReadDirectoryParams {
                    path: EnvironmentPath::new("/dev").unwrap(),
                    limit: 10,
                    cursor: None,
                },
            )
            .await
            .unwrap_err();
        assert!(is_daemon_state(&error), "list /dev: {error}");
        // Its mount point is left out of the listing of the directory above.
        let top = listed(&fs, EnvironmentPath::new("/").unwrap()).await;
        assert!(!top.iter().any(|name| name == "dev"), "{top:?}");
        // The key is left out of its directory's listing; its neighbour and
        // the link that names it are ordinary entries.
        assert_eq!(listed(&fs, path(&base, "secrets")).await, ["notes"]);
        assert!(
            listed(&fs, EnvironmentPath::new(base.to_str().unwrap()).unwrap())
                .await
                .contains(&"key-link".to_owned())
        );

        let remove = |path: EnvironmentPath| RemoveParams {
            path,
            recursive: true,
            force: true,
        };
        for subject in [key.clone(), path(&base, "secrets"), device.clone()] {
            let error = fs
                .remove(&context(), remove(subject.clone()))
                .await
                .unwrap_err();
            assert!(is_daemon_state(&error), "remove {subject}: {error}");
        }
        let rename = |source: EnvironmentPath, destination: EnvironmentPath| RenameParams {
            source,
            destination,
            overwrite: true,
            if_match: None,
        };
        for (source, destination) in [
            (key.clone(), path(&base, "taken")),
            (path(&base, "secrets"), path(&base, "moved")),
            (path(&base, "plain"), key.clone()),
            (
                path(&base, "plain"),
                EnvironmentPath::new("/dev/taken").unwrap(),
            ),
        ] {
            let error = fs
                .rename(&context(), rename(source.clone(), destination.clone()))
                .await
                .unwrap_err();
            assert!(
                is_daemon_state(&error),
                "rename {source} to {destination}: {error}"
            );
        }
        assert_eq!(
            std::fs::read(base.join("secrets/key")).unwrap(),
            b"lsrk_secret"
        );
        assert!(base.join("plain").exists());

        // Search and glob walk past both without a trace.
        let glob = fs
            .glob_files(
                &context(),
                GlobFilesParams {
                    root: EnvironmentPath::new(base.to_str().unwrap()).unwrap(),
                    filter: environment_protocol::data::fs::TreeFilter {
                        include: vec!["*".to_owned()],
                        include_hidden: true,
                        include_ignored: true,
                        ..Default::default()
                    },
                    limits: environment_protocol::data::fs::GlobFilesLimits {
                        max_matches: 100,
                        max_files: 100,
                        max_duration_ms: 10_000,
                    },
                },
            )
            .await
            .unwrap();
        let matched: Vec<&str> = glob
            .matches
            .iter()
            .map(|found| found.as_str().strip_prefix(base.to_str().unwrap()).unwrap())
            .collect();
        assert!(matched.contains(&"/secrets/notes"), "{matched:?}");
        assert!(matched.contains(&"/plain"), "{matched:?}");
        assert!(!matched.contains(&"/secrets/key"), "{matched:?}");
        assert_eq!(glob.skipped_entry_count, 0);
        let search = fs
            .search_text(
                &context(),
                SearchTextParams {
                    root: EnvironmentPath::new(base.to_str().unwrap()).unwrap(),
                    pattern: "lsrk_|notes".into(),
                    pattern_ignore_case: false,
                    filter: environment_protocol::data::fs::TreeFilter {
                        include_hidden: true,
                        include_ignored: true,
                        ..Default::default()
                    },
                    limits: environment_protocol::data::fs::SearchTextLimits {
                        max_matches: 100,
                        max_files: 100,
                        max_bytes: 1 << 20,
                        max_duration_ms: 10_000,
                        max_line_bytes: 4096,
                    },
                },
            )
            .await
            .unwrap();
        let found: Vec<&str> = search
            .matches
            .iter()
            .map(|found| found.line.as_str())
            .collect();
        assert_eq!(found, ["notes"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ranged_reads_bound_every_read_and_report_truncation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let fs = filesystem(&root, false);
        std::fs::write(root.join("file"), b"0123456789").unwrap();
        let ranged = fs
            .read_file(
                &context(),
                ReadFileParams {
                    path: path(&root, "file"),
                    offset: 2,
                    max_bytes: 3,
                },
            )
            .await
            .unwrap();
        assert_eq!(ranged.data.as_slice(), b"234");
        assert_eq!(ranged.file_size, 10);
        assert!(ranged.truncated);
        let past_end = fs
            .read_file(
                &context(),
                ReadFileParams {
                    path: path(&root, "file"),
                    offset: 100,
                    max_bytes: 3,
                },
            )
            .await
            .unwrap();
        assert!(past_end.data.as_slice().is_empty());
        assert_eq!(
            past_end.file_size, 10,
            "the size of the file, not the offset"
        );
        assert!(!past_end.truncated);
        let whole = fs
            .read_file(&context(), read(path(&root, "file"), 10))
            .await
            .unwrap();
        assert!(!whole.truncated);
        let error = fs
            .read_file(&context(), read(path(&root, "file"), u64::MAX))
            .await
            .unwrap_err();
        assert!(matches!(
            error.data,
            ErrorData::InvalidParams {
                ceiling: Some(_),
                ..
            }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn writes_are_atomic_conditional_and_keep_links_and_modes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let fs = filesystem(&root, true);
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/tool.sh"), b"old").unwrap();
        std::fs::set_permissions(
            root.join("src/tool.sh"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        symlink("src/tool.sh", root.join("link")).unwrap();

        let current = fs
            .read_file(&context(), read(path(&root, "link"), 16))
            .await
            .unwrap()
            .version;
        let written = fs
            .write_file(
                &context(),
                WriteFileParams {
                    if_match: Some(current.clone()),
                    ..write(path(&root, "link"), b"new")
                },
            )
            .await
            .unwrap();
        assert!(
            std::fs::symlink_metadata(root.join("link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(root.join("src/tool.sh")).unwrap(), b"new");
        let mode = std::fs::metadata(root.join("src/tool.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        assert_ne!(written.version, Some(current.clone()));

        let stale = fs
            .write_file(
                &context(),
                WriteFileParams {
                    if_match: Some(current),
                    ..write(path(&root, "src/tool.sh"), b"lost")
                },
            )
            .await
            .unwrap_err();
        assert_eq!(reason(&stale), Some(PreconditionReason::IfMatchFailed));
        let exists = fs
            .write_file(
                &context(),
                WriteFileParams {
                    create: WriteCondition::IfAbsent,
                    ..write(path(&root, "src/tool.sh"), b"x")
                },
            )
            .await
            .unwrap_err();
        assert_eq!(reason(&exists), Some(PreconditionReason::CreateCondition));
        let missing = fs
            .write_file(
                &context(),
                WriteFileParams {
                    create: WriteCondition::IfPresent,
                    ..write(path(&root, "src/new"), b"x")
                },
            )
            .await
            .unwrap_err();
        assert_eq!(reason(&missing), Some(PreconditionReason::CreateCondition));
        fs.write_file(
            &context(),
            WriteFileParams {
                executable: true,
                ..write(path(&root, "src/run"), b"#!/bin/sh\n")
            },
        )
        .await
        .unwrap();
        let mode = std::fs::metadata(root.join("src/run"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        let error = fs
            .write_file(&context(), write(path(&root, "src"), b"x"))
            .await
            .unwrap_err();
        assert_eq!(reason(&error), Some(PreconditionReason::IsDirectory));
        let error = fs
            .write_file(&context(), write(path(&root, "absent/file"), b"x"))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::NotFound);
        // No staging file is left behind.
        let leftovers: Vec<_> = std::fs::read_dir(root.join("src"))
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(WRITE_STAGE_PREFIX)
            })
            .collect();
        assert!(leftovers.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_file_in_parts_appears_once_it_is_complete() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let fs = filesystem(&root, true);
        std::fs::write(root.join("file"), b"old").unwrap();
        std::fs::set_permissions(root.join("file"), std::fs::Permissions::from_mode(0o750))
            .unwrap();
        let content = b"some new content";
        let part = |offset: usize, end: usize| WriteFileParams {
            part: Some(FilePart {
                digest: ContentDigest::from_sha256(Sha256::digest(content).into()),
                size_bytes: content.len() as u64,
                offset: offset as u64,
            }),
            ..write(path(&root, "file"), &content[offset..end])
        };
        let first = fs.write_file(&context(), part(0, 5)).await.unwrap();
        assert_eq!((first.version, first.received_bytes), (None, Some(5)));
        assert_eq!(std::fs::read(root.join("file")).unwrap(), b"old");

        // The conditions hold for each part.
        let refused = WriteFileParams {
            create: WriteCondition::IfAbsent,
            ..part(5, content.len())
        };
        let error = fs.write_file(&context(), refused).await.unwrap_err();
        assert_eq!(reason(&error), Some(PreconditionReason::CreateCondition));

        let last = fs
            .write_file(&context(), part(5, content.len()))
            .await
            .unwrap();
        assert_eq!(last.received_bytes, None);
        assert_eq!(std::fs::read(root.join("file")).unwrap(), content);
        let mode = std::fs::metadata(root.join("file")).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o750);
        let read = fs
            .read_file(&context(), read(path(&root, "file"), 100))
            .await
            .unwrap();
        assert_eq!(last.version, Some(read.version));

        let read_only = filesystem(&temp.path().canonicalize().unwrap(), false);
        let error = read_only.write_file(&context(), part(0, 5)).await;
        assert_eq!(
            error.unwrap_err().kind(),
            ProtocolErrorKind::CapabilityUnavailable
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_complete_file_waits_until_it_could_be_written() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let fs = filesystem(&root, true);
        let content = b"some new content";
        let part = |offset: usize, end: usize| WriteFileParams {
            part: Some(FilePart {
                digest: ContentDigest::from_sha256(Sha256::digest(content).into()),
                size_bytes: content.len() as u64,
                offset: offset as u64,
            }),
            ..write(path(&root, "file"), &content[offset..end])
        };
        let waiting = || {
            std::fs::read_dir(root.join(".state/uploads"))
                .unwrap()
                .count()
        };
        fs.write_file(&context(), part(0, 5)).await.unwrap();

        // Nobody waits for the answer any more, so nothing is replaced later.
        let gone = context();
        gone.cancel.cancel();
        let error = fs.write_file(&gone, part(5, 16)).await.unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::Aborted);
        assert!(!root.join("file").exists());
        assert_eq!(waiting(), 1, "only the content, and no note of a stage");

        // Any part is enough to try again.
        let written = fs.write_file(&context(), part(0, 5)).await.unwrap();
        assert!(written.version.is_some());
        assert_eq!(std::fs::read(root.join("file")).unwrap(), content);
        assert_eq!(waiting(), 0);
        let names: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().collect();
        assert_eq!(
            names.len(),
            2,
            "the file and the state directory: {names:?}"
        );
    }

    #[test]
    fn a_start_removes_the_stage_that_an_earlier_daemon_left() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        drop(filesystem(&root, true));
        let stage = format!("{WRITE_STAGE_PREFIX}{:032x}", 7);
        for (note, name) in [("1.stage", stage.as_str()), ("2.stage", "mine")] {
            std::fs::write(root.join(name), b"left").unwrap();
            let noted = path(&root, name);
            std::fs::write(root.join(".state/uploads").join(note), noted.as_str()).unwrap();
        }
        drop(filesystem(&root, true));
        assert!(!root.join(stage).exists());
        assert!(
            root.join("mine").exists(),
            "only what has the name of a stage"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_digest_is_answered_on_request_and_only_for_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let fs = filesystem(&root, false);
        std::fs::write(root.join("file"), b"content").unwrap();
        std::fs::create_dir(root.join("folder")).unwrap();
        symlink("file", root.join("link")).unwrap();
        let ask = |name: &str, follow_symlinks: bool, include_digest: bool| {
            let params = GetMetadataParams {
                path: path(&root, name),
                follow_symlinks,
                include_digest,
            };
            let fs = fs.clone();
            async move { fs.get_metadata(&context(), params).await.unwrap() }
        };
        let expected = ContentDigest::from_sha256(Sha256::digest(b"content").into());
        let answer = ask("file", false, true).await;
        assert_eq!(answer.digest, Some(expected));
        assert_eq!(ask("link", true, true).await.digest, Some(expected));
        assert_eq!(ask("file", false, false).await.digest, None);
        assert_eq!(ask("link", false, true).await.digest, None);
        assert_eq!(ask("folder", false, true).await.digest, None);
        // Both name the same state of the file.
        let read = fs
            .read_file(&context(), read(path(&root, "file"), 100))
            .await
            .unwrap();
        assert_eq!(answer.metadata.version, read.version);

        let cancelled = context();
        cancelled.cancel.cancel();
        let params = GetMetadataParams {
            path: path(&root, "file"),
            follow_symlinks: false,
            include_digest: true,
        };
        let error = fs.get_metadata(&cancelled, params).await.unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::Aborted);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rename_never_replaces_directories_or_unasked_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let fs = filesystem(&root, true);
        std::fs::create_dir(root.join("dir")).unwrap();
        std::fs::write(root.join("a"), b"a").unwrap();
        std::fs::write(root.join("b"), b"b").unwrap();
        let rename = |source: &str, destination: &str, overwrite: bool| RenameParams {
            source: path(&root, source),
            destination: path(&root, destination),
            overwrite,
            if_match: None,
        };
        let error = fs
            .rename(&context(), rename("a", "b", false))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::AlreadyExists);
        let error = fs
            .rename(&context(), rename("a", "dir", true))
            .await
            .unwrap_err();
        assert_eq!(reason(&error), Some(PreconditionReason::IsDirectory));
        fs.rename(&context(), rename("a", "b", true)).await.unwrap();
        assert_eq!(std::fs::read(root.join("b")).unwrap(), b"a");
        fs.rename(&context(), rename("b", "dir/c", false))
            .await
            .unwrap();
        assert!(root.join("dir/c").exists());
        let error = fs
            .rename(&context(), rename(".state", "moved", false))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::PermissionDenied);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn removal_refuses_the_root_and_the_state_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let fs = filesystem(&root, true);
        let remove = |path: EnvironmentPath| RemoveParams {
            path,
            recursive: true,
            force: false,
        };
        let error = fs
            .remove(
                &context(),
                remove(EnvironmentPath::new(root.to_str().unwrap()).unwrap()),
            )
            .await
            .unwrap_err();
        assert_eq!(reason(&error), Some(PreconditionReason::FilesystemRoot));
        let error = fs
            .remove(&context(), remove(path(&root, ".state")))
            .await
            .unwrap_err();
        assert!(matches!(
            error.data,
            ErrorData::PermissionDenied {
                reason: Some(PermissionReason::DaemonState)
            }
        ));
        fs.remove(
            &context(),
            RemoveParams {
                force: true,
                ..remove(path(&root, "missing/deeper"))
            },
        )
        .await
        .unwrap();
        let read_only = filesystem(&root, false);
        let error = read_only
            .remove(&context(), remove(path(&root, "anything")))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::CapabilityUnavailable);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn directories_page_by_cursor_and_hide_the_state_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let fs = filesystem(&root, false);
        for name in ["c", "a", "b\\slash", "d"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        symlink("a", root.join("link")).unwrap();
        let long = "n".repeat(200);
        std::fs::write(root.join(&long), "long").unwrap();
        let mut names = Vec::new();
        let mut cursor = None;
        loop {
            let page = fs
                .read_directory(
                    &context(),
                    ReadDirectoryParams {
                        path: EnvironmentPath::new(root.to_str().unwrap()).unwrap(),
                        limit: 2,
                        cursor: cursor.take(),
                    },
                )
                .await
                .unwrap();
            names.extend(
                page.entries
                    .iter()
                    .map(|entry| (entry.name.as_str().to_owned(), entry.metadata.kind)),
            );
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        let expected: Vec<(String, FileKind)> = [
            ("a", FileKind::File),
            ("b\\slash", FileKind::File),
            ("c", FileKind::File),
            ("d", FileKind::File),
            ("link", FileKind::Symlink),
            (long.as_str(), FileKind::File),
        ]
        .into_iter()
        .map(|(name, kind)| (name.to_owned(), kind))
        .collect();
        assert_eq!(names, expected);
        let error = fs
            .read_directory(
                &context(),
                ReadDirectoryParams {
                    path: EnvironmentPath::new(root.to_str().unwrap()).unwrap(),
                    limit: 1,
                    cursor: Some(DirectoryCursor::new("garbage").unwrap()),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::InvalidParams);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn metadata_describes_links_and_follows_on_request() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let fs = filesystem(&root, false);
        std::fs::create_dir(root.join("dir")).unwrap();
        symlink("dir", root.join("link")).unwrap();
        let link = fs
            .get_metadata(
                &context(),
                GetMetadataParams {
                    path: path(&root, "link"),
                    follow_symlinks: false,
                    include_digest: false,
                },
            )
            .await
            .unwrap()
            .metadata;
        assert_eq!(link.kind, FileKind::Symlink);
        assert_eq!(link.symlink_target.as_deref(), Some("dir"));
        let followed = fs
            .get_metadata(
                &context(),
                GetMetadataParams {
                    path: path(&root, "link"),
                    follow_symlinks: true,
                    include_digest: false,
                },
            )
            .await
            .unwrap()
            .metadata;
        assert_eq!(followed.kind, FileKind::Directory);
    }

    #[test]
    fn io_errors_map_to_protocol_kinds() {
        let error = |errno: Errno| io_error(io::Error::from(errno), "subject");
        assert_eq!(
            reason(&error(Errno::LOOP)),
            Some(PreconditionReason::SymlinkLoop)
        );
        assert_eq!(
            reason(&error(Errno::NOTEMPTY)),
            Some(PreconditionReason::NotEmpty)
        );
        assert_eq!(
            reason(&error(Errno::XDEV)),
            Some(PreconditionReason::CrossDevice)
        );
        assert_eq!(error(Errno::NOENT).kind(), ProtocolErrorKind::NotFound);
        assert_eq!(error(Errno::EXIST).kind(), ProtocolErrorKind::AlreadyExists);
        assert!(matches!(
            error(Errno::ACCESS).data,
            ErrorData::PermissionDenied {
                reason: Some(PermissionReason::FilePermission)
            }
        ));
        assert_eq!(
            error(Errno::ROFS).kind(),
            ProtocolErrorKind::CapabilityUnavailable
        );
    }

    #[test]
    fn json_string_lengths_count_escapes() {
        for value in [
            "",
            "plain",
            "a\"b\\c",
            "line\n\ttab",
            "\u{1b}[31mred\u{1b}[0m",
            "\0",
            "ünï",
        ] {
            let encoded = serde_json::to_string(value).unwrap();
            assert_eq!(json_string_len(value), encoded.len() as u64, "{value:?}");
        }
    }
}
