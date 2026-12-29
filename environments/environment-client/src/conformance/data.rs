//! Data-plane conformance: drives any environment data server through
//! [`DataClient`] and checks the contract envd implements.
//!
//! The suite checks, against the wire and not through tool adapters:
//!
//! - the `initialize` response: plane, version, ceilings and capability
//!   families;
//! - `fs/*`: staged writes with `create` and `ifMatch` preconditions and a
//!   returned version, ranged reads with `fileSize` and `truncated`,
//!   ceilings refused as `invalidParams`, `fs/rename` without overwrite,
//!   files in parts with repetitions, digests on request,
//!   paged `fs/readDirectory`, `fs/remove` preconditions, typed `notFound`
//!   and confinement errors, the shared pattern grammar of
//!   `fs/globFiles` and `fs/searchText`, and per-root `fs/scan` results;
//! - confinement of symlinks (when the `process` family can create them):
//!   an in-root link is followed, a link that leaves the root is refused
//!   with `permissionDenied {outsideRoot}`;
//! - `process/*` (when the family is present): settled exits with codes and
//!   named signals, start-time input larger than a pipe buffer, tail reads,
//!   duplicate ids refused before anything runs, unknown handles as
//!   `notFound`, and graceful `terminate`;
//! - a start that fails, with the reason;
//! - a start with its first read, which can be repeated and runs the command
//!   once, and a wait for several processes that reads none of them;
//! - a series of cursor reads that begins again and gets the same output;
//! - secrets (when the `process` family is present): one delivered as a
//!   value is masked in the output; with `capabilities.secrets.file` one
//!   delivered as a file has a stable path, the exact content and a final
//!   line break, and is removed once `secretFiles` no longer names it;
//!   deliveries that are not advertised are `capabilityUnavailable`, and an
//!   encoded value that is not a file is `invalidParams`;
//! - `folder/*` when advertised: a sync in both directions with its contents,
//!   its fences, a change that is refused, a command that waits for a state,
//!   and a folder that is gone.
//!
//! The suite works in a fresh directory below `work_directory` and removes
//! it at the end. It also removes the secret files of the environment, because
//! the last check names none. Command fixtures use `/bin/sh` on POSIX or native Windows
//! PowerShell on Windows, selected from the remote path convention. Windows
//! symlink checks require the test account's symlink creation privilege.
//!
//! ```no_run
//! # async fn example(client: environment_client::DataClient) {
//! use environment_client::conformance::data::{DataConformance, run};
//!
//! let work = environment_protocol::paths::EnvironmentPath::new("/workspace").unwrap();
//! run(&DataConformance::new(client, work)).await.into_result().expect("data plane conforms");
//! # }
//! ```

use std::{
    collections::BTreeMap,
    fmt,
    future::Future,
    time::{Duration, Instant},
};

use crate::{ClientError, DataClient};
use environment_protocol::{
    ENVD_PROTOCOL_VERSION,
    bytes::ByteChunk,
    data::{
        exec::{CommandSpec, ExecInput, ExecState, ExitStatus, ReturnOn, StoppedBy},
        fs::{
            CreateDirectoryParams, FileKind, FilePart, GetMetadataParams, GlobFilesLimits,
            GlobFilesParams, ReadDirectoryParams, ReadFileParams, RemoveParams, RenameParams,
            SearchTextLimits, SearchTextParams, TreeFilter, WriteCondition, WriteFileParams,
            WriteFileResponse,
        },
        handshake::InitializeResponse,
        idle::GetIdleParams,
        process::{
            FirstRead, ProcessSignal, ProcessWaitEntry, ReadProcessParams, ReadProcessResponse,
            StartProcessParams, TerminateProcessParams, WaitProcessesParams, WriteProcessParams,
        },
        scan::{ScanLimits, ScanParams, ScanRoot, ScanRootResult},
        secret::{SecretDelivery, SecretEncoding, SecretVariable},
    },
    error::{
        Capability, ErrorData, PermissionReason, PreconditionReason, ProtocolErrorKind,
        StartFailure,
    },
    handshake::Plane,
    ids::ProcessId,
    limits::MIN_CONCURRENT_REQUESTS,
    paths::{ContentDigest, EnvironmentPath, PathConvention, TreePath},
};
use thiserror::Error;

mod folders;

/// What to run the suite against.
#[derive(Clone)]
pub struct DataConformance {
    /// An initialized connection to the server under test.
    pub client: DataClient,
    /// An existing, writable directory inside the filesystem root.
    pub work_directory: EnvironmentPath,
    /// A path outside the server's filesystem root, when the root is
    /// narrowed; checks that it is refused with `permissionDenied`.
    pub outside_root: Option<EnvironmentPath>,
    /// Bound on waiting for a command to exit. Default 30 s.
    pub command_timeout: Duration,
}

impl DataConformance {
    pub fn new(client: DataClient, work_directory: EnvironmentPath) -> Self {
        Self {
            client,
            work_directory,
            outside_root: None,
            command_timeout: Duration::from_secs(30),
        }
    }
}

impl fmt::Debug for DataConformance {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DataConformance")
            .field("work_directory", &self.work_directory)
            .field("outside_root", &self.outside_root)
            .finish_non_exhaustive()
    }
}

/// The outcome of one check.
#[derive(Clone, Debug)]
pub struct CheckResult {
    /// Stable check name, such as `fs.writeFile.preconditions`.
    pub name: &'static str,
    /// Why the check failed.
    pub failure: Option<String>,
}

/// Every check that ran, in order.
#[derive(Clone, Debug, Default)]
pub struct DataConformanceReport {
    pub checks: Vec<CheckResult>,
}

impl DataConformanceReport {
    pub fn passed(&self) -> bool {
        self.checks.iter().all(|check| check.failure.is_none())
    }

    pub fn failures(&self) -> impl Iterator<Item = &CheckResult> {
        self.checks.iter().filter(|check| check.failure.is_some())
    }

    /// `Ok` when every check passed.
    pub fn into_result(self) -> Result<Self, DataConformanceFailure> {
        if self.passed() {
            Ok(self)
        } else {
            Err(DataConformanceFailure(self))
        }
    }
}

/// A report with at least one failed check.
#[derive(Clone, Debug, Error)]
pub struct DataConformanceFailure(pub DataConformanceReport);

