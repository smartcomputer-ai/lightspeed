//! Remote environment adapters backed by `environment-client`.
//!
//! One [`DataClient`] serves every adapter of a connection: calls are
//! multiplexed, so a long process read never blocks a file read. The
//! daemon's `initialize` response decides which adapters exist (capability
//! families) and bounds every request (advertised ceilings).

use std::{
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use environment_client::{ClientError, DataClient};
use environment_protocol::{
    bytes::ByteChunk,
    data::{
        exec::{
            CommandSpec, ExecInput, ExecState, ExitStatus, OutputPage, PtySize, ReturnOn, StoppedBy,
        },
        fs::{
            CreateDirectoryParams, FileKind, GetMetadataParams, GlobFilesLimits, GlobFilesParams,
            GlobFilesStop, ReadDirectoryParams, ReadFileParams, RemoveParams, RenameParams,
            SearchTextLimits, SearchTextParams, SearchTextStop, TreeFilter, WriteCondition,
            WriteFileParams,
        },
        handshake::{FilesystemLimits, InitializeResponse},
        process::{
            FirstRead, ReadProcessParams, ReadProcessResponse, StartProcessParams,
            TerminateProcessParams, WriteProcessParams,
        },
    },
    error::{Capability, ErrorData, PreconditionReason, ProtocolErrorKind, StartFailure},
    ids::ProcessId,
    manifest::{FsGlobFiles, FsSearchText},
    paths::EnvironmentPath,
};
use harness::storage::BlobStore;
use tokio::task::JoinHandle;

use crate::{
    environment::{
        EnvironmentToolContext,
        output::{ShownOutput, is_stderr},
        process::{
            ContinueProcessRequest, LeftoverProcess, ProcessError, ProcessExecResult,
            ProcessExecutor, ProcessHandle, ProcessOutput, ProcessRequest, ProcessSignal,
            ProcessStatus, StreamOutput,
        },
    },
    fs::{
        CreateDirectoryOptions, FileAccessPolicy, FileMetadata, FileSystem, FsError, FsGlobRequest,
        FsGlobResponse, FsPath, FsRangedRead, FsResult, FsSearchStop, FsTextSearchMatch,
        FsTextSearchRequest, FsTextSearchResponse, FsToolContext, FsVersion, ReadDirectoryEntry,
        RemoveOptions, RenameOptions, VersionedRead, WriteOptions,
    },
};

/// Output a process read shows when the caller names no budget.
const DEFAULT_PROCESS_OUTPUT_BYTES: u64 = 512 * 1024;
/// Terminal size of a PTY the model asks for with `tty: true`.
const DEFAULT_PTY_SIZE: PtySize = PtySize { rows: 24, cols: 80 };
/// How long input that the process does not read yet is retried before the
/// write gives up.
const INPUT_RETRY_WINDOW: Duration = Duration::from_secs(10);
/// What a search gets on top of the time that the daemon may take for it.
const WALK_GRACE: Duration = Duration::from_secs(30);
/// How long stopping an abandoned command may take, and how often it is tried while
/// the command's start is on its way.
const ABANDONED_PROCESS_CLEANUP_WINDOW: Duration = Duration::from_secs(30);
const ABANDONED_PROCESS_RETRY_INTERVAL: Duration = Duration::from_millis(50);
static NEXT_PROCESS_EXECUTOR_ID: AtomicU64 = AtomicU64::new(1);
static PROCESS_ID_NONCE: LazyLock<String> = LazyLock::new(|| {
    let started_at_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{}-{started_at_nanos}", std::process::id())
});

/// A data-plane connection and the tool adapters it supports.
#[derive(Clone)]
pub struct RemoteEnvironmentConnection {
    client: DataClient,
    cwd: Option<FsPath>,
}

impl RemoteEnvironmentConnection {
    /// Adapters over an initialized client; capabilities and ceilings come
    /// from its `initialize` response.
    pub fn new(client: DataClient) -> Self {
        Self { client, cwd: None }
    }

    pub fn with_cwd(mut self, cwd: FsPath) -> Self {
        self.cwd = Some(cwd);
        self
    }

    pub fn client(&self) -> &DataClient {
        &self.client
    }

    pub fn initialize_response(&self) -> &InitializeResponse {
        self.client.initialize_response()
    }

    /// Close the shared connection once every adapter derived from it has
    /// finished.
    pub async fn close(&self) -> Result<(), ClientError> {
        self.client.close().await
    }

    /// The machine's files. Whole files go to and from `blobs`.
    pub fn file_system(&self, blobs: Arc<dyn BlobStore>) -> RemoteEnvironmentFileSystem {
        let initialized = self.initialize_response();
        RemoteEnvironmentFileSystem {
            client: self.client.clone(),
            blobs,
            writable: initialized
                .capabilities
                .filesystem
                .as_ref()
                .is_some_and(|filesystem| filesystem.write),
            limits: initialized.limits.filesystem.clone(),
        }
    }

    /// Present when the daemon serves the `process` family.
    pub fn process_executor(&self) -> Option<RemoteProcessExecutor> {
        let initialized = self.initialize_response();
        let process = initialized.capabilities.process.as_ref()?;
        Some(RemoteProcessExecutor {
            client: self.client.clone(),
            pty: process.pty,
            max_read_bytes: initialized.limits.process.max_read_bytes,
            max_wait_ms: initialized.limits.max_wait_ms,
            process_id_prefix: NEXT_PROCESS_EXECUTOR_ID.fetch_add(1, Ordering::Relaxed),
            next_process_id: Arc::new(AtomicU64::new(1)),
        })
    }

    pub fn into_contexts(
        self,
        blobs: Arc<dyn BlobStore>,
    ) -> (FsToolContext, EnvironmentToolContext) {
        let has_filesystem = self.initialize_response().capabilities.filesystem.is_some();
        let fs = Arc::new(self.file_system(blobs.clone()));
        let process = self
            .process_executor()
            .map(|executor| Arc::new(executor) as Arc<dyn ProcessExecutor>);
        let mut fs_ctx = FsToolContext::new(fs, blobs.clone());
        let mut env_ctx = EnvironmentToolContext::new(process, blobs);
        env_ctx.platform = Some(self.initialize_response().platform.clone());
        let cwd = self.cwd.unwrap_or_else(|| {
            FsPath::from_environment(self.client.initialize_response().default_cwd.clone())
        });
        fs_ctx = fs_ctx.with_cwd(cwd.clone());
        env_ctx = env_ctx.with_process_cwd(cwd);
        // Filesystem tools exist only when the daemon serves the filesystem
        // family; write access follows its `write` fact through the file
        // system's access policy.
        if has_filesystem {
            env_ctx = env_ctx.with_filesystem(fs_ctx.clone());
        }
        (fs_ctx, env_ctx)
    }
}

/// The environment filesystem over `fs/*`. Every bound comes from the
/// daemon's advertised ceilings: a read longer than one `fs/readFile` is
/// refused rather than returned short, and writes are staged and atomic.
/// Only a whole file that goes to or from the blob store can have any size.
#[derive(Clone)]
pub struct RemoteEnvironmentFileSystem {
    pub(super) client: DataClient,
    pub(super) blobs: Arc<dyn BlobStore>,
    writable: bool,
    pub(super) limits: FilesystemLimits,
}

impl RemoteEnvironmentFileSystem {
    async fn read_whole(&self, path: &FsPath) -> FsResult<VersionedRead> {
        let response = self
            .client
            .read_file(&ReadFileParams {
                path: environment_path(path)?,
                offset: 0,
                max_bytes: self.limits.max_read_file_bytes,
            })
            .await
            .map_err(|error| map_fs_error(error, path))?;
        if response.truncated {
            return Err(FsError::InvalidInput {
                message: format!(
                    "{path} is {} bytes; the environment returns at most {} bytes per read",
                    response.file_size, self.limits.max_read_file_bytes
                ),
            });
        }
        Ok(VersionedRead {
            bytes: response.data.into_inner(),
            version: Some(FsVersion::new(response.version.as_str())),
        })
    }

    async fn metadata(&self, path: &FsPath, follow_symlinks: bool) -> FsResult<FileKindFacts> {
        let metadata = self
            .client
            .get_metadata(&GetMetadataParams {
                path: environment_path(path)?,
                follow_symlinks,
                include_digest: false,
            })
            .await
            .map_err(|error| map_fs_error(error, path))?
            .metadata;
        Ok(FileKindFacts {
            kind: metadata.kind,
            created_at_ms: metadata.created_at_ms.unwrap_or(0),
            modified_at_ms: metadata.modified_at_ms,
        })
    }
}

struct FileKindFacts {
    kind: FileKind,
    created_at_ms: i64,
    modified_at_ms: i64,
}

#[async_trait]
impl FileSystem for RemoteEnvironmentFileSystem {
    fn resolve_input_path(&self, cwd: Option<&FsPath>, value: &str) -> FsResult<FsPath> {
        let facts = self.client.initialize_response();
        let base = match cwd {
            Some(cwd) => EnvironmentPath::from_native(cwd.as_str(), facts.platform.path_convention),
            None => Ok(facts.default_cwd.clone()),
        }
        .map_err(|error| FsError::InvalidInput {
            message: error.to_string(),
        })?;
        environment_client::paths::resolve(&base, value)
            .map(FsPath::from_environment)
            .map_err(|error| FsError::InvalidInput {
                message: error.to_string(),
            })
    }
    fn access_policy(&self) -> FileAccessPolicy {
        if self.writable {
            FileAccessPolicy::FullReadWrite
        } else {
            FileAccessPolicy::FullReadOnly
        }
    }

    async fn read_file(&self, path: &FsPath) -> FsResult<Vec<u8>> {
        Ok(self.read_whole(path).await?.bytes)
    }

    async fn read_file_versioned(&self, path: &FsPath) -> FsResult<VersionedRead> {
        self.read_whole(path).await
    }

    fn max_read_bytes(&self) -> Option<u64> {
        Some(self.limits.max_read_file_bytes)
    }

    async fn read_file_range(
        &self,
        path: &FsPath,
        offset: u64,
        max_bytes: Option<u64>,
    ) -> FsResult<FsRangedRead> {
        let ceiling = self.limits.max_read_file_bytes;
        let response = self
            .client
            .read_file(&ReadFileParams {
                path: environment_path(path)?,
                offset,
                max_bytes: max_bytes.map_or(ceiling, |max| max.min(ceiling)),
            })
            .await
            .map_err(|error| map_fs_error(error, path))?;
        Ok(FsRangedRead {
            file_size: response.file_size,
            truncated: response.truncated,
            bytes: response.data.into_inner(),
        })
    }

    async fn write_file(&self, path: &FsPath, contents: Vec<u8>) -> FsResult<()> {
        self.write_file_with(path, contents, WriteOptions::default())
            .await
    }

    async fn write_file_with(
        &self,
        path: &FsPath,
        contents: Vec<u8>,
        options: WriteOptions,
    ) -> FsResult<()> {
        if contents.len() as u64 > self.limits.max_write_file_bytes {
            return Err(FsError::InvalidInput {
                message: format!(
                    "{} bytes exceed the environment's {}-byte inline write limit; write larger files from a content_ref",
                    contents.len(),
                    self.limits.max_write_file_bytes
                ),
            });
        }
        let if_match = options
            .if_match
            .map(|version| {
                environment_protocol::data::fs::FileVersion::new(version.as_str()).map_err(
                    |error| FsError::InvalidInput {
                        message: error.to_string(),
                    },
                )
            })
            .transpose()?;
        self.client
            .write_file(&WriteFileParams {
                path: environment_path(path)?,
                data: ByteChunk::from(contents),
                part: None,
                create: WriteCondition::Always,
                if_match,
                executable: false,
            })
            .await
            .map_err(|error| map_fs_error(error, path))?;
        Ok(())
    }

    async fn write_file_ref(
        &self,
        path: &FsPath,
        content: &crate::content::ContentDescriptor,
    ) -> FsResult<()> {
        if !self.writable {
            return Err(FsError::PermissionDenied { path: path.clone() });
        }
        self.send(path, &content.content_ref, content.byte_len)
            .await
    }

    async fn store_file(&self, path: &FsPath) -> FsResult<::vfs::VfsFile> {
        self.store(path).await
    }

    async fn create_directory(
        &self,
        path: &FsPath,
        options: CreateDirectoryOptions,
    ) -> FsResult<()> {
        self.client
            .create_directory(&CreateDirectoryParams {
                path: environment_path(path)?,
                recursive: options.recursive,
            })
            .await
            .map_err(|error| map_fs_error(error, path))?;
        Ok(())
    }

    async fn get_metadata(&self, path: &FsPath) -> FsResult<FileMetadata> {
        let own = self.metadata(path, false).await?;
        let is_symlink = own.kind == FileKind::Symlink;
        let target = if is_symlink {
            self.metadata(path, true).await?
        } else {
            own
        };
        Ok(FileMetadata {
            is_directory: target.kind == FileKind::Directory,
            is_file: target.kind == FileKind::File,
            is_symlink,
            created_at_ms: target.created_at_ms,
            modified_at_ms: target.modified_at_ms,
        })
    }

    async fn read_directory(&self, path: &FsPath) -> FsResult<Vec<ReadDirectoryEntry>> {
        let directory = environment_path(path)?;
        let mut entries = Vec::new();
        let mut cursor = None;
        loop {
            let page = self
                .client
                .read_directory(&ReadDirectoryParams {
                    path: directory.clone(),
                    limit: self.limits.max_directory_entries,
                    cursor,
                })
                .await
                .map_err(|error| map_fs_error(error, path))?;
            entries.extend(page.entries.into_iter().map(|entry| ReadDirectoryEntry {
                file_name: entry.name.as_str().to_owned(),
                is_directory: entry.metadata.kind == FileKind::Directory,
                is_file: entry.metadata.kind == FileKind::File,
            }));
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Ok(entries)
    }

    async fn remove(&self, path: &FsPath, options: RemoveOptions) -> FsResult<()> {
        self.client
            .remove(&RemoveParams {
                path: environment_path(path)?,
                recursive: options.recursive,
                force: options.force,
            })
            .await
            .map_err(|error| map_fs_error(error, path))?;
        Ok(())
    }

    async fn rename(
        &self,
        source_path: &FsPath,
        destination_path: &FsPath,
        options: RenameOptions,
    ) -> FsResult<()> {
        self.client
            .rename(&RenameParams {
                source: environment_path(source_path)?,
                destination: environment_path(destination_path)?,
                overwrite: options.overwrite,
                if_match: None,
            })
            .await
            .map_err(|error| match error.protocol_kind() {
                Some(ProtocolErrorKind::AlreadyExists) => FsError::AlreadyExists {
                    path: destination_path.clone(),
                },
                _ => map_fs_error(error, source_path),
            })?;
        Ok(())
    }

    async fn search_text(
        &self,
        request: &FsTextSearchRequest,
    ) -> FsResult<Option<FsTextSearchResponse>> {
        let ceilings = self.limits.search;
        let mut params = SearchTextParams {
            root: environment_path(&request.root)?,
            pattern: request.pattern.clone(),
            pattern_ignore_case: !request.case_sensitive,
            filter: TreeFilter {
                include: request.include.iter().cloned().collect(),
                max_depth: request.max_depth.map(depth),
                ..TreeFilter::default()
            },
            limits: SearchTextLimits {
                max_matches: count(request.limits.max_matches, ceilings.max_matches),
                max_files: count(request.limits.max_files, ceilings.max_files),
                max_bytes: request.limits.max_bytes.min(ceilings.max_bytes),
                max_duration_ms: request.limits.max_duration_ms.min(ceilings.max_duration_ms),
                max_line_bytes: ceilings.max_line_bytes,
            },
        };
        let timeout = walk_timeout(params.limits.max_duration_ms);
        let search = async |params: &SearchTextParams| {
            self.client
                .call_with_timeout::<FsSearchText>(params, timeout)
                .await
        };
        let response = match search(&params).await {
            Ok(response) => response,
            // `fs/searchText` walks directories; a file root searches that
            // one file, as the generic fallback does: its parent, limited to
            // the file's own name.
            Err(error) if is_not_directory(&error) => {
                let Some(file_root) = file_root_search(request)? else {
                    return Ok(Some(FsTextSearchResponse {
                        matches: Vec::new(),
                        files_searched: 0,
                        bytes_searched: 0,
                        skipped_files: 0,
                        stopped: None,
                    }));
                };
                params.root = file_root.parent;
                params.filter = file_root.filter;
                search(&params)
                    .await
                    .map_err(|error| map_fs_error(error, &request.root))?
            }
            Err(error) => return Err(map_fs_error(error, &request.root)),
        };
        let matches = response
            .matches
            .into_iter()
            .map(|item| {
                Ok(FsTextSearchMatch {
                    path: FsPath::from_environment(item.path),
                    line_number: u64::from(item.line_number),
                    line: item.line,
                    line_truncated: item.line_truncated,
                })
            })
            .collect::<FsResult<Vec<_>>>()?;
        Ok(Some(FsTextSearchResponse {
            matches,
            files_searched: u64::from(response.searched_file_count),
            bytes_searched: response.searched_bytes,
            skipped_files: u64::from(response.skipped_file_count),
            stopped: response.stopped.map(|stop| match stop {
                SearchTextStop::MatchLimit => FsSearchStop::MatchLimit,
                SearchTextStop::FileLimit => FsSearchStop::FileLimit,
                SearchTextStop::ByteLimit => FsSearchStop::ByteLimit,
                SearchTextStop::TimeLimit => FsSearchStop::TimeLimit,
                SearchTextStop::ResponseLimit => FsSearchStop::ResponseLimit,
            }),
        }))
    }

    async fn glob_files(&self, request: &FsGlobRequest) -> FsResult<Option<FsGlobResponse>> {
        let ceilings = self.limits.glob;
        let params = GlobFilesParams {
            root: environment_path(&request.root)?,
            filter: TreeFilter {
                include: vec![request.pattern.clone()],
                max_depth: request.max_depth.map(depth),
                ..TreeFilter::default()
            },
            limits: GlobFilesLimits {
                max_matches: count(request.limits.max_matches, ceilings.max_matches),
                max_files: count(request.limits.max_entries, ceilings.max_files),
                max_duration_ms: request.limits.max_duration_ms.min(ceilings.max_duration_ms),
            },
        };
        let response = self
            .client
            .call_with_timeout::<FsGlobFiles>(&params, walk_timeout(params.limits.max_duration_ms))
            .await
            .map_err(|error| map_fs_error(error, &request.root))?;
        let matches = response
            .matches
            .into_iter()
            .map(|path| Ok(FsPath::from_environment(path)))
            .collect::<FsResult<Vec<_>>>()?;
        Ok(Some(FsGlobResponse {
            matches,
            entries_visited: u64::from(response.visited_file_count),
            stopped: response.stopped.map(|stop| match stop {
                GlobFilesStop::MatchLimit => FsSearchStop::MatchLimit,
                GlobFilesStop::FileLimit => FsSearchStop::FileLimit,
                GlobFilesStop::TimeLimit => FsSearchStop::TimeLimit,
                GlobFilesStop::ResponseLimit => FsSearchStop::ResponseLimit,
            }),
        }))
    }
}

fn is_not_directory(error: &ClientError) -> bool {
    matches!(
        error.protocol_error().map(|error| &error.data),
        Some(ErrorData::FailedPrecondition {
            reason: PreconditionReason::NotDirectory
        })
    )
}

/// A text search rooted at a file, as a search of its parent.
struct FileRootSearch {
    parent: EnvironmentPath,
    filter: TreeFilter,
}

/// The parent walk that searches only `request.root`, or `None` when the
/// request's include does not select the file (nothing to search).
fn file_root_search(request: &FsTextSearchRequest) -> FsResult<Option<FileRootSearch>> {
    let invalid = || FsError::InvalidInput {
        message: format!("{} is neither a directory nor a file", request.root),
    };
    let name = request.root.file_name().ok_or_else(invalid)?;
    let parent = request.root.parent().ok_or_else(invalid)?;
    if let Some(include) = request.include.as_deref() {
        let pattern = crate::fs::pattern::PathPattern::new(include, false).map_err(|error| {
            FsError::InvalidInput {
                message: error.to_string(),
            }
        })?;
        if !pattern.matches(name, false) {
            return Ok(None);
        }
    }
    Ok(Some(FileRootSearch {
        parent: environment_path(&parent)?,
        filter: TreeFilter {
            include: vec![format!("/{}", globset::escape(name))],
            max_depth: Some(1),
            include_hidden: true,
            include_ignored: true,
            ..TreeFilter::default()
        },
    }))
}

/// When the answer to a walk is overdue that the daemon ends after `max_duration_ms`.
fn walk_timeout(max_duration_ms: u64) -> Duration {
    Duration::from_millis(max_duration_ms) + WALK_GRACE
}

fn count(requested: u64, ceiling: u32) -> u32 {
    u32::try_from(requested).unwrap_or(u32::MAX).min(ceiling)
}

fn depth(depth: usize) -> u32 {
    u32::try_from(depth).unwrap_or(u32::MAX)
}

/// Process executor over the data plane. It keeps no per-handle state: the
/// daemon owns the read cursor, so a handle continued from a later batch or
/// connection reads only what was not delivered yet.
#[derive(Clone)]
pub struct RemoteProcessExecutor {
    client: DataClient,
    pty: bool,
    max_read_bytes: u64,
    max_wait_ms: u64,
    process_id_prefix: u64,
    next_process_id: Arc<AtomicU64>,
}

#[async_trait]
impl ProcessExecutor for RemoteProcessExecutor {
    async fn run_process(&self, request: ProcessRequest) -> ProcessExecResult<ProcessOutput> {
        if request.tty && !self.pty {
            return Err(ProcessError::Unsupported {
                message: "this environment cannot run commands under a PTY (tty: true)".to_owned(),
            });
        }
        // Only the caller knows whether it gives up a command that it named, or tries
        // again and wants to find it.
        let (process_id, abandoned) = match request.process_id {
            Some(process_id) => (
                ProcessId::new(process_id).map_err(|error| ProcessError::InvalidRequest {
                    message: error.to_string(),
                })?,
                Abandoned::LeaveRunning,
            ),
            None => (self.next_process_id(), Abandoned::Terminate),
        };
        let directory = request.cwd.clone();
        let params = StartProcessParams {
            process_id: process_id.clone(),
            command: CommandSpec {
                argv: request.argv,
                cwd: request
                    .cwd
                    .as_ref()
                    .map(process_environment_path)
                    .transpose()?,
                env: request.env,
                secret_env: request.secret_env,
                secret_files: request.secret_files,
                input: match request.stdin {
                    Some(stdin) => ExecInput::Bytes {
                        data: ByteChunk::from(stdin),
                    },
                    None => ExecInput::None {},
                },
                timeout_ms: request.timeout_ms,
                folders: request.folders,
            },
            pty: request.tty.then_some(DEFAULT_PTY_SIZE),
        };
        let deadline = request
            .yield_ms
            .map(|wait| Instant::now() + Duration::from_millis(wait));
        let budget = output_budget(request.max_output_bytes);
        let first = FirstRead {
            max_bytes: budget.min(self.max_read_bytes),
            wait_ms: self.next_wait(deadline),
            return_on: ReturnOn::Exit,
        };
        // A start cannot be taken back once sent. It is a task of its own, so an
        // abandoned call can stop the command once it is there.
        let client = self.client.clone();
        let start =
            tokio::spawn(async move { client.start_and_read_process(&params, first).await });
        let mut guard = AbandonedProcessGuard {
            client: self.client.clone(),
            process_id: process_id.clone(),
            start: Some(start),
            abandoned: Some(abandoned),
            runtime: tokio::runtime::Handle::current(),
        };
        let handle = ProcessHandle::new(process_id.as_str());
        let first = match guard.started().await? {
            Ok(first) => first,
            Err(error) if no_answer(&error) => {
                guard.disarm();
                return Err(ProcessError::ConnectionLost {
                    message: error.to_string(),
                });
            }
            Err(error) => {
                guard.disarm();
                return Err(map_start_error(error, directory.as_ref()));
            }
        };
        let read = self
            .read_output(
                &handle,
                &process_id,
                deadline,
                budget,
                ReadFrom::Page(first),
            )
            .await;
        match read {
            Ok(output) => {
                guard.disarm();
                Ok(output)
            }
            // The daemon keeps running the command. The caller repeats the start on
            // another connection, and finds it there with its output from the beginning.
            Err(error) if no_answer(&error) => {
                guard.disarm();
                Err(ProcessError::ConnectionLost {
                    message: error.to_string(),
                })
            }
            // The caller may close the connection after this, so a spawned terminate
            // could come too late.
            Err(error) => {
                guard.terminate().await;
                Err(map_handle_error(error, &handle))
            }
        }
    }

    async fn continue_process(
        &self,
        request: ContinueProcessRequest,
    ) -> ProcessExecResult<ProcessOutput> {
        let handle = request.handle;
        let process_id =
            ProcessId::new(handle.as_str()).map_err(|_| ProcessError::UnknownHandle {
                handle: handle.clone(),
            })?;
        let acts = request.signal.is_some()
            || request.close_stdin
            || request
                .input
                .as_ref()
                .is_some_and(|input| !input.is_empty());
        if let Some(signal) = request.signal {
            self.client
                .terminate_process(&TerminateProcessParams {
                    process_id: process_id.clone(),
                    signal: match signal {
                        ProcessSignal::Interrupt => {
                            environment_protocol::data::process::ProcessSignal::Interrupt
                        }
                        ProcessSignal::Kill => {
                            environment_protocol::data::process::ProcessSignal::Kill
                        }
                    },
                })
                .await
                .map_err(|error| map_handle_error(error, &handle))?;
        } else {
            let input = request.input.unwrap_or_default();
            if !input.is_empty() || request.close_stdin {
                self.write_input(&handle, &process_id, input, request.close_stdin)
                    .await?;
            }
        }
        let deadline = request
            .wait_ms
            .map(|wait| Instant::now() + Duration::from_millis(wait));
        self.read_output(
            &handle,
            &process_id,
            deadline,
            output_budget(request.max_output_bytes),
            ReadFrom::Cursor {
                series_id: request.series_id,
            },
        )
        .await
        .map_err(|error| {
            // Only a call that did nothing but read can be repeated.
            if no_answer(&error) && !acts {
                ProcessError::ConnectionLost {
                    message: error.to_string(),
                }
            } else {
                map_handle_error(error, &handle)
            }
        })
    }
}

/// Where the output of a call begins.
enum ReadFrom {
    /// With a page that the start already brought.
    Page(ReadProcessResponse),
    /// At the daemon's cursor. Under the `series_id` of an earlier attempt, that is
    /// where the earlier attempt began.
    Cursor { series_id: Option<String> },
}

/// What becomes of a command whose call is dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Abandoned {
    /// Nobody else knows its id, and there is no way to list processes.
    Terminate,
    /// Another attempt of the call may have found it already.
    LeaveRunning,
}

/// Looks after a command from before its start until the call returns, for a call that
/// is dropped in between.
struct AbandonedProcessGuard {
    client: DataClient,
    process_id: ProcessId,
    /// The start until it has answered.
    start: Option<JoinHandle<Result<ReadProcessResponse, ClientError>>>,
    /// `None` once the call has an answer.
    abandoned: Option<Abandoned>,
    /// Where the terminate runs; a drop may happen outside a runtime context.
    runtime: tokio::runtime::Handle,
}

impl AbandonedProcessGuard {
    async fn started(&mut self) -> ProcessExecResult<Result<ReadProcessResponse, ClientError>> {
        let start = self.start.as_mut().expect("a start is awaited once");
        let answer = start.await;
        self.start = None;
        answer.map_err(|error| ProcessError::Failed {
            message: format!("process start did not finish: {error}"),
        })
    }

    fn disarm(mut self) {
        self.abandoned = None;
    }

    async fn terminate(mut self) {
        self.abandoned = None;
        terminate_abandoned(
            self.client.clone(),
            self.process_id.clone(),
            self.start.take(),
        )
        .await;
    }
}

impl Drop for AbandonedProcessGuard {
    fn drop(&mut self) {
        match self.abandoned {
            Some(Abandoned::Terminate) => {
                self.runtime.spawn(terminate_abandoned(
                    self.client.clone(),
                    self.process_id.clone(),
                    self.start.take(),
                ));
            }
            // Ends the wait for the command, not the command. The wait would hold a
            // request of the shared connection for as long as the command runs.
            Some(Abandoned::LeaveRunning) => {
                if let Some(start) = self.start.take() {
                    start.abort();
                }
            }
            None => {}
        }
    }
}

/// Best effort, on a connection that may be going away: a command this cannot reach
/// runs on until it exits, as it would have without the attempt.
///
/// The answer to `start` can take as long as the command, so nothing here waits for
/// it. A terminate that overtakes the start finds nothing and is repeated.
async fn terminate_abandoned(
    client: DataClient,
    process_id: ProcessId,
    start: Option<JoinHandle<Result<ReadProcessResponse, ClientError>>>,
) {
    let abort_start = start.as_ref().map(JoinHandle::abort_handle);
    let stop = async {
        let mut start = start;
        loop {
            if let Some(answered) = start.take_if(|start| start.is_finished())
                && let Ok(Err(_)) = answered.await
            {
                return;
            }
            let terminated = client
                .terminate_process(&TerminateProcessParams {
                    process_id: process_id.clone(),
                    signal: environment_protocol::data::process::ProcessSignal::Terminate,
                })
                .await;
            let overtook = terminated
                .is_err_and(|error| error.protocol_kind() == Some(ProtocolErrorKind::NotFound));
            if start.is_none() || !overtook {
                return;
            }
            tokio::time::sleep(ABANDONED_PROCESS_RETRY_INTERVAL).await;
        }
    };
    if tokio::time::timeout(ABANDONED_PROCESS_CLEANUP_WINDOW, stop)
        .await
        .is_err()
        && let Some(abort_start) = abort_start
    {
        abort_start.abort();
    }
}

impl RemoteProcessExecutor {
    fn next_process_id(&self) -> ProcessId {
        let id = self.next_process_id.fetch_add(1, Ordering::Relaxed);
        ProcessId::new(format!(
            "proc-{}-{}-{id}",
            PROCESS_ID_NONCE.as_str(),
            self.process_id_prefix
        ))
        .expect("generated process ids fit the id grammar")
    }

    /// Queue `input` for the process, resending what a full input queue did
    /// not accept, then close the input when asked.
    async fn write_input(
        &self,
        handle: &ProcessHandle,
        process_id: &ProcessId,
        input: Vec<u8>,
        close_input: bool,
    ) -> ProcessExecResult<()> {
        let started = Instant::now();
        let mut offset = 0usize;
        loop {
            let rest = &input[offset..];
            let accepted = self
                .client
                .write_process(&WriteProcessParams {
                    process_id: process_id.clone(),
                    data: ByteChunk::from(rest),
                    close_input,
                })
                .await
                .map_err(|error| map_handle_error(error, handle))?
                .accepted_bytes;
            offset += usize::try_from(accepted)
                .unwrap_or(usize::MAX)
                .min(rest.len());
            if offset >= input.len() {
                return Ok(());
            }
            if started.elapsed() >= INPUT_RETRY_WINDOW {
                return Err(ProcessError::Failed {
                    message: format!(
                        "the command accepted {offset} of {} input bytes; it is not reading its input",
                        input.len()
                    ),
                });
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// How long the next read may wait: until `deadline`, within what the daemon
    /// allows in one request.
    fn next_wait(&self, deadline: Option<Instant>) -> u64 {
        deadline
            .map_or(self.max_wait_ms, |deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64
            })
            .min(self.max_wait_ms)
    }

    /// Read until the process exits and its output settles, or until
    /// `deadline`. A finished command whose output exceeds the budget shows its head and
    /// tail with the omitted count in between; a running one keeps the rest behind the
    /// daemon cursor for the next call.
    async fn read_output(
        &self,
        handle: &ProcessHandle,
        process_id: &ProcessId,
        deadline: Option<Instant>,
        budget: u64,
        from: ReadFrom,
    ) -> Result<ProcessOutput, ClientError> {
        let (mut first, mut series_id) = match from {
            ReadFrom::Page(page) => (Some(page), None),
            ReadFrom::Cursor { series_id } => (None, series_id),
        };
        let mut pages = Vec::new();
        let mut collected = 0u64;
        let mut settled = false;
        let last = loop {
            let response = match first.take() {
                Some(first) => first,
                None => {
                    self.client
                        .read_process(&ReadProcessParams {
                            process_id: process_id.clone(),
                            after: None,
                            tail_bytes: None,
                            ack: None,
                            // Only the first read says where the series begins.
                            series_id: series_id.take(),
                            max_bytes: (budget - collected).min(self.max_read_bytes),
                            // Once the exit has settled, further pages only drain output.
                            wait_ms: if settled { 0 } else { self.next_wait(deadline) },
                            return_on: ReturnOn::Exit,
                        })
                        .await?
                }
            };
            settled = response.state == ExecState::Exited;
            collected += page_bytes(&response.output);
            pages.push(response.output.clone());
            let more_output = response.output.next < response.output.end;
            let out_of_time = deadline.is_some_and(|deadline| Instant::now() >= deadline);
            match response.state {
                ExecState::Exited if !more_output => break response,
                ExecState::Exited if collected >= budget => {
                    let tail = self
                        .read_at(process_id, None, Some(budget / 2), budget / 2)
                        .await?;
                    pages.push(tail.output.clone());
                    break tail;
                }
                // The page ended before the budget (its chunk limit): read on.
                ExecState::Exited => continue,
                ExecState::Running if collected >= budget || out_of_time => break response,
                ExecState::Running => continue,
            }
        };
        Ok(output_from_read(handle, budget, pages, last))
    }

    /// A read that leaves the cursor where it is.
    async fn read_at(
        &self,
        process_id: &ProcessId,
        after: Option<u64>,
        tail_bytes: Option<u64>,
        max_bytes: u64,
    ) -> Result<ReadProcessResponse, ClientError> {
        self.client
            .read_process(&ReadProcessParams {
                process_id: process_id.clone(),
                after,
                tail_bytes,
                ack: None,
                series_id: None,
                max_bytes: max_bytes.min(self.max_read_bytes),
                wait_ms: 0,
                return_on: ReturnOn::AnyOutput,
            })
            .await
    }

    /// The end of a command and the output nobody has read yet, without taking it
    /// away: whoever reads the command next still gets the same. `None` while it
    /// runs.
    pub async fn finished_output(
        &self,
        process_id: &ProcessId,
        max_output_bytes: u64,
    ) -> Result<Option<ProcessOutput>, ClientError> {
        let handle = ProcessHandle::new(process_id.as_str());
        let budget = output_budget(Some(max_output_bytes));
        // A read of nothing says where the cursor is.
        let state = self
            .client
            .read_process(&ReadProcessParams {
                process_id: process_id.clone(),
                after: None,
                tail_bytes: None,
                ack: None,
                series_id: None,
                max_bytes: 0,
                wait_ms: 0,
                return_on: ReturnOn::Exit,
            })
            .await?;
        if state.state == ExecState::Running {
            return Ok(None);
        }
        let mut pages = Vec::new();
        let mut position = state.output.next;
        let mut collected = 0u64;
        let last = loop {
            let page = self
                .read_at(process_id, Some(position), None, budget - collected)
                .await?;
            collected += page_bytes(&page.output);
            pages.push(page.output.clone());
            let progressed = page.output.next > position;
            position = page.output.next;
            if position >= page.output.end || !progressed {
                break page;
            }
            if collected >= budget {
                let tail = self
                    .read_at(process_id, None, Some(budget / 2), budget / 2)
                    .await?;
                pages.push(tail.output.clone());
                break tail;
            }
        };
        Ok(Some(output_from_read(&handle, budget, pages, last)))
    }

    pub fn client(&self) -> &DataClient {
        &self.client
    }
}

/// The machine is gone for this connection: it broke, or an answer is so late that
/// nobody can expect it any more.
fn no_answer(error: &ClientError) -> bool {
    error.is_connection_lost() || matches!(error, ClientError::DeadlineExceeded { .. })
}

fn output_budget(max_output_bytes: Option<u64>) -> u64 {
    max_output_bytes
        .unwrap_or(DEFAULT_PROCESS_OUTPUT_BYTES)
        .max(1)
}

fn page_bytes(page: &OutputPage) -> u64 {
    page.chunks
        .iter()
        .map(|chunk| chunk.data.len() as u64)
        .sum()
}

/// Shape the pages of one call into the model-facing output. The last page
/// may be a tail read; earlier pages are consecutive cursor reads.
fn output_from_read(
    handle: &ProcessHandle,
    budget: u64,
    mut pages: Vec<OutputPage>,
    last: ReadProcessResponse,
) -> ProcessOutput {
    let exited = last.state == ExecState::Exited;
    let tail = (pages.len() > 1 && exited && last.output.next == last.output.end)
        .then(|| pages.pop())
        .flatten();
    let head = merge_pages(pages);
    let shown = match tail {
        Some(tail) if tail.end > head.next => ShownOutput::from_pages(head, Some(tail)),
        Some(tail) => ShownOutput::from_pages(merge_pages(vec![head, tail]), None),
        None => ShownOutput::from_pages(head, None),
    }
    .trim_to(budget);
    let (stdout, stderr) = split_output(&shown);
    let (status, exit_code, failure) = if !exited {
        (ProcessStatus::Running, None, None)
    } else {
        match (&last.stopped_by, &last.exit, &last.error) {
            (Some(StoppedBy::Timeout), exit, _) => (ProcessStatus::TimedOut, exit_code(exit), None),
            (Some(StoppedBy::Kill | StoppedBy::Terminate), exit, _) => {
                (ProcessStatus::Killed, exit_code(exit), None)
            }
            (None, _, Some(error)) => (ProcessStatus::Failed, None, Some(error.to_string())),
            (None, Some(ExitStatus::Code { code: 0 }), None) => {
                (ProcessStatus::Succeeded, Some(0), None)
            }
            (None, Some(ExitStatus::Code { code }), None) => {
                (ProcessStatus::Failed, Some(*code), None)
            }
            (
                None,
                Some(ExitStatus::Signal {
                    signal,
                    core_dumped,
                }),
                None,
            ) => (
                ProcessStatus::Failed,
                None,
                Some(format!(
                    "killed by {signal}{}",
                    if *core_dumped { " (core dumped)" } else { "" }
                )),
            ),
            (None, None, None) => (
                ProcessStatus::Failed,
                None,
                Some("the environment reported no exit status".to_owned()),
            ),
        }
    };
    ProcessOutput {
        status,
        handle: (!exited).then(|| handle.clone()),
        pid: Some(last.pid),
        exit_code,
        failure,
        stdout,
        stderr,
        omitted_bytes: shown.omitted_bytes(),
        leftover_processes: last
            .leftovers
            .map(|report| {
                report
                    .processes
                    .into_iter()
                    .map(|member| LeftoverProcess {
                        pid: member.pid,
                        command: member.command.unwrap_or_default(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        missing_variables: Vec::new(),
        workspace_notices: Vec::new(),
    }
}

fn exit_code(exit: &Option<ExitStatus>) -> Option<i32> {
    match exit {
        Some(ExitStatus::Code { code }) => Some(*code),
        _ => None,
    }
}

/// Consecutive pages as one: chunks and gaps in order, the last page's
/// position.
fn merge_pages(pages: Vec<OutputPage>) -> OutputPage {
    let mut merged = OutputPage::default();
    for page in pages {
        merged.chunks.extend(page.chunks);
        merged.gaps.extend(page.gaps);
        merged.next = merged.next.max(page.next);
        merged.end = merged.end.max(page.end);
    }
    merged
}

/// Sorts chunks into their streams. The omission marker goes where output
/// was left out: before the first chunk after the omitted range, or at the
/// end of standard output when nothing follows it.
fn split_output(shown: &ShownOutput) -> (StreamOutput, StreamOutput) {
    let mut stdout = StreamOutput::default();
    let mut stderr = StreamOutput::default();
    for chunk in &shown.head {
        let stream = if is_stderr(chunk.stream) {
            &mut stderr
        } else {
            &mut stdout
        };
        stream.bytes.extend_from_slice(chunk.data.as_slice());
    }
    if shown.omitted.is_some() {
        let stream = match shown.tail.first() {
            Some(chunk) if is_stderr(chunk.stream) => &mut stderr,
            _ => &mut stdout,
        };
        stream.omitted_at = Some(stream.bytes.len());
    }
    for chunk in &shown.tail {
        let stream = if is_stderr(chunk.stream) {
            &mut stderr
        } else {
            &mut stdout
        };
        stream.bytes.extend_from_slice(chunk.data.as_slice());
    }
    (stdout, stderr)
}

pub(super) fn environment_path(path: &FsPath) -> Result<EnvironmentPath, FsError> {
    EnvironmentPath::new(path.as_str()).map_err(|error| FsError::InvalidInput {
        message: error.to_string(),
    })
}

fn process_environment_path(path: &FsPath) -> Result<EnvironmentPath, ProcessError> {
    EnvironmentPath::new(path.as_str()).map_err(|error| ProcessError::InvalidRequest {
        message: error.to_string(),
    })
}

pub(super) fn map_fs_error(error: ClientError, path: &FsPath) -> FsError {
    if no_answer(&error) {
        return FsError::ConnectionLost {
            message: error.to_string(),
        };
    }
    let Some(protocol) = error.protocol_error() else {
        return FsError::Failed {
            message: error.to_string(),
        };
    };
    let message = protocol.message.clone();
    match &protocol.data {
        ErrorData::NotFound { .. } => FsError::NotFound { path: path.clone() },
        ErrorData::AlreadyExists {} => FsError::AlreadyExists { path: path.clone() },
        ErrorData::PermissionDenied { .. } => FsError::PermissionDenied { path: path.clone() },
        ErrorData::FailedPrecondition {
            reason: PreconditionReason::IfMatchFailed,
        } => FsError::Conflict { path: path.clone() },
        ErrorData::CapabilityUnavailable {
            capability: Capability::FilesystemWrite,
        } => FsError::PermissionDenied { path: path.clone() },
        ErrorData::CapabilityUnavailable { .. } => FsError::Unsupported { message },
        ErrorData::FailedPrecondition { .. }
        | ErrorData::InvalidParams { .. }
        | ErrorData::InvalidRequest {}
        | ErrorData::PayloadTooLarge { .. } => FsError::InvalidInput { message },
        _ => FsError::Failed {
            message: protocol.to_string(),
        },
    }
}

fn map_process_error(error: ClientError) -> ProcessError {
    let Some(protocol) = error.protocol_error() else {
        return ProcessError::Failed {
            message: error.to_string(),
        };
    };
    let message = protocol.message.clone();
    match protocol.kind() {
        ProtocolErrorKind::CapabilityUnavailable => ProcessError::Unsupported { message },
        ProtocolErrorKind::InvalidParams
        | ProtocolErrorKind::InvalidRequest
        | ProtocolErrorKind::NotFound
        | ProtocolErrorKind::PermissionDenied
        | ProtocolErrorKind::FailedPrecondition => ProcessError::InvalidRequest {
            message: protocol.to_string(),
        },
        _ => ProcessError::Failed {
            message: protocol.to_string(),
        },
    }
}

/// Errors of a start. A repeated one can find that the command ran and is gone, which
/// has a reason. Without one, something that the start names is missing, such as its
/// working directory.
fn map_start_error(error: ClientError, directory: Option<&FsPath>) -> ProcessError {
    match error.protocol_error() {
        Some(protocol) if matches!(protocol.data, ErrorData::NotFound { reason: Some(_) }) => {
            ProcessError::Failed {
                message: format!(
                    "the command was started, but its result is lost: {}",
                    protocol.message
                ),
            }
        }
        Some(protocol)
            if matches!(
                protocol.data,
                ErrorData::FailedPrecondition {
                    reason: PreconditionReason::FolderNotReady
                }
            ) =>
        {
            ProcessError::FoldersNotReady {
                message: protocol.message.clone(),
            }
        }
        // The model has named the directory and can name another one.
        Some(protocol)
            if matches!(
                protocol.data,
                ErrorData::ProcessFailed {
                    reason: Some(StartFailure::WorkingDirectory)
                }
            ) =>
        {
            ProcessError::InvalidRequest {
                message: match directory {
                    Some(directory) => format!(
                        "the directory {directory} does not exist or is not a directory, so nothing was run"
                    ),
                    None => protocol.message.clone(),
                },
            }
        }
        _ => map_process_error(error),
    }
}

/// Errors of calls on an existing handle: an unknown, expired or earlier
/// daemon's handle is `notFound`, closed input `inputClosed`.
fn map_handle_error(error: ClientError, handle: &ProcessHandle) -> ProcessError {
    match error.protocol_error().map(|protocol| &protocol.data) {
        Some(ErrorData::NotFound { .. }) => ProcessError::UnknownHandle {
            handle: handle.clone(),
        },
        Some(ErrorData::FailedPrecondition {
            reason: PreconditionReason::InputClosed,
        }) => ProcessError::StdinClosed {
            handle: handle.clone(),
        },
        _ => map_process_error(error),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Mutex};

    use environment_protocol::{
        data::exec::{OutputChunk, OutputStream},
        error::ProtocolError,
        jsonrpc::{Request, Response},
    };
    use harness::storage::InMemoryBlobStore;
    use serde_json::{Value, json};

    use super::*;
    use crate::environment_protocol::contents::WHOLE_FILE_TIMEOUT;
    use crate::fs::tools::{ReadFileArgs, WriteFileArgs, invoke_read_file, invoke_write_file};

    /// Answers each request with the next scripted result and records it.
    struct Script {
        replies: Mutex<VecDeque<Result<Value, ProtocolError>>>,
        sent: Mutex<Vec<Request>>,
    }

    fn initialize(capabilities: Value) -> InitializeResponse {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../environments/environment-protocol/fixtures/data/initialize.json"
        ))
        .unwrap();
        let mut response = fixture["response"].clone();
        let mut capabilities = capabilities;
        if let Some(process) = capabilities
            .get_mut("process")
            .and_then(Value::as_object_mut)
        {
            process.insert("tree".into(), json!("posixProcessGroup"));
            process.insert("termination".into(), json!("gracefulThenKill"));
            process.insert("interrupt".into(), json!({"pipe": true, "pty": true}));
        }
        if capabilities.get("agent").is_none() {
            response["limits"].as_object_mut().unwrap().remove("agent");
        }
        response["capabilities"] = capabilities;
        response["defaultCwd"] = json!("/workspace");
        serde_json::from_value(response).unwrap()
    }

    fn scripted(
        capabilities: Value,
        replies: impl IntoIterator<Item = Result<Value, ProtocolError>>,
    ) -> (DataClient, Arc<Script>) {
        let script = Arc::new(Script {
            replies: Mutex::new(replies.into_iter().collect()),
            sent: Mutex::new(Vec::new()),
        });
        let handler_script = script.clone();
        let client = DataClient::in_process(initialize(capabilities), move |request: Request| {
            let script = handler_script.clone();
            Box::pin(async move {
                let reply = script
                    .replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| panic!("unscripted request {}", request.method));
                let id = request.id.clone();
                script.sent.lock().unwrap().push(request);
                Ok(match reply {
                    Ok(value) => Response::success(id, &value),
                    Err(error) => Response::failure(Some(id), error),
                })
            })
        });
        (client, script)
    }

    fn all() -> Value {
        json!({
            "filesystem": {"write": true},
            "process": {"pty": true}
        })
    }

    /// The answer to a start whose first page is `page`.
    fn started<E>(page: Value) -> Result<Value, E> {
        Ok(json!({"pid": page["pid"], "read": page}))
    }

    fn executor(client: DataClient) -> RemoteProcessExecutor {
        RemoteEnvironmentConnection::new(client)
            .process_executor()
            .unwrap()
    }

    fn sent(script: &Script) -> Vec<(String, Value)> {
        script
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|request| (request.method.clone(), request.params.clone()))
            .collect()
    }

    fn read_response(chunks: Value, state: &str, next: u64, end: u64) -> Value {
        let mut response = json!({
            "output": {"chunks": chunks, "next": next, "end": end},
            "state": state,
            "pid": 4242
        });
        if state == "exited" {
            response["exit"] = json!({"kind": "code", "code": 0});
        }
        response
    }

    #[tokio::test(flavor = "current_thread")]
    async fn remote_reads_are_bounded_and_refuse_truncated_files() {
        let (client, script) = scripted(
            all(),
            [
                Ok(json!({"data": "aGk=", "fileSize": 2, "version": "v1"})),
                Ok(json!({"version": "v2"})),
                Ok(
                    json!({"data": "aGk=", "fileSize": 9000000, "truncated": true, "version": "v3"}),
                ),
            ],
        );
        let fs = RemoteEnvironmentConnection::new(client)
            .file_system(Arc::new(InMemoryBlobStore::new()));
        let path = FsPath::new("/workspace/file.txt").unwrap();

        let read = fs.read_file_versioned(&path).await.unwrap();
        assert_eq!(read.bytes, b"hi");
        fs.write_file_with(
            &path,
            b"updated".to_vec(),
            WriteOptions {
                if_match: read.version,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            fs.read_file(&path).await,
            Err(FsError::InvalidInput { .. })
        ));

        let sent = sent(&script);
        assert_eq!(sent[0].0, "fs/readFile");
        assert_eq!(sent[0].1["maxBytes"], 8388608, "reads send the ceiling");
        assert_eq!(sent[1].0, "fs/writeFile");
        assert_eq!(sent[1].1["data"], "dXBkYXRlZA==");
        assert_eq!(sent[1].1["ifMatch"], "v1");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_changed_file_is_a_conflict_and_moves_use_rename() {
        let (client, script) = scripted(
            all(),
            [
                Err(ProtocolError::failed_precondition(
                    PreconditionReason::IfMatchFailed,
                    "changed",
                )),
                Ok(json!({})),
                Err(ProtocolError::already_exists("exists")),
            ],
        );
        let fs = RemoteEnvironmentConnection::new(client)
            .file_system(Arc::new(InMemoryBlobStore::new()));
        let path = FsPath::new("/workspace/file.txt").unwrap();
        let moved = FsPath::new("/workspace/moved.txt").unwrap();

        assert!(matches!(
            fs.write_file_with(
                &path,
                b"x".to_vec(),
                WriteOptions {
                    if_match: Some(FsVersion::new("old")),
                },
            )
            .await,
            Err(FsError::Conflict { .. })
        ));
        fs.rename(&path, &moved, RenameOptions::default())
            .await
            .unwrap();
        assert!(matches!(
            fs.rename(&path, &moved, RenameOptions::default()).await,
            Err(FsError::AlreadyExists { path }) if path == moved
        ));
        let sent = sent(&script);
        assert_eq!(sent[1].0, "fs/rename");
        assert_eq!(sent[1].1["destination"], "/workspace/moved.txt");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn process_runs_and_continues_through_the_daemon_cursor() {
        let mut finished = read_response(
            json!([{"offset": 8, "stream": "stdout", "data": "ZG9uZQo="}]),
            "exited",
            13,
            13,
        );
        finished["leftovers"] = json!({
            "processes": [{"pid": 4243, "command": "sleep 100"}]
        });
        let mut replies = vec![started(read_response(
            json!([
                {"offset": 0, "stream": "stdout", "data": "b2sK"},
                {"offset": 3, "stream": "stderr", "data": "d2Fybgo="}
            ]),
            "running",
            8,
            8,
        ))];
        replies.extend([Ok(json!({"acceptedBytes": 6})), Ok(finished)]);
        let (client, script) = scripted(all(), replies);
        let process = executor(client);

        let output = process
            .run_process(ProcessRequest {
                process_id: Some("cmd-1".to_owned()),
                cwd: Some(FsPath::new("/workspace").unwrap()),
                tty: true,
                yield_ms: Some(0),
                max_output_bytes: Some(1024),
                ..ProcessRequest::argv(["sh", "-lc", "cat"])
            })
            .await
            .unwrap();
        assert_eq!(output.status, ProcessStatus::Running);
        assert_eq!(output.handle, Some(ProcessHandle::new("cmd-1")));
        assert_eq!(output.stdout.bytes, b"ok\n");
        assert_eq!(output.stderr.bytes, b"warn\n");

        let output = process
            .continue_process(ContinueProcessRequest {
                handle: ProcessHandle::new("cmd-1"),
                input: Some(b"input\n".to_vec()),
                close_stdin: true,
                signal: None,
                wait_ms: Some(0),
                max_output_bytes: Some(1024),
                series_id: None,
            })
            .await
            .unwrap();
        assert_eq!(output.status, ProcessStatus::Succeeded);
        assert_eq!(output.handle, None);
        assert_eq!(output.stdout.bytes, b"done\n");
        assert_eq!(
            output.leftover_processes,
            vec![LeftoverProcess {
                pid: 4243,
                command: "sleep 100".to_owned()
            }]
        );

        let sent = sent(&script);
        let start = &sent[0].1;
        assert_eq!(sent[0].0, "process/start");
        assert_eq!(start["processId"], "cmd-1", "the caller's name for it");
        assert_eq!(start["pty"], json!({"rows": 24, "cols": 80}));
        assert!(
            start["command"].get("input").is_none(),
            "stdin stays /dev/null"
        );
        let first_read = &start["read"];
        assert_eq!(first_read["maxBytes"], 1024);
        assert_eq!(first_read["waitMs"], 0);
        assert_eq!(first_read["returnOn"], "exit");
        let [(write, input), (read, last_read)] = &sent[sent.len() - 2..] else {
            panic!("{sent:?}");
        };
        assert_eq!(write, "process/write");
        assert_eq!(input["closeInput"], true);
        assert_eq!(read, "process/read");
        assert!(
            last_read.get("after").is_none(),
            "reads use the daemon cursor"
        );
        assert_eq!(sent.len(), 3);
    }

    /// The reads after the first one go on from the cursor. If they named the series
    /// too, each of them would begin it again.
    #[tokio::test(flavor = "current_thread")]
    async fn only_the_first_read_of_a_call_names_its_series() {
        let page = |offset: u64, state| {
            Ok(read_response(
                json!([{"offset": offset, "stream": "stdout", "data": "b2sK"}]),
                state,
                offset + 3,
                9,
            ))
        };
        let (client, script) = scripted(
            all(),
            [page(0, "running"), page(3, "exited"), page(6, "exited")],
        );

        let output = executor(client)
            .continue_process(ContinueProcessRequest {
                series_id: Some("call-1".to_owned()),
                ..ContinueProcessRequest::wait(ProcessHandle::new("cmd-1"), None)
            })
            .await
            .unwrap();

        assert_eq!(output.stdout.bytes, b"ok\nok\nok\n");
        let names = sent(&script)
            .into_iter()
            .map(|(_, params)| params["seriesId"].clone())
            .collect::<Vec<_>>();
        assert_eq!(names, [json!("call-1"), Value::Null, Value::Null]);
    }

    /// A machine that is gone may never close its connection. What takes long on a
    /// machine that is there gets more time than other calls.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn long_calls_have_a_deadline_of_their_own() {
        let silent =
            DataClient::in_process(initialize(all()), |_| Box::pin(std::future::pending()));
        async fn overdue_after<T: std::fmt::Debug, E>(
            client: &DataClient,
            call: impl Future<Output = Result<T, E>>,
        ) -> Duration {
            let started = tokio::time::Instant::now();
            tokio::time::timeout(WHOLE_FILE_TIMEOUT * 2, call)
                .await
                .expect("no call waits forever")
                .expect_err("nobody answers");
            assert!(client.is_overdue(), "nobody else waits for this connection");
            started.elapsed()
        }

        let fs = RemoteEnvironmentConnection::new(silent.clone())
            .file_system(Arc::new(InMemoryBlobStore::new()));
        let root = FsPath::new("/workspace").unwrap();
        let search = FsTextSearchRequest {
            root: root.clone(),
            pattern: "a".to_owned(),
            case_sensitive: true,
            include: None,
            max_depth: None,
            limits: crate::fs::FsSearchLimits {
                max_matches: 1,
                max_files: 1,
                max_bytes: 1,
                max_duration_ms: 40_000,
            },
        };
        assert_eq!(
            overdue_after(&silent, fs.search_text(&search)).await,
            Duration::from_secs(70)
        );
        let glob = FsGlobRequest {
            root,
            pattern: "*".to_owned(),
            max_depth: None,
            limits: crate::fs::FsGlobLimits {
                max_matches: 1,
                max_entries: 1,
                max_duration_ms: 50_000,
            },
        };
        assert_eq!(
            overdue_after(&silent, fs.glob_files(&glob)).await,
            Duration::from_secs(80)
        );

        // The machine reads all of it before it answers.
        let file = FsPath::new("/workspace/file").unwrap();
        assert_eq!(
            overdue_after(&silent, fs.store_file(&file)).await,
            WHOLE_FILE_TIMEOUT
        );
    }

    /// A wait can be longer than the daemon allows in one request.
    #[tokio::test(flavor = "current_thread")]
    async fn a_command_that_outlasts_one_request_is_read_on() {
        let mut replies = vec![started(read_response(
            json!([{"offset": 0, "stream": "stdout", "data": "b2sK"}]),
            "running",
            3,
            3,
        ))];
        replies.push(Ok(read_response(
            json!([{"offset": 3, "stream": "stdout", "data": "ZG9uZQo="}]),
            "exited",
            8,
            8,
        )));
        let (client, script) = scripted(all(), replies);

        let output = executor(client)
            .run_process(ProcessRequest::argv(["make"]))
            .await
            .unwrap();

        assert_eq!(output.status, ProcessStatus::Succeeded);
        assert_eq!(output.stdout.bytes, b"ok\ndone\n");
        let sent = sent(&script);
        assert_eq!(sent.len(), 2);
        let first_read = &sent[0].1["read"];
        for read in [first_read, &sent.last().unwrap().1] {
            assert_eq!(read["waitMs"], 1_800_000, "the daemon's longest wait");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_name_the_protocol_refuses_starts_nothing() {
        let (client, script) = scripted(all(), []);
        let refused = executor(client)
            .run_process(ProcessRequest {
                process_id: Some("no spaces".to_owned()),
                ..ProcessRequest::argv(["true"])
            })
            .await;
        assert!(matches!(refused, Err(ProcessError::InvalidRequest { .. })));
        assert!(script.sent.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_start_tells_a_lost_result_from_something_missing() {
        use environment_protocol::error::NotFoundReason;
        for (error, lost) in [
            (
                ProtocolError::not_found_because(NotFoundReason::DaemonRestarted, "restarted"),
                true,
            ),
            (
                ProtocolError::not_found_because(NotFoundReason::Expired, "expired"),
                true,
            ),
            (ProtocolError::not_found("/gone does not exist"), false),
        ] {
            let (client, _) = scripted(all(), [Err(error)]);
            let error = executor(client)
                .run_process(ProcessRequest::argv(["true"]))
                .await
                .unwrap_err();
            assert_eq!(
                matches!(error, ProcessError::Failed { .. }),
                lost,
                "{error}"
            );
            assert_eq!(
                matches!(error, ProcessError::InvalidRequest { .. }),
                !lost,
                "{error}"
            );
        }
    }

    /// Every request a scripted connection has seen, as method and params.
    type SeenRequests = Arc<Mutex<Vec<(String, Value)>>>;

    /// Answers with the next scripted result, which may be a failure of the
    /// connection itself, and holds `process/start` until `release_start` fires.
    fn over_a_failing_connection(
        replies: impl IntoIterator<Item = Result<Value, ClientError>>,
        release_start: Arc<tokio::sync::Semaphore>,
    ) -> (DataClient, SeenRequests) {
        let replies = Arc::new(Mutex::new(replies.into_iter().collect::<VecDeque<_>>()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let facts = initialize(all());
        let client = DataClient::in_process(facts, move |request: Request| {
            let replies = replies.clone();
            let seen = seen.clone();
            let release_start = release_start.clone();
            Box::pin(async move {
                seen.lock()
                    .unwrap()
                    .push((request.method.clone(), request.params.clone()));
                if request.method == "process/start" {
                    release_start.acquire().await.unwrap().forget();
                }
                let reply = replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| panic!("unscripted request {}", request.method));
                reply.map(|value| Response::success(request.id, &value))
            })
        });
        (client, requests)
    }

    fn released() -> Arc<tokio::sync::Semaphore> {
        Arc::new(tokio::sync::Semaphore::new(1))
    }

    fn methods(requests: &Mutex<Vec<(String, Value)>>) -> Vec<String> {
        requests
            .lock()
            .unwrap()
            .iter()
            .map(|(method, _)| method.clone())
            .collect()
    }

    /// Spawned cleanup runs when the test yields; give it long enough to finish.
    async fn let_spawned_work_finish() {
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
    }

    fn lost_connections() -> [ClientError; 2] {
        [
            ClientError::Closed {
                code: None,
                reason: None,
            },
            ClientError::Transport("connection reset".to_owned()),
        ]
    }

    fn refused(message: &str) -> ClientError {
        ClientError::Protocol(ProtocolError::internal(message))
    }

    /// The daemon keeps the command and its output for whoever repeats the start.
    #[tokio::test(flavor = "current_thread")]
    async fn a_lost_connection_leaves_the_command_alone_wherever_it_happens() {
        let running = || {
            read_response(
                json!([{"offset": 0, "stream": "stdout", "data": "b2sK"}]),
                "running",
                3,
                3,
            )
        };
        for answered in [0, 1] {
            for lost in lost_connections() {
                let mut replies = vec![started(running())];
                replies.truncate(answered);
                replies.push(Err(lost));
                let (client, requests) = over_a_failing_connection(replies, released());

                let error = executor(client)
                    .run_process(ProcessRequest::argv(["./deploy.sh"]))
                    .await
                    .expect_err("whoever called has to repeat the start");
                let_spawned_work_finish().await;

                assert!(
                    matches!(error, ProcessError::ConnectionLost { .. }),
                    "after {answered} answers: {error}"
                );
                let methods = methods(&requests);
                assert_eq!(methods.len(), answered + 1, "{methods:?}");
                assert!(!methods.contains(&"process/terminate".to_owned()));
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn only_a_call_that_did_nothing_but_read_can_be_repeated() {
        let read = || ContinueProcessRequest::wait(ProcessHandle::new("cmd-1"), Some(0));
        for (request, acts) in [
            (read(), None),
            (
                ContinueProcessRequest {
                    input: Some(Vec::new()),
                    ..read()
                },
                None,
            ),
            (
                ContinueProcessRequest {
                    input: Some(b"y\n".to_vec()),
                    ..read()
                },
                Some(json!({"acceptedBytes": 2})),
            ),
            (
                ContinueProcessRequest {
                    close_stdin: true,
                    ..read()
                },
                Some(json!({"acceptedBytes": 0})),
            ),
            (
                ContinueProcessRequest {
                    signal: Some(ProcessSignal::Interrupt),
                    ..read()
                },
                Some(json!({"running": true})),
            ),
        ] {
            for lost in lost_connections() {
                let replies = acts.clone().map(Ok).into_iter().chain([Err(lost)]);
                let (client, requests) = over_a_failing_connection(replies, released());
                let error = executor(client)
                    .continue_process(request.clone())
                    .await
                    .unwrap_err();
                assert_eq!(
                    matches!(error, ProcessError::ConnectionLost { .. }),
                    acts.is_none(),
                    "{request:?}: {error}"
                );
                assert_eq!(methods(&requests).last().unwrap(), "process/read");
            }
        }
    }

    /// A change may have been made before the connection broke, so the model has to
    /// look. A read is simply made again by whoever called.
    #[tokio::test(flavor = "current_thread")]
    async fn a_file_tool_that_only_reads_can_be_repeated_after_a_lost_connection() {
        use crate::{
            builtin::{BuiltinTool, BuiltinToolOperation},
            runtime::{InlineToolRuntime, ToolCatalog, ToolTarget},
        };
        let target = ToolTarget::api_kind(harness::ProviderApiKind::OpenAiCompletions);
        for (operation, arguments, repeatable) in [
            (
                BuiltinToolOperation::ReadFile,
                json!({"path": "a.txt"}),
                true,
            ),
            (BuiltinToolOperation::ListDir, json!({"path": "."}), true),
            (BuiltinToolOperation::Grep, json!({"pattern": "a"}), true),
            (BuiltinToolOperation::Glob, json!({"pattern": "*"}), true),
            (
                BuiltinToolOperation::WriteFile,
                json!({"path": "a.txt", "content": "a"}),
                false,
            ),
            (
                BuiltinToolOperation::ApplyPatch,
                json!({"patch": "*** Begin Patch\n*** Delete File: a.txt\n*** End Patch"}),
                false,
            ),
        ] {
            for lost in lost_connections() {
                let blobs = Arc::new(InMemoryBlobStore::new());
                let (client, _) =
                    over_a_failing_connection(std::iter::repeat_n(Err(lost), 4), released());
                let (_, environment) =
                    RemoteEnvironmentConnection::new(client).into_contexts(blobs.clone());
                let tool = BuiltinTool::environment_canonical(operation);
                let call = harness::ToolInvocationRequest {
                    builtin: Some(harness::BuiltinToolCallRuntime {
                        spec: harness::BuiltinToolSpec {
                            settings: json!({"presentation": "canonical"}),
                        },
                        model: harness::ModelSelection {
                            api_kind: harness::ProviderApiKind::OpenAiCompletions,
                            provider_id: "openai".to_owned(),
                            model: "test-model".to_owned(),
                        },
                    }),
                    call_id: harness::ToolCallId::new("call-1"),
                    tool_id: Some(harness::ToolId::new(tool.logical_id())),
                    tool_name: tool.name(&target),
                    arguments_ref: blobs
                        .put_bytes(serde_json::to_vec(&arguments).unwrap())
                        .await
                        .unwrap(),
                    workflow_tool: None,
                    promise_control: None,
                    remote_mcp: None,
                    commands: Vec::new(),
                };

                let result = InlineToolRuntime::with_environment(environment, ToolCatalog::new())
                    .invoke_call(&call)
                    .await;

                match result {
                    Err(harness::CoreAgentIoError::Retryable { .. }) if repeatable => {}
                    Ok(result) if !repeatable => {
                        assert_eq!(result.status, harness::ToolCallStatus::Failed);
                        let error = blobs.read_text(&result.error_ref.unwrap()).await.unwrap();
                        assert!(
                            error.contains("was lost before it answered"),
                            "{operation:?}: {error}"
                        );
                    }
                    other => panic!("{operation:?}: {other:?}"),
                }
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_read_refused_by_the_daemon_stops_the_command_before_returning() {
        // An earlier daemon can also refuse the first read, after its start.
        let replies = [
            started(read_response(json!([]), "running", 0, 0)),
            Err(refused("read failed")),
            Ok(json!({"running": true})),
        ];
        let (client, requests) = over_a_failing_connection(replies, released());

        let error = executor(client)
            .run_process(ProcessRequest::argv(["./deploy.sh"]))
            .await
            .expect_err("a refused read is a failure");

        assert!(matches!(error, ProcessError::Failed { .. }));
        // Checked with no yield: the caller may close the connection right after.
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3, "{requests:?}");
        let (method, terminate) = requests.last().unwrap();
        assert_eq!(method, "process/terminate");
        assert_eq!(terminate["signal"], "terminate");
        assert_eq!(terminate["processId"], requests[0].1["processId"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_start_and_a_finished_command_send_no_terminate() {
        let (client, requests) =
            over_a_failing_connection([Err(refused("spawn failed"))], released());
        executor(client)
            .run_process(ProcessRequest::argv(["./deploy.sh"]))
            .await
            .expect_err("the start failed");
        let_spawned_work_finish().await;
        assert_eq!(methods(&requests), ["process/start"]);

        let (client, requests) = over_a_failing_connection(
            [started(read_response(json!([]), "exited", 0, 0))],
            released(),
        );
        executor(client)
            .run_process(ProcessRequest::argv(["true"]))
            .await
            .unwrap();
        let_spawned_work_finish().await;
        assert_eq!(methods(&requests), ["process/start"]);
    }

    /// Runs `process` until its start is on its way, and drops the call.
    async fn abandon_during_the_start(process: &RemoteProcessExecutor) {
        let mut call = Box::pin(process.run_process(ProcessRequest::argv(["./deploy.sh"])));
        assert!(
            tokio::time::timeout(Duration::from_millis(5), &mut call)
                .await
                .is_err()
        );
    }

    /// The answer to a start waits for the command, so stopping it must not wait for
    /// that answer.
    #[tokio::test(flavor = "current_thread")]
    async fn a_call_dropped_during_its_start_is_terminated_while_the_start_is_unanswered() {
        let unanswered = Arc::new(tokio::sync::Semaphore::new(0));
        let (client, requests) = over_a_failing_connection(
            [
                Err(ClientError::Protocol(ProtocolError::not_found("overtook"))),
                Ok(json!({"running": true})),
            ],
            unanswered,
        );
        abandon_during_the_start(&executor(client)).await;

        tokio::time::sleep(ABANDONED_PROCESS_RETRY_INTERVAL * 4).await;
        assert_eq!(
            methods(&requests),
            ["process/start", "process/terminate", "process/terminate"],
            "one that found nothing is repeated, one that found the command is not"
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests[2].1["processId"], requests[0].1["processId"]);
    }

    /// The dropped call can be an earlier attempt, and a later one already has the
    /// command. Only the wait ends, because it occupies the connection.
    #[tokio::test(flavor = "current_thread")]
    async fn a_dropped_call_leaves_a_command_alone_that_its_caller_named() {
        let unanswered = Arc::new(tokio::sync::Semaphore::new(0));
        let (client, requests) = over_a_failing_connection([], unanswered.clone());
        let holders = Arc::strong_count(&unanswered);
        let process = executor(client);
        let mut call = Box::pin(process.run_process(ProcessRequest {
            process_id: Some("cmd-1".to_owned()),
            ..ProcessRequest::argv(["./deploy.sh"])
        }));
        assert!(
            tokio::time::timeout(Duration::from_millis(5), &mut call)
                .await
                .is_err()
        );
        assert_eq!(Arc::strong_count(&unanswered), holders + 1, "it waits");

        drop(call);
        tokio::time::sleep(ABANDONED_PROCESS_RETRY_INTERVAL * 4).await;

        assert_eq!(methods(&requests), ["process/start"]);
        assert_eq!(Arc::strong_count(&unanswered), holders, "the wait is over");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_call_dropped_before_its_start_failed_has_nothing_left_to_terminate() {
        let release_start = Arc::new(tokio::sync::Semaphore::new(0));
        let (client, requests) = over_a_failing_connection(
            [
                Err(ClientError::Protocol(ProtocolError::not_found("overtook"))),
                Err(refused("spawn failed")),
            ],
            release_start.clone(),
        );
        abandon_during_the_start(&executor(client)).await;
        let_spawned_work_finish().await;

        release_start.add_permits(1);
        tokio::time::sleep(ABANDONED_PROCESS_RETRY_INTERVAL * 4).await;
        assert_eq!(methods(&requests), ["process/start", "process/terminate"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_finished_command_shows_head_and_tail_of_large_output() {
        let page = |offset: u64, text: &str| {
            let mut page = read_response(
                json!([{
                    "offset": offset,
                    "stream": "stdout",
                    "data": ByteChunk::from(text.as_bytes().to_vec())
                }]),
                "exited",
                offset + text.len() as u64,
                100,
            );
            page["exit"] = json!({"kind": "code", "code": 1});
            page
        };
        let mut replies = vec![started(page(0, "hhhhhhhh"))];
        replies.push(Ok(page(96, "tttt")));
        let (client, script) = scripted(all(), replies);
        let output = executor(client)
            .run_process(ProcessRequest {
                max_output_bytes: Some(8),
                ..ProcessRequest::argv(["make"])
            })
            .await
            .unwrap();

        assert_eq!(output.status, ProcessStatus::Failed);
        assert_eq!(output.exit_code, Some(1));
        assert_eq!(output.handle, None);
        assert_eq!(output.stdout.bytes, b"hhhhtttt");
        assert_eq!(output.stdout.omitted_at, Some(4));
        assert_eq!(output.omitted_bytes, 92);
        let sent = sent(&script);
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent.last().unwrap().1["tailBytes"],
            4,
            "the end of the output is read"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_end_of_a_command_is_read_from_the_cursor_and_leaves_it_there() {
        let (client, script) = scripted(
            all(),
            [
                Ok(read_response(json!([]), "running", 3, 9)),
                Ok(read_response(json!([]), "exited", 3, 13)),
                Ok(read_response(
                    json!([{"offset": 3, "stream": "stdout", "data": "ZG9uZQo="}]),
                    "exited",
                    8,
                    13,
                )),
                Ok(read_response(
                    json!([{"offset": 8, "stream": "stdout", "data": "ZG9uZQo="}]),
                    "exited",
                    13,
                    13,
                )),
            ],
        );
        let process = executor(client);
        let id = ProcessId::new("cmd-1").unwrap();
        assert_eq!(process.finished_output(&id, 1024).await.unwrap(), None);
        let output = process
            .finished_output(&id, 1024)
            .await
            .unwrap()
            .expect("it ended");
        assert_eq!(output.status, ProcessStatus::Succeeded);
        assert_eq!(output.handle, None);
        assert_eq!(output.stdout.bytes, b"done\ndone\n");

        let sent = sent(&script);
        for look in &sent[..2] {
            assert_eq!(look.1["maxBytes"], 0, "a look that takes nothing");
            assert!(look.1.get("after").is_none());
        }
        assert_eq!(
            sent[2].1["after"], 3,
            "what was read before is not repeated"
        );
        assert_eq!(sent[3].1["after"], 8);
        assert!(sent.iter().all(|(_, params)| params.get("ack").is_none()));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handles_map_not_found_input_closed_and_signals() {
        let (client, script) = scripted(
            all(),
            [
                Ok(json!({"running": true})),
                Ok({
                    let mut response = read_response(json!([]), "exited", 0, 0);
                    response["exit"] = json!({"kind": "signal", "signal": "SIGKILL"});
                    response["stoppedBy"] = json!("kill");
                    response
                }),
                Err(ProtocolError::failed_precondition(
                    PreconditionReason::InputClosed,
                    "no input",
                )),
                Err(ProtocolError::not_found("unknown process")),
            ],
        );
        let process = executor(client);
        let continue_with = |input: Option<&[u8]>, signal| ContinueProcessRequest {
            handle: ProcessHandle::new("proc-9"),
            input: input.map(<[u8]>::to_vec),
            close_stdin: false,
            signal,
            wait_ms: Some(0),
            max_output_bytes: None,
            series_id: None,
        };

        let killed = process
            .continue_process(continue_with(None, Some(ProcessSignal::Kill)))
            .await
            .unwrap();
        assert_eq!(killed.status, ProcessStatus::Killed);
        assert_eq!(killed.handle, None);
        assert!(matches!(
            process
                .continue_process(continue_with(Some(b"x"), None))
                .await,
            Err(ProcessError::StdinClosed { .. })
        ));
        assert!(matches!(
            process
                .continue_process(continue_with(Some(b"x"), None))
                .await,
            Err(ProcessError::UnknownHandle { .. })
        ));
        assert_eq!(sent(&script)[0].1["signal"], "kill");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capability_facts_gate_the_adapters() {
        let (client, script) = scripted(json!({"filesystem": {}, "process": {}}), []);
        let connection =
            RemoteEnvironmentConnection::new(client).with_cwd(FsPath::new("/workspace").unwrap());
        let process = connection.process_executor().unwrap();
        assert!(matches!(
            process
                .run_process(ProcessRequest {
                    tty: true,
                    ..ProcessRequest::argv(["vim"])
                })
                .await,
            Err(ProcessError::Unsupported { .. })
        ));
        assert!(script.sent.lock().unwrap().is_empty(), "nothing was sent");

        let (fs_ctx, env_ctx) = connection.into_contexts(Arc::new(InMemoryBlobStore::new()));
        assert_eq!(fs_ctx.fs.access_policy(), FileAccessPolicy::FullReadOnly);
        assert_eq!(fs_ctx.fs_cwd, Some(FsPath::new("/workspace").unwrap()));
        assert!(env_ctx.filesystem.is_some());

        let (client, _) = scripted(json!({}), []);
        let (_, none) = RemoteEnvironmentConnection::new(client)
            .into_contexts(Arc::new(InMemoryBlobStore::new()));
        assert!(none.filesystem.is_none() && none.process.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn process_executors_use_distinct_process_id_prefixes() {
        let exited = || [started(read_response(json!([]), "exited", 0, 0))];
        let (client_a, sent_a) = scripted(all(), exited());
        let (client_b, sent_b) = scripted(all(), exited());
        for client in [client_a, client_b] {
            executor(client)
                .run_process(ProcessRequest::argv(["true"]))
                .await
                .unwrap();
        }
        let id_a = sent(&sent_a)[0].1["processId"].clone();
        let id_b = sent(&sent_b)[0].1["processId"].clone();
        assert_ne!(id_a, id_b);
        assert!(id_a.as_str().unwrap().starts_with("proc-"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn existing_file_tools_work_through_remote_context() {
        let (client, script) = scripted(
            all(),
            [
                Ok(json!({})),
                Ok(json!({"version": "v1"})),
                Ok(json!({"data": "aGVsbG8K", "fileSize": 6, "version": "v1"})),
            ],
        );
        let connection =
            RemoteEnvironmentConnection::new(client).with_cwd(FsPath::new("/workspace").unwrap());
        let (fs_ctx, _env_ctx) = connection.into_contexts(Arc::new(InMemoryBlobStore::new()));

        let write = invoke_write_file(
            &fs_ctx,
            WriteFileArgs {
                path: FsPath::new("nested/file.txt").unwrap().into(),
                content: Some("hello\n".to_owned()),
                content_ref: None,
            },
        )
        .await
        .unwrap();
        let read = invoke_read_file(
            &fs_ctx,
            ReadFileArgs {
                path: FsPath::new("nested/file.txt").unwrap().into(),
                offset: None,
                limit: None,
                revision: None,
            },
        )
        .await
        .unwrap();

        assert_eq!(
            write.resolved_path,
            FsPath::new("/workspace/nested/file.txt").unwrap()
        );
        assert_eq!(read.text, "hello");
        let sent = sent(&script);
        assert_eq!(sent[0].0, "fs/createDirectory");
        assert_eq!(sent[0].1["path"], "/workspace/nested");
        assert_eq!(sent[1].0, "fs/writeFile");
        assert_eq!(sent[2].0, "fs/readFile");
        assert_eq!(sent[2].1["path"], "/workspace/nested/file.txt");
    }

    #[test]
    fn split_output_places_the_omission_marker_before_the_tail() {
        let chunk = |offset: u64, stream: OutputStream, text: &str| OutputChunk {
            offset,
            stream,
            data: text.as_bytes().to_vec().into(),
        };
        let shown = ShownOutput::from_pages(
            OutputPage {
                chunks: vec![
                    chunk(0, OutputStream::Stdout, "head"),
                    chunk(4, OutputStream::Stderr, "warn"),
                ],
                next: 8,
                end: 60,
                gaps: vec![],
            },
            Some(OutputPage {
                chunks: vec![chunk(56, OutputStream::Stdout, "tail")],
                next: 60,
                end: 60,
                gaps: vec![],
            }),
        );
        let (stdout, stderr) = split_output(&shown);
        assert_eq!(stdout.bytes, b"headtail");
        assert_eq!(stdout.omitted_at, Some(4));
        assert_eq!(stderr.omitted_at, None);
        assert_eq!(shown.omitted_bytes(), 48);
    }
}