impl fmt::Display for DataConformanceFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "data conformance failed:")?;
        for check in self.0.failures() {
            write!(
                formatter,
                "\n- {}: {}",
                check.name,
                check.failure.as_deref().unwrap_or_default()
            )?;
        }
        Ok(())
    }
}

type Check = Result<(), String>;

/// The variable that holds a secret of the suite.
const SECRET: &str = "CONFORMANCE_SECRET";

/// Run every check that the server's capability families allow.
pub async fn run(suite: &DataConformance) -> DataConformanceReport {
    let mut report = DataConformanceReport::default();
    let initialized = suite.client.initialize_response().clone();
    let handshake = check_initialize(&initialized);
    let handshake_failed = handshake.is_err();
    record(&mut report, "initialize", handshake);
    if handshake_failed {
        return report;
    }
    record(
        &mut report,
        "env.getIdle",
        call(suite.client.get_idle(&GetIdleParams {}))
            .await
            .map(drop),
    );

    let work = match prepare(suite).await {
        Ok(work) => work,
        Err(failure) => {
            record(&mut report, "fs.prepare", Err(failure));
            return report;
        }
    };
    let context = Context {
        client: &suite.client,
        initialized: &initialized,
        work: &work,
        timeout: suite.command_timeout,
    };
    record(
        &mut report,
        "fs.writeFile.preconditions",
        context.write_preconditions().await,
    );
    record(
        &mut report,
        "fs.readFile.range",
        context.ranged_reads().await,
    );
    record(
        &mut report,
        "fs.readFile.notRegular",
        context.reads_refuse_directories().await,
    );
    record(&mut report, "fs.rename", context.rename().await);
    record(
        &mut report,
        "fs.readDirectory.paging",
        context.directory_paging().await,
    );
    record(
        &mut report,
        "fs.writeFile.partsAndDigest",
        context.parts_and_digest().await,
    );
    record(&mut report, "fs.remove", context.remove().await);
    record(
        &mut report,
        "fs.errors",
        context.errors(suite.outside_root.as_ref()).await,
    );
    record(
        &mut report,
        "fs.globFiles.grammar",
        context.glob_grammar().await,
    );
    record(&mut report, "fs.searchText", context.search().await);
    record(&mut report, "fs.scan.perRoot", context.scan().await);
    if initialized.capabilities.folder.is_some() {
        record(&mut report, "folder.sync", context.folders().await);
    } else {
        record(
            &mut report,
            "folder.unavailable",
            context.no_folders().await,
        );
    }
    if initialized.capabilities.process.is_some() {
        record(
            &mut report,
            "fs.confinement.symlinks",
            context
                .symlink_confinement(suite.outside_root.as_ref())
                .await,
        );
        record(&mut report, "process.exit", context.process_exit().await);
        record(
            &mut report,
            "process.signal",
            context.process_signal().await,
        );
        record(
            &mut report,
            "process.largeInput",
            context.process_large_input().await,
        );
        record(
            &mut report,
            "process.duplicateId",
            context.process_duplicate_id().await,
        );
        record(
            &mut report,
            "process.startRead",
            context.process_start_read().await,
        );
        record(
            &mut report,
            "process.readSeries",
            context.process_read_series().await,
        );
        record(&mut report, "process.wait", context.process_wait().await);
        record(
            &mut report,
            "process.startFailure",
            context.process_start_failure().await,
        );
        record(
            &mut report,
            "process.unknown",
            context.process_unknown().await,
        );
        record(
            &mut report,
            "process.terminate",
            context.process_terminate().await,
        );
        record(&mut report, "secrets.value", context.secret_value().await);
        record(
            &mut report,
            "secrets.refused",
            context.secrets_refused().await,
        );
        if initialized
            .capabilities
            .secrets
            .as_ref()
            .is_some_and(|secrets| secrets.file)
        {
            record(&mut report, "secrets.file", context.secret_file().await);
        }
    }
    record(
        &mut report,
        "fs.cleanup",
        call(suite.client.remove(&RemoveParams {
            path: work,
            recursive: true,
            force: true,
        }))
        .await
        .map(drop),
    );
    report
}

fn record(report: &mut DataConformanceReport, name: &'static str, outcome: Check) {
    report.checks.push(CheckResult {
        name,
        failure: outcome.err(),
    });
}

fn check_initialize(initialized: &InitializeResponse) -> Check {
    ensure(
        initialized.plane == Plane::Data,
        "initialize did not name the data plane",
    )?;
    ensure(
        initialized.protocol_version == ENVD_PROTOCOL_VERSION,
        format!(
            "protocolVersion {} differs from {ENVD_PROTOCOL_VERSION}",
            initialized.protocol_version
        ),
    )?;
    ensure(
        initialized.limits.max_concurrent_requests >= MIN_CONCURRENT_REQUESTS,
        "maxConcurrentRequests is below the protocol minimum",
    )?;
    let filesystem = initialized
        .capabilities
        .filesystem
        .as_ref()
        .ok_or("the suite needs the filesystem family")?;
    ensure(filesystem.write, "the suite needs a writable filesystem")
}

async fn prepare(suite: &DataConformance) -> Result<EnvironmentPath, String> {
    let work = join(
        &suite.work_directory,
        &format!("conformance-{}", uuid::Uuid::new_v4().simple()),
    )?;
    call(suite.client.create_directory(&CreateDirectoryParams {
        path: work.clone(),
        recursive: false,
    }))
    .await?;
    Ok(work)
}

struct Context<'a> {
    client: &'a DataClient,
    initialized: &'a InitializeResponse,
    work: &'a EnvironmentPath,
    timeout: Duration,
}

impl Context<'_> {
    fn script<'a>(&self, posix: &'a str, windows: &'a str) -> &'a str {
        if self.work.convention() == PathConvention::Windows {
            windows
        } else {
            posix
        }
    }

    fn quote(&self, path: &EnvironmentPath) -> String {
        if path.convention() == PathConvention::Windows {
            format!("'{}'", path.to_native().replace('\'', "''"))
        } else {
            format!("'{}'", path.as_str().replace('\'', "'\"'\"'"))
        }
    }
    fn path(&self, relative: &str) -> Result<EnvironmentPath, String> {
        let tree = TreePath::new(relative).map_err(|error| error.to_string())?;
        self.work.join(&tree).map_err(|error| error.to_string())
    }

    async fn write(&self, relative: &str, data: &[u8]) -> Result<WriteFileResponse, String> {
        call(self.client.write_file(&WriteFileParams {
            path: self.path(relative)?,
            data: ByteChunk::from(data),
            part: None,
            create: WriteCondition::Always,
            if_match: None,
            executable: false,
        }))
        .await
    }

    async fn mkdir(&self, relative: &str) -> Check {
        call(self.client.create_directory(&CreateDirectoryParams {
            path: self.path(relative)?,
            recursive: true,
        }))
        .await
        .map(drop)
    }

    async fn write_preconditions(&self) -> Check {
        let path = self.path("precondition.txt")?;
        let written = self.write("precondition.txt", b"one").await?;
        let read = call(self.client.read_file(&ReadFileParams {
            path: path.clone(),
            offset: 0,
            max_bytes: 16,
        }))
        .await?;
        ensure(
            Some(read.version) == written.version,
            "a read after a write reports a different version",
        )?;
        let absent = self
            .client
            .write_file(&WriteFileParams {
                path: path.clone(),
                data: ByteChunk::from(&b"two"[..]),
                part: None,
                create: WriteCondition::IfAbsent,
                if_match: None,
                executable: false,
            })
            .await;
        expect_precondition(absent, PreconditionReason::CreateCondition)?;
        let rewritten = call(self.client.write_file(&WriteFileParams {
            path: path.clone(),
            data: ByteChunk::from(&b"two"[..]),
            part: None,
            create: WriteCondition::IfPresent,
            if_match: written.version.clone(),
            executable: false,
        }))
        .await?;
        ensure(
            rewritten.version != written.version,
            "a changed file kept its version",
        )?;
        let stale = self
            .client
            .write_file(&WriteFileParams {
                path,
                data: ByteChunk::from(&b"three"[..]),
                part: None,
                create: WriteCondition::Always,
                if_match: written.version,
                executable: false,
            })
            .await;
        expect_precondition(stale, PreconditionReason::IfMatchFailed)
    }

    /// A file that is sent in parts and with repetitions, and its digest.
    async fn parts_and_digest(&self) -> Check {
        let content = b"\0binary content\xff".as_slice();
        let path = self.path("parts ü.bin")?;
        let digest = "sha256:4932eb810e37e68ac95ecd0927503205c129c4f171c3b870affd20d23ae427fd";
        let digest = ContentDigest::parse(digest).expect("a digest");
        let send = async |offset: usize, end: usize| {
            call(self.client.write_file(&WriteFileParams {
                path: path.clone(),
                data: ByteChunk::from(&content[offset..end]),
                part: Some(FilePart {
                    digest,
                    size_bytes: content.len() as u64,
                    offset: offset as u64,
                }),
                create: WriteCondition::Always,
                if_match: None,
                executable: false,
            }))
            .await
        };
        for (offset, end, received) in [(0, 5, 5), (0, 5, 5), (9, 12, 5)] {
            let answer = send(offset, end).await?;
            ensure(
                answer.version.is_none() && answer.received_bytes == Some(received),
                format!("a part from {offset} to {end} was answered with {answer:?}"),
            )?;
        }
        let early = self
            .client
            .read_file(&ReadFileParams {
                path: path.clone(),
                offset: 0,
                max_bytes: 1,
            })
            .await;
        ensure(early.is_err(), "an incomplete file is there already")?;
        let last = send(5, content.len()).await?;
        ensure(
            last.version.is_some() && last.received_bytes.is_none(),
            format!("the last part was answered with {last:?}"),
        )?;
        let described = call(self.client.get_metadata(&GetMetadataParams {
            path: path.clone(),
            follow_symlinks: false,
            include_digest: true,
        }))
        .await?;
        ensure(
            described.digest == Some(digest) && Some(described.metadata.version) == last.version,
            "fs/getMetadata does not describe what was written",
        )
    }

    async fn ranged_reads(&self) -> Check {
        self.write("range.txt", b"0123456789").await?;
        let path = self.path("range.txt")?;
        let middle = call(self.client.read_file(&ReadFileParams {
            path: path.clone(),
            offset: 2,
            max_bytes: 3,
        }))
        .await?;
        ensure(
            middle.data.as_slice() == b"234",
            "offset and maxBytes select the range",
        )?;
        ensure(middle.file_size == 10, "fileSize is the whole file's size")?;
        ensure(
            middle.truncated,
            "truncated is set when bytes follow the range",
        )?;
        let end = call(self.client.read_file(&ReadFileParams {
            path: path.clone(),
            offset: 7,
            max_bytes: 10,
        }))
        .await?;
        ensure(
            end.data.as_slice() == b"789" && !end.truncated,
            "a range reaching the end is not truncated",
        )?;
        let ceiling = self.initialized.limits.filesystem.max_read_file_bytes;
        let above = self
            .client
            .read_file(&ReadFileParams {
                path,
                offset: 0,
                max_bytes: ceiling + 1,
            })
            .await;
        match above {
            Err(error) => match error.protocol_error().map(|error| &error.data) {
                Some(ErrorData::InvalidParams {
                    ceiling: Some(reported),
                    ..
                }) if *reported == ceiling => Ok(()),
                _ => Err(format!("maxBytes above the ceiling answered {error}")),
            },
            Ok(_) => Err("maxBytes above the ceiling was accepted, not refused".into()),
        }
    }

    async fn reads_refuse_directories(&self) -> Check {
        self.mkdir("directory").await?;
        let read = self
            .client
            .read_file(&ReadFileParams {
                path: self.path("directory")?,
                offset: 0,
                max_bytes: 16,
            })
            .await;
        match read {
            Err(error)
                if matches!(
                    error.protocol_error().map(|error| &error.data),
                    Some(ErrorData::FailedPrecondition {
                        reason: PreconditionReason::IsDirectory
                            | PreconditionReason::NotRegularFile
                    })
                ) =>
            {
                Ok(())
            }
            other => Err(format!("reading a directory answered {other:?}")),
        }
    }

    async fn rename(&self) -> Check {
        self.write("rename-a.txt", b"a").await?;
        self.write("rename-b.txt", b"b").await?;
        let rename = |source: &str, destination: &str, overwrite| {
            Ok::<_, String>(RenameParams {
                source: self.path(source)?,
                destination: self.path(destination)?,
                overwrite,
                if_match: None,
            })
        };
        expect_kind(
            self.client
                .rename(&rename("rename-a.txt", "rename-b.txt", false)?)
                .await,
            ProtocolErrorKind::AlreadyExists,
        )?;
        call(
            self.client
                .rename(&rename("rename-a.txt", "rename-c.txt", false)?),
        )
        .await?;
        expect_kind(
            self.client
                .rename(&rename("rename-a.txt", "rename-d.txt", false)?)
                .await,
            ProtocolErrorKind::NotFound,
        )?;
        let moved = call(self.client.read_file(&ReadFileParams {
            path: self.path("rename-c.txt")?,
            offset: 0,
            max_bytes: 16,
        }))
        .await?;
        ensure(
            moved.data.as_slice() == b"a",
            "rename did not move the content",
        )
    }

    async fn directory_paging(&self) -> Check {
        self.mkdir("listing").await?;
        for name in ["c", "a", "b"] {
            self.write(&format!("listing/{name}"), b"").await?;
        }
        let mut names = Vec::new();
        let mut cursor = None;
        for _ in 0..5 {
            let page = call(self.client.read_directory(&ReadDirectoryParams {
                path: self.path("listing")?,
                limit: 1,
                cursor,
            }))
            .await?;
            ensure(page.entries.len() <= 1, "a page exceeded its limit")?;
            names.extend(
                page.entries
                    .into_iter()
                    .map(|entry| entry.name.as_str().to_owned()),
            );
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        ensure(
            names == ["a", "b", "c"],
            format!("paged listing returned {names:?}, not the names in order"),
        )
    }

    async fn remove(&self) -> Check {
        self.mkdir("removal").await?;
        self.write("removal/file", b"x").await?;
        let remove = |recursive, force, relative: &str| {
            Ok::<_, String>(RemoveParams {
                path: self.path(relative)?,
                recursive,
                force,
            })
        };
        expect_precondition(
            self.client.remove(&remove(false, false, "removal")?).await,
            PreconditionReason::NotEmpty,
        )?;
        call(self.client.remove(&remove(true, false, "removal")?)).await?;
        call(self.client.remove(&remove(false, true, "removal")?)).await?;
        expect_kind(
            self.client.remove(&remove(false, false, "removal")?).await,
            ProtocolErrorKind::NotFound,
        )
    }

    async fn errors(&self, outside_root: Option<&EnvironmentPath>) -> Check {
        expect_kind(
            self.client
                .read_file(&ReadFileParams {
                    path: self.path("missing")?,
                    offset: 0,
                    max_bytes: 1,
                })
                .await,
            ProtocolErrorKind::NotFound,
        )?;
        if let Some(outside) = outside_root {
            let read = self
                .client
                .read_file(&ReadFileParams {
                    path: outside.clone(),
                    offset: 0,
                    max_bytes: 1,
                })
                .await;
            match read {
                Err(error)
                    if matches!(
                        error.protocol_error().map(|error| &error.data),
                        Some(ErrorData::PermissionDenied {
                            reason: Some(PermissionReason::OutsideRoot)
                        })
                    ) => {}
                other => return Err(format!("a path outside the root answered {other:?}")),
            }
        }
        Ok(())
    }

    async fn glob_grammar(&self) -> Check {
        self.mkdir("glob/sub").await?;
        self.write("glob/a.rs", b"").await?;
        self.write("glob/sub/b.rs", b"").await?;
        let ceilings = self.initialized.limits.filesystem.glob;
        let glob = |include: &str, max_depth| GlobFilesParams {
            root: self.path("glob").expect("glob root"),
            filter: TreeFilter {
                include: vec![include.to_owned()],
                max_depth,
                ..TreeFilter::default()
            },
            limits: GlobFilesLimits {
                max_matches: ceilings.max_matches.min(100),
                max_files: ceilings.max_files.min(1000),
                max_duration_ms: ceilings.max_duration_ms.min(10_000),
            },
        };
        let names = |matches: Vec<EnvironmentPath>| {
            matches
                .iter()
                .filter_map(|path| path.file_name().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let segment = call(self.client.glob_files(&glob("*.rs", None))).await?;
        ensure(
            names(segment.matches) == ["a.rs", "b.rs"],
            "a pattern without '/' matches names at any depth",
        )?;
        let anchored = call(self.client.glob_files(&glob("/*.rs", None))).await?;
        ensure(
            names(anchored.matches) == ["a.rs"],
            "'*' stays within one segment and a leading '/' anchors",
        )?;
        let shallow = call(self.client.glob_files(&glob("**/*.rs", Some(1)))).await?;
        ensure(
            names(shallow.matches) == ["a.rs"],
            "maxDepth 1 selects the root's direct children",
        )
    }

    async fn search(&self) -> Check {
        self.mkdir("search").await?;
        self.write("search/notes.txt", b"alpha\nneedle here\n")
            .await?;
        let ceilings = self.initialized.limits.filesystem.search;
        let response = call(self.client.search_text(&SearchTextParams {
            root: self.path("search")?,
            pattern: "NEEDLE".into(),
            pattern_ignore_case: true,
            filter: TreeFilter {
                include: vec!["*.txt".into()],
                ..TreeFilter::default()
            },
            limits: SearchTextLimits {
                max_matches: ceilings.max_matches.min(10),
                max_files: ceilings.max_files.min(100),
                max_bytes: ceilings.max_bytes.min(1 << 20),
                max_duration_ms: ceilings.max_duration_ms.min(10_000),
                max_line_bytes: ceilings.max_line_bytes,
            },
        }))
        .await?;
        ensure(
            matches!(response.matches.as_slice(), [found] if found.line_number == 2 && found.line == "needle here"),
            format!("search answered {:?}", response.matches),
        )
    }

    async fn scan(&self) -> Check {
        self.mkdir("scan").await?;
        self.write("scan/one.md", b"# one").await?;
        let ceilings = self.initialized.limits.filesystem.scan;
        let response = call(self.client.scan(&ScanParams {
            roots: vec![
                ScanRoot {
                    path: self.path("scan")?,
                    if_none_match: None,
                    max_depth: None,
                },
                ScanRoot {
                    path: self.path("scan-missing")?,
                    if_none_match: None,
                    max_depth: None,
                },
                ScanRoot {
                    path: self.work.clone(),
                    if_none_match: None,
                    max_depth: Some(0),
                },
            ],
            filter: TreeFilter {
                include: vec!["*.md".into()],
                ..TreeFilter::default()
            },
            read_content: true,
            include_digests: false,
            follow_symlinks: false,
            limits: ScanLimits {
                max_entries: ceilings.max_entries.min(100),
                max_file_bytes: ceilings.max_file_bytes.min(4096),
                max_total_bytes: ceilings.max_total_bytes.min(65536),
                max_duration_ms: ceilings.max_duration_ms.min(10_000),
            },
        }))
        .await?;
        match response.roots.as_slice() {
            [
                ScanRootResult::Complete { entries, .. },
                ScanRootResult::Missing { .. },
                ScanRootResult::Complete { entries: probe, .. },
            ] if entries.len() == 1
                && entries[0].data.as_ref().map(ByteChunk::as_slice) == Some(&b"# one"[..])
                && probe.is_empty() =>
            {
                Ok(())
            }
            other => Err(format!("scan answered {other:?}")),
        }
    }

    /// An in-root symlink is followed; one whose target leaves the root is
    /// refused with `permissionDenied {outsideRoot}` by `fs/readFile` and a
    /// following `fs/getMetadata`, while the link itself stays describable.
    async fn symlink_confinement(&self, outside_root: Option<&EnvironmentPath>) -> Check {
        self.write("link-target.txt", b"inside").await?;
        let mut script = self.script("ln -s link-target.txt link-inside",
            "New-Item -ItemType SymbolicLink -Path link-inside -Target link-target.txt -ErrorAction Stop | Out-Null").to_owned();
        if let Some(outside) = outside_root {
            let outside = self.quote(outside);
            script.push_str(&if self.work.convention() == PathConvention::Windows {
                format!("; New-Item -ItemType SymbolicLink -Path link-outside -Target {outside} -ErrorAction Stop | Out-Null")
            } else { format!(" && ln -s {outside} link-outside") });
        }
        let process_id = self.start(&script, ExecInput::None {}).await?;
        let (_, exited) = self.read_to_exit(&process_id).await?;
        ensure(
            exited.exit == Some(ExitStatus::Code { code: 0 }),
            format!("creating the links exited {:?}", exited.exit),
        )?;
        let inside = call(self.client.read_file(&ReadFileParams {
            path: self.path("link-inside")?,
            offset: 0,
            max_bytes: 16,
        }))
        .await?;
        ensure(
            inside.data.as_slice() == b"inside",
            "reading an in-root link did not read its target",
        )?;
        let followed = call(self.client.get_metadata(&GetMetadataParams {
            path: self.path("link-inside")?,
            follow_symlinks: true,
            include_digest: false,
        }))
        .await?;
        ensure(
            followed.metadata.kind == FileKind::File,
            format!(
                "a followed in-root link described a {:?}",
                followed.metadata.kind
            ),
        )?;
        if outside_root.is_none() {
            return Ok(());
        }
        let outside = self.path("link-outside")?;
        let link = call(self.client.get_metadata(&GetMetadataParams {
            path: outside.clone(),
            follow_symlinks: false,
            include_digest: false,
        }))
        .await?;
        ensure(
            link.metadata.kind == FileKind::Symlink,
            "an escaping link is still describable as a symlink",
        )?;
        let outside_root = |result: Result<_, ClientError>, what: &str| match result {
            Err(error)
                if matches!(
                    error.protocol_error().map(|error| &error.data),
                    Some(ErrorData::PermissionDenied {
                        reason: Some(PermissionReason::OutsideRoot)
                    })
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(format!("{what} through an escaping link answered {error}")),
            Ok(_) => Err(format!("{what} followed a link that leaves the root")),
        };
        outside_root(
            self.client
                .read_file(&ReadFileParams {
                    path: outside.clone(),
                    offset: 0,
                    max_bytes: 16,
                })
                .await
                .map(drop),
            "fs/readFile",
        )?;
        outside_root(
            self.client
                .get_metadata(&GetMetadataParams {
                    path: outside,
                    follow_symlinks: true,
                    include_digest: false,
                })
                .await
                .map(drop),
            "fs/getMetadata {followSymlinks}",
        )
    }

    fn process_id(&self) -> ProcessId {
        ProcessId::new(format!("conformance-{}", uuid::Uuid::new_v4().simple()))
            .expect("generated ids fit the grammar")
    }

    /// `waitMs` for a command that ends on its own.
    fn wait_ms(&self) -> u64 {
        (self.timeout.as_millis() as u64).min(self.initialized.limits.max_wait_ms)
    }

    async fn start(&self, script: &str, input: ExecInput) -> Result<ProcessId, String> {
        let process_id = self.process_id();
        call(self.client.start_process(&StartProcessParams {
            process_id: process_id.clone(),
            command: shell(script, input, self.work),
            pty: None,
        }))
        .await?;
        Ok(process_id)
    }

    /// Read from the cursor until the exit has settled and all output is in.
    async fn read_to_exit(
        &self,
        process_id: &ProcessId,
    ) -> Result<(Vec<u8>, ReadProcessResponse), String> {
        let deadline = Instant::now() + self.timeout;
        let mut output = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("the command did not exit in time".into());
            }
            let response = call(self.client.read_process(&ReadProcessParams {
                process_id: process_id.clone(),
                after: None,
                tail_bytes: None,
                ack: None,
                series_id: None,
                max_bytes: self.initialized.limits.process.max_read_bytes,
                wait_ms: (remaining.as_millis() as u64).min(self.initialized.limits.max_wait_ms),
                return_on: ReturnOn::Exit,
            }))
            .await?;
            ensure(
                response.output.gaps.is_empty(),
                "output gaps in a short command",
            )?;
            for chunk in &response.output.chunks {
                output.extend_from_slice(chunk.data.as_slice());
            }
            if response.state == ExecState::Exited && response.output.next == response.output.end {
                return Ok((output, response));
            }
        }
    }

    async fn process_exit(&self) -> Check {
        let process_id = self
            .start(
                self.script(
                    "printf out; printf err >&2; exit 3",
                    "[Console]::Out.Write('out'); [Console]::Error.Write('err'); exit 3",
                ),
                ExecInput::None {},
            )
            .await?;
        let (output, response) = self.read_to_exit(&process_id).await?;
        ensure(
            response.exit == Some(ExitStatus::Code { code: 3 }),
            format!("exit was {:?}, not code 3", response.exit),
        )?;
        let text = String::from_utf8_lossy(&output);
        ensure(
            text.contains("out") && text.contains("err"),
            "stdout and stderr both reach the output",
        )
    }

    async fn process_signal(&self) -> Check {
        let process_id = self
            .start(
                self.script("kill -TERM $$", "Stop-Process -Id $PID -Force"),
                ExecInput::None {},
            )
            .await?;
        let (_, response) = self.read_to_exit(&process_id).await?;
        match &response.exit {
            Some(ExitStatus::Code { code })
                if self.work.convention() == PathConvention::Windows && *code != 0 =>
            {
                Ok(())
            }
            Some(ExitStatus::Signal { signal, .. }) if signal.as_str() == "SIGTERM" => Ok(()),
            other => Err(format!("a signal death was reported as {other:?}")),
        }
    }

    async fn process_large_input(&self) -> Check {
        let input = vec![b'x'; 1 << 20];
        let process_id = self
            .start(
                self.script(
                    "cat",
                    "[Console]::OpenStandardInput().CopyTo([Console]::OpenStandardOutput())",
                ),
                ExecInput::Bytes {
                    data: ByteChunk::from(input.clone()),
                },
            )
            .await?;
        let (output, response) = self.read_to_exit(&process_id).await?;
        ensure(
            response.output.end == input.len() as u64 && output == input,
            format!(
                "cat echoed {} of {} input bytes",
                response.output.end,
                input.len()
            ),
        )?;
        let tail = self
            .client
            .read_process(&ReadProcessParams {
                process_id,
                after: None,
                tail_bytes: Some(10),
                ack: None,
                series_id: None,
                max_bytes: 10,
                wait_ms: 0,
                return_on: ReturnOn::AnyOutput,
            })
            .await;
        match tail {
            // A fully read process may already be released.
            Err(error) if error.protocol_kind() == Some(ProtocolErrorKind::NotFound) => Ok(()),
            Err(error) => Err(error.to_string()),
            Ok(tail) => ensure(
                tail.output.next == tail.output.end
                    && tail
                        .output
                        .chunks
                        .first()
                        .is_none_or(|chunk| chunk.offset >= tail.output.end - 10),
                "a tail read starts at end - tailBytes",
            ),
        }
    }

    async fn process_duplicate_id(&self) -> Check {
        let marker = self.path("duplicate-marker")?;
        let script = format!("echo ran >> {}", self.quote(&marker));
        let process_id = self
            .start(
                self.script("sleep 30", "Start-Sleep -Seconds 30"),
                ExecInput::None {},
            )
            .await?;
        let duplicate = self
            .client
            .start_process(&StartProcessParams {
                process_id: process_id.clone(),
                command: shell(&script, ExecInput::None {}, self.work),
                pty: None,
            })
            .await;
        let _ = self
            .client
            .terminate_process(&TerminateProcessParams {
                process_id,
                signal: ProcessSignal::Kill,
            })
            .await;
        expect_kind(duplicate, ProtocolErrorKind::AlreadyExists)?;
        expect_kind(
            self.client
                .read_file(&ReadFileParams {
                    path: marker,
                    offset: 0,
                    max_bytes: 16,
                })
                .await,
            ProtocolErrorKind::NotFound,
        )
        .map_err(|_| "a refused duplicate start ran its command".to_owned())
    }

    async fn process_start_read(&self) -> Check {
        let marker = self.path("start-read-marker")?;
        let script = format!(
            "{} {}; {}",
            self.script("echo ran >>", "Add-Content -Value ran -LiteralPath"),
            self.quote(&marker),
            self.script("printf out; exit 5", "[Console]::Write('out'); exit 5"),
        );
        let params = StartProcessParams {
            process_id: self.process_id(),
            command: shell(&script, ExecInput::None {}, self.work),
            pty: None,
        };
        let read = FirstRead {
            max_bytes: 4_096,
            wait_ms: self.wait_ms(),
            return_on: ReturnOn::Exit,
        };
        // The second attempt is that of a caller that lost the first answer.
        for attempt in ["first", "repeated"] {
            let page = call(self.client.start_and_read_process(&params, read)).await?;
            ensure(
                page.exit == Some(ExitStatus::Code { code: 5 }),
                format!("the {attempt} start answered exit {:?}", page.exit),
            )?;
            let output: Vec<u8> = page
                .output
                .chunks
                .iter()
                .flat_map(|chunk| chunk.data.as_slice().to_vec())
                .collect();
            ensure(
                output == b"out",
                format!("the {attempt} start answered output {output:?}"),
            )?;
        }
        let (rest, _) = self.read_to_exit(&params.process_id).await?;
        ensure(
            rest.is_empty(),
            "a read after the start answered the same output again",
        )?;
        let ran = call(self.client.read_file(&ReadFileParams {
            path: marker,
            offset: 0,
            max_bytes: 64,
        }))
        .await?;
        ensure(
            String::from_utf8_lossy(ran.data.as_slice()).trim() == "ran",
            "a repeated start ran its command again",
        )?;
        let other = StartProcessParams {
            command: shell("exit 0", ExecInput::None {}, self.work),
            ..params
        };
        expect_kind(
            self.client.start_and_read_process(&other, read).await,
            ProtocolErrorKind::AlreadyExists,
        )
    }

    async fn process_read_series(&self) -> Check {
        let process_id = self
            .start(
                self.script("printf abcdef", "[Console]::Write('abcdef')"),
                ExecInput::None {},
            )
            .await?;
        let read = |series_id: Option<&str>| {
            let params = ReadProcessParams {
                process_id: process_id.clone(),
                after: None,
                tail_bytes: None,
                ack: None,
                series_id: series_id.map(str::to_owned),
                max_bytes: 2,
                wait_ms: self.wait_ms(),
                return_on: ReturnOn::Exit,
            };
            async move {
                let page = call(self.client.read_process(&params)).await?;
                let chunks = page.output.chunks.iter();
                Ok::<Vec<u8>, String>(
                    chunks
                        .flat_map(|chunk| chunk.data.as_slice().to_vec())
                        .collect(),
                )
            }
        };
        // Two reads of a caller that then lost both answers and begins again.
        let first = [read(Some("series")).await?, read(None).await?];
        ensure(
            first == [b"ab".to_vec(), b"cd".to_vec()],
            format!("the first reads answered {first:?}"),
        )?;
        let again = read(Some("series")).await?;
        ensure(
            again == b"ab",
            format!("the repeated read answered {again:?}"),
        )
    }

    async fn process_wait(&self) -> Check {
        let sleeping = self
            .start(
                self.script("sleep 60", "Start-Sleep -Seconds 60"),
                ExecInput::None {},
            )
            .await?;
        let ending = self
            .start(
                self.script("printf out; exit 6", "[Console]::Write('out'); exit 6"),
                ExecInput::None {},
            )
            .await?;
        let waited = call(self.client.wait_processes(&WaitProcessesParams {
            process_ids: vec![sleeping.clone(), ending.clone()],
            wait_ms: self.wait_ms(),
        }))
        .await;
        let unknown = self.process_id();
        let looked = call(self.client.wait_processes(&WaitProcessesParams {
            process_ids: vec![sleeping.clone(), unknown.clone()],
            wait_ms: self.wait_ms(),
        }))
        .await;
        let _ = self
            .client
            .terminate_process(&TerminateProcessParams {
                process_id: sleeping.clone(),
                signal: ProcessSignal::Kill,
            })
            .await;
        let running = ProcessWaitEntry::Running {
            process_id: sleeping,
        };
        let expected = ProcessWaitEntry::Exited {
            process_id: ending.clone(),
            exit: Some(ExitStatus::Code { code: 6 }),
            stopped_by: None,
            error: None,
        };
        let waited = waited?.processes;
        ensure(
            waited == [running.clone(), expected],
            format!("the wait answered {waited:?}"),
        )?;
        let looked = looked?.processes;
        ensure(
            looked[0] == running
                && matches!(
                    &looked[1],
                    ProcessWaitEntry::Error { process_id, error }
                        if *process_id == unknown && error.kind() == ProtocolErrorKind::NotFound
                ),
            format!("a wait for an unknown process answered {looked:?}"),
        )?;
        let (output, _) = self.read_to_exit(&ending).await?;
        ensure(output == b"out", "the wait consumed output")
    }

    async fn process_start_failure(&self) -> Check {
        let command = shell("exit 0", ExecInput::None {}, self.work);
        let missing_program = CommandSpec {
            argv: vec!["lightspeed-conformance-no-such-program".to_owned()],
            ..command.clone()
        };
        let missing_directory = CommandSpec {
            cwd: Some(self.path("no-such-directory")?),
            ..command
        };
        for (command, expected) in [
            (missing_program, StartFailure::CommandNotFound),
            (missing_directory, StartFailure::WorkingDirectory),
        ] {
            let started = self
                .client
                .start_process(&StartProcessParams {
                    process_id: self.process_id(),
                    command,
                    pty: None,
                })
                .await;
            let reason = match started.as_ref().err().and_then(ClientError::protocol_error) {
                Some(error) => match error.data {
                    ErrorData::ProcessFailed { reason } => reason,
                    _ => None,
                },
                None => None,
            };
            ensure(
                reason == Some(expected),
                format!("expected processFailed ({expected:?}), got {started:?}"),
            )?;
        }
        Ok(())
    }

    async fn process_unknown(&self) -> Check {
        let unknown = self.process_id();
        expect_kind(
            self.client
                .read_process(&ReadProcessParams {
                    process_id: unknown.clone(),
                    after: None,
                    tail_bytes: None,
                    ack: None,
                    series_id: None,
                    max_bytes: 1,
                    wait_ms: 0,
                    return_on: ReturnOn::AnyOutput,
                })
                .await,
            ProtocolErrorKind::NotFound,
        )?;
        expect_kind(
            self.client
                .write_process(&WriteProcessParams {
                    process_id: unknown.clone(),
                    data: ByteChunk::from(&b"x"[..]),
                    close_input: false,
                })
                .await,
            ProtocolErrorKind::NotFound,
        )?;
        expect_kind(
            self.client
                .terminate_process(&TerminateProcessParams {
                    process_id: unknown,
                    signal: ProcessSignal::Kill,
                })
                .await,
            ProtocolErrorKind::NotFound,
        )
    }

    async fn process_terminate(&self) -> Check {
        let process_id = self
            .start(
                self.script("sleep 60", "Start-Sleep -Seconds 60"),
                ExecInput::None {},
            )
            .await?;
        let response = call(self.client.terminate_process(&TerminateProcessParams {
            process_id: process_id.clone(),
            signal: ProcessSignal::Terminate,
        }))
        .await?;
        ensure(
            response.running,
            "terminate of a running process reported it not running",
        )?;
        let (_, exited) = self.read_to_exit(&process_id).await?;
        ensure(
            exited.stopped_by == Some(StoppedBy::Terminate),
            format!("stoppedBy was {:?}", exited.stopped_by),
        )
    }

    /// Run `script` with this secret as `CONFORMANCE_SECRET`, and `EXPECTED`
    /// as a plain variable. Returns its output.
    async fn run_with_secret(
        &self,
        script: &str,
        expected: &str,
        secret: Option<SecretVariable>,
        secret_files: Option<Vec<String>>,
    ) -> Result<String, String> {
        let process_id = self.process_id();
        let mut command = shell(script, ExecInput::None {}, self.work);
        command.env.insert("EXPECTED".into(), expected.into());
        command.secret_env = secret
            .into_iter()
            .map(|secret| (SECRET.to_owned(), secret))
            .collect();
        command.secret_files = secret_files;
        call(self.client.start_process(&StartProcessParams {
            process_id: process_id.clone(),
            command,
            pty: None,
        }))
        .await?;
        let (output, _) = self.read_to_exit(&process_id).await?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    async fn secret_value(&self) -> Check {
        let secret = format!("conformance-{}", uuid::Uuid::new_v4().simple());
        let output = self
            .run_with_secret(
                self.script(
                    r#"[ "$CONFORMANCE_SECRET" = "$EXPECTED" ] && printf 'same %s' "$CONFORMANCE_SECRET""#,
                    "if ($env:CONFORMANCE_SECRET -ceq $env:EXPECTED) { [Console]::Write('same ' + $env:CONFORMANCE_SECRET) }",
                ),
                &secret,
                Some(SecretVariable::value(secret.as_str())),
                None,
            )
            .await?;
        ensure(
            output.starts_with("same "),
            format!("the variable does not hold the secret; the output was {output:?}"),
        )?;
        ensure(!output.contains(&secret), "the output shows the secret")
    }

    async fn secret_file(&self) -> Check {
        // The content with its line break, the path, and the content once
        // more, which must be masked.
        let script = self.script(
            r#"[ "$(cat "$CONFORMANCE_SECRET"; printf x)" = "$(printf '%s\nx' "$EXPECTED")" ] && printf 'same|%s|' "$CONFORMANCE_SECRET"; cat "$CONFORMANCE_SECRET""#,
            "$text = [IO.File]::ReadAllText($env:CONFORMANCE_SECRET); if ($text -ceq ($env:EXPECTED + [char]10)) { [Console]::Write('same|' + $env:CONFORMANCE_SECRET + '|') }; [Console]::Write($text)",
        );
        let mut paths = Vec::new();
        for _ in 0..2 {
            let secret = format!("conformance-{}", uuid::Uuid::new_v4().simple());
            let mut variable = SecretVariable::value(secret.as_str());
            variable.delivery = SecretDelivery::File;
            let output = self
                .run_with_secret(
                    script,
                    &secret,
                    Some(variable),
                    Some(vec![SECRET.to_owned()]),
                )
                .await?;
            let Some((path, rest)) = output
                .strip_prefix("same|")
                .and_then(|rest| rest.split_once('|'))
            else {
                return Err(format!(
                    "the file does not hold the secret and a line break; the output was {output:?}"
                ));
            };
            ensure(!rest.contains(&secret), "the output shows the secret")?;
            paths.push(path.to_owned());
        }
        ensure(
            paths[0] == paths[1],
            format!("the path of a secret changed: {paths:?}"),
        )?;

        let mut plain = SecretVariable::value("plain-setting");
        plain.delivery = SecretDelivery::PlainFile;
        let output = self
            .run_with_secret(script, "plain-setting", Some(plain), None)
            .await?;
        ensure(
            output.starts_with("same|") && output.trim_end().ends_with("|plain-setting"),
            "a plain file's contents must stay visible in output",
        )?;

        let mut binary = SecretVariable::value("AP8KDQ==");
        binary.delivery = SecretDelivery::File;
        binary.encoding = Some(SecretEncoding::Base64);
        let output = self
            .run_with_secret(
                self.script(
                    r#"[ "$(wc -c < "$CONFORMANCE_SECRET")" -eq 4 ] && printf same"#,
                    "if ((Get-Item -LiteralPath $env:CONFORMANCE_SECRET -Force).Length -eq 4) { [Console]::Write('same') }",
                ),
                "",
                Some(binary),
                None,
            )
            .await?;
        ensure(output == "same", "a base64 secret is not written decoded")?;

        let output = self
            .run_with_secret(
                self.script(
                    r#"[ -e "$EXPECTED" ] || printf gone"#,
                    "if (-not (Test-Path -LiteralPath $env:EXPECTED)) { [Console]::Write('gone') }",
                ),
                &paths[0],
                None,
                Some(Vec::new()),
            )
            .await?;
        ensure(
            output == "gone",
            "a file that secretFiles no longer names was kept",
        )
    }

    async fn secrets_refused(&self) -> Check {
        let start = |secret: SecretVariable| {
            let mut command = shell(self.script("true", "exit 0"), ExecInput::None {}, self.work);
            command.secret_env.insert(SECRET.to_owned(), secret);
            let params = StartProcessParams {
                process_id: self.process_id(),
                command,
                pty: None,
            };
            async move { self.client.start_process(&params).await }
        };
        let advertised = self.initialized.capabilities.secrets.clone();
        let advertised = advertised.unwrap_or_default();
        for (delivery, offered, capability) in [
            (
                SecretDelivery::File,
                advertised.file,
                Capability::SecretFile,
            ),
            (
                SecretDelivery::PlainFile,
                advertised.file,
                Capability::SecretFile,
            ),
            (
                SecretDelivery::Hidden,
                advertised.hidden,
                Capability::SecretHidden,
            ),
        ] {
            if offered {
                continue;
            }
            let mut secret = SecretVariable::value("conformance");
            secret.delivery = delivery;
            let refused = start(secret).await;
            ensure(
                matches!(
                    &refused,
                    Err(error) if error.protocol_error().is_some_and(|error| {
                        error.data == (ErrorData::CapabilityUnavailable { capability })
                    })
                ),
                format!("expected capabilityUnavailable ({capability:?}), got {refused:?}"),
            )?;
        }
        let mut encoded = SecretVariable::value("AP8KDQ==");
        encoded.encoding = Some(SecretEncoding::Base64);
        expect_kind(start(encoded).await, ProtocolErrorKind::InvalidParams)
            .map_err(|error| format!("an encoded secret as a value: {error}"))
    }
}

fn shell(script: &str, input: ExecInput, cwd: &EnvironmentPath) -> CommandSpec {
    CommandSpec {
        argv: if cwd.convention() == PathConvention::Windows {
            vec![
                "powershell.exe".into(),
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script.into(),
            ]
        } else {
            vec!["/bin/sh".into(), "-c".into(), script.into()]
        },
        cwd: Some(cwd.clone()),
        env: BTreeMap::new(),
        secret_env: BTreeMap::new(),
        secret_files: None,
        input,
        timeout_ms: Some(120_000),
        folders: Vec::new(),
    }
}

fn join(base: &EnvironmentPath, name: &str) -> Result<EnvironmentPath, String> {
    let tree = TreePath::new(name).map_err(|error| error.to_string())?;
    base.join(&tree).map_err(|error| error.to_string())
}

fn ensure(condition: bool, message: impl Into<String>) -> Check {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

async fn call<T>(future: impl Future<Output = Result<T, ClientError>>) -> Result<T, String> {
    future.await.map_err(|error| error.to_string())
}

fn expect_kind<T: fmt::Debug>(result: Result<T, ClientError>, kind: ProtocolErrorKind) -> Check {
    match result {
        Err(error) if error.protocol_kind() == Some(kind) => Ok(()),
        other => Err(format!("expected {kind}, got {other:?}")),
    }
}

fn expect_precondition<T: fmt::Debug>(
    result: Result<T, ClientError>,
    reason: PreconditionReason,
) -> Check {
    match &result {
        Err(error)
            if matches!(
                error.protocol_error().map(|error| &error.data),
                Some(ErrorData::FailedPrecondition { reason: actual }) if *actual == reason
            ) =>
        {
            Ok(())
        }
        other => Err(format!(
            "expected failedPrecondition ({reason:?}), got {other:?}"
        )),
    }
}
