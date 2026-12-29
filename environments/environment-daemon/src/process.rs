//! `process/*`: interactive processes on the shared execution primitive.
//!
//! Every command starts as the leader of its own process group. Its natural
//! exit never sweeps the group: whatever the command left running keeps the
//! environment's lifetime and is reported as leftovers, sampled when a read
//! returns the settled exit. Only a timeout or an explicit terminate or kill
//! signals the group.
//!
//! Output is one byte stream per process, read through a daemon-owned
//! cursor that advances only after a response was written, or at explicit
//! offsets that never consume. Retention is bounded per process, per exited
//! process and across exited processes; an evicted handle leaves a
//! tombstone that answers `notFound {expired}`.
//!
//! A process id is recorded before its command runs, and the process group
//! right after. A restarted daemon therefore knows which ids were in use. It
//! ends the commands that were still running, since nobody can reach them
//! any more, and answers the ids with `notFound {daemonRestarted}`. What a
//! command left running after its natural exit goes on and is adopted as
//! leftovers.

use std::{
    collections::{BTreeMap, VecDeque},
    fmt::Write as _,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use environment_protocol::{
    data::{
        exec::{
            CommandSpec, ExecInput, ExecState, OutputPage, OutputStream, PtySize, ReturnOn,
            StoppedBy,
        },
        handshake::ProcessLimits,
        process::{
            FirstRead, ProcessSignal, ProcessWaitEntry, ReadProcessParams, ReadProcessResponse,
            StartAndReadProcessParams, StartProcessResponse, TerminateProcessParams,
            TerminateProcessResponse, WaitProcessesParams, WaitProcessesResponse,
            WriteProcessParams, WriteProcessResponse,
        },
    },
    error::{Capability, NotFoundReason, ProtocolError, ProtocolErrorKind},
    ids::{DaemonInstanceId, ProcessId, validate_general_id},
    limits::{MAX_PAGE_CHUNKS, MAX_WAIT_PROCESSES},
};
use futures_util::future::select_all;
use rusqlite::Connection;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[cfg(not(windows))]
use crate::exec::spawn_record::end_groups;
#[cfg(any(not(windows), test))]
use crate::process_group;
use crate::{
    dispatch::{Reply, RequestContext},
    exec::{
        ExecOptions, Execution, OutputSink, PreparedCommand, command_hash, cwd_error,
        log::OutputLog, outcome::describe_exit, spawn_record::SpawnRecord, validate_command,
    },
    filesystem::Confinement,
    folders::FolderGate,
    process_group::Group,
    secrets::SecretFiles,
    state_db::{self, Durability},
};

/// How long an id whose process is gone still answers why: `expired` after
/// its eviction, `daemonRestarted` after a start of the daemon.
const GONE_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

/// Most ids of processes that are gone; the oldest go first.
const MAX_GONE: usize = 4096;

/// Most exited processes that stay readable. Commands that print little never
/// reach the byte budget, and every request looks at all of them.
#[cfg(not(test))]
const MAX_EXITED: usize = 1024;
#[cfg(test)]
const MAX_EXITED: usize = 8;

/// Everything a [`ProcessManager`] needs from the daemon.
pub struct ProcessConfig {
    /// Canonical default `cwd`.
    pub cwd: PathBuf,
    /// Resolves every `cwd`.
    pub confinement: Arc<Confinement>,
    /// Holds the record database, where spawn records live.
    pub state_dir: PathBuf,
    /// Daemon variables no child inherits.
    pub scrubbed_env: Vec<String>,
    pub instance_id: DaemonInstanceId,
    pub limits: ProcessLimits,
    /// Writes the secrets that commands get as files.
    pub(crate) secrets: Arc<SecretFiles>,
    /// `limits.maxWaitMs`, the `waitMs` ceiling.
    pub max_wait_ms: u64,
    /// `capabilities.process.pty`.
    pub pty_supported: bool,
    /// Folders that a command relies on, and that hear of its end.
    pub folders: FolderGate,
}

/// The daemon's processes. Cheap to clone.
#[derive(Clone)]
pub struct ProcessManager {
    inner: Arc<ManagerInner>,
}

struct ManagerInner {
    #[cfg(windows)]
    closing: AtomicBool,
    config: ProcessConfig,
    records: ProcessRecords,
    table: Mutex<Table>,
    /// Bumped whenever a reserved id became a process or was released.
    starts: watch::Sender<u64>,
    /// Groups no live entry owns any more that still had members when last
    /// looked at: groups of evicted entries and groups adopted from an
    /// earlier daemon instance, with the id that started them.
    leftover_groups: Mutex<BTreeMap<u64, (Group, ProcessId)>>,
}

#[derive(Default)]
struct Table {
    slots: BTreeMap<ProcessId, Slot>,
    /// Ids that are tombstones or from an earlier instance, oldest first.
    gone: VecDeque<(ProcessId, Instant)>,
}

enum Slot {
    /// A start is spawning under this id.
    Reserved,
    Live(Arc<Entry>),
    /// Evicted; remembers how it ended.
    Tombstone(String),
    /// A handle of an earlier daemon instance.
    Restarted,
}

struct Entry {
    execution: Execution<ProcessOutput>,
    /// Recognizes a repeated start.
    command: CommandIdentity,
    /// When a reply returning the settled exit with nothing left unread was
    /// written.
    fully_read_at: Mutex<Option<Instant>>,
    /// A start has answered the same. That begins no retention, because the
    /// start may be repeated, but nobody else waits for this output.
    fully_answered: AtomicBool,
}

impl Entry {
    /// Moves the cursor past an answer that was written, unless its reads have
    /// begun again since: then a later answer has the same output.
    fn advance_cursor(&self, beginning: u64, next: u64) {
        self.execution.with_state(|state| {
            let output = &mut state.sink;
            if output.series.beginning == beginning {
                output.cursor = output.cursor.max(next);
            }
        });
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CommandIdentity {
    hash: String,
    pty: Option<PtySize>,
}

/// A process's retained output and its daemon cursor.
struct ProcessOutput {
    log: OutputLog,
    cursor: u64,
    cap: u64,
    series: ReadSeries,
}

/// The last series of cursor reads that began.
#[derive(Default)]
struct ReadSeries {
    /// `None` for the reads that go on from the start.
    id: Option<String>,
    began_at: u64,
    /// Another number each time a series begins, also the same one again.
    beginning: u64,
}

impl ProcessOutput {
    /// Begins the series `id`, again if it was the last one: its answers were
    /// lost, whether or not they were written.
    fn begin_series(&mut self, id: String) {
        if self.series.id.as_ref() == Some(&id) {
            self.cursor = self.series.began_at;
        } else {
            self.series.id = Some(id);
            self.series.began_at = self.cursor;
        }
        self.series.beginning += 1;
    }

    /// The same for a start with its first read, which begins at offset 0.
    fn begin_at_start(&mut self) {
        self.cursor = 0;
        self.series = ReadSeries {
            beginning: self.series.beginning + 1,
            ..ReadSeries::default()
        };
    }
}

impl OutputSink for ProcessOutput {
    fn append(&mut self, stream: OutputStream, data: &[u8]) {
        self.log.append(stream, data);
        self.log.enforce_cap(self.cap, self.cursor);
    }
}

/// Exits between two checkpoints of the record database.
const EXITS_PER_CHECKPOINT: u32 = 256;

/// One row per process id in use, in the daemon's record database, with the
/// spawn record of the group that the id still stands for, if any. The rows
/// are advisory: failing to write one costs the next daemon instance its
/// knowledge of the process, never the process.
///
/// Every start writes here before its command runs, so no write waits for the
/// disk. Rows only have to outlive the daemon, not the machine.
struct ProcessRecords {
    connection: Mutex<Connection>,
    exits: AtomicU32,
}

impl ProcessRecords {
    fn open(state_dir: &std::path::Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(state_dir)?;
        let connection = state_db::connect(state_dir, Durability::Buffered)?;
        connection.pragma_update(None, "wal_autocheckpoint", 0)?;
        Ok(Self {
            connection: Mutex::new(connection),
            exits: AtomicU32::new(0),
        })
    }

    /// Every record as its id and encoded group.
    fn all(&self) -> rusqlite::Result<Vec<(String, String)>> {
        let connection = lock(&self.connection);
        let mut statement = connection.prepare("SELECT id, spawn FROM processes")?;
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    }

    /// Reserves `process_id` before anything runs under it.
    fn reserve(&self, process_id: &ProcessId) {
        self.execute(
            "INSERT OR REPLACE INTO processes(id, spawn) VALUES (?1, 'null')",
            process_id.as_str(),
            [process_id.as_str()],
        );
    }

    /// Replaces the group of an id that still has a record.
    fn set_group(&self, process_id: &ProcessId, group: Option<&SpawnRecord>) {
        let group = serde_json::to_string(&group).expect("spawn records encode");
        self.execute(
            "UPDATE processes SET spawn = ?2 WHERE id = ?1",
            process_id.as_str(),
            [process_id.as_str(), group.as_str()],
        );
    }

    /// Counts an exit; true when the write-ahead log is due for a checkpoint.
    fn count_exit(&self) -> bool {
        self.exits.fetch_add(1, Ordering::Relaxed) % EXITS_PER_CHECKPOINT
            == EXITS_PER_CHECKPOINT - 1
    }

    fn remove(&self, process_id: &str) {
        self.execute(
            "DELETE FROM processes WHERE id = ?1",
            process_id,
            [process_id],
        );
    }

    fn execute(&self, sql: &str, process_id: &str, params: impl rusqlite::Params) {
        let done = lock(&self.connection)
            .prepare_cached(sql)
            .and_then(|mut statement| statement.execute(params));
        if let Err(error) = done {
            eprintln!(
                "lightspeed-envd: could not update the record of process {process_id}: {error}"
            );
        }
    }
}

/// A reserved id. Dropping it without [`complete`](Self::complete) frees the
/// id again: nothing ran under it.
struct Reservation<'a> {
    inner: &'a ManagerInner,
    process_id: ProcessId,
    recorded: bool,
    completed: bool,
}

impl Reservation<'_> {
    fn record(&mut self) {
        self.recorded = true;
        self.inner.records.reserve(&self.process_id);
    }

    fn complete(mut self, entry: Arc<Entry>) {
        self.completed = true;
        lock(&self.inner.table)
            .slots
            .insert(self.process_id.clone(), Slot::Live(entry));
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.completed {
            // The record goes first: once the slot is free, the next start
            // may write its own.
            if self.recorded {
                self.inner.records.remove(self.process_id.as_str());
            }
            lock(&self.inner.table).slots.remove(&self.process_id);
        }
        self.inner
            .starts
            .send_modify(|version| *version = version.wrapping_add(1));
    }
}

impl ProcessManager {
    /// Reconciles the records an earlier instance left: ends the commands
    /// that were running in this boot, adopts what finished commands left
    /// running, and keeps every id to answer `notFound {daemonRestarted}`.
    pub fn new(config: ProcessConfig) -> anyhow::Result<Self> {
        let records = ProcessRecords::open(&config.state_dir)?;
        let now = Instant::now();
        let mut table = Table::default();
        #[cfg_attr(windows, allow(unused_mut))]
        let mut leftover_groups = BTreeMap::new();
        let mut groups = Vec::new();
        for (id, stored) in records.all()? {
            let decoded = ProcessId::new(id.as_str())
                .ok()
                .zip(serde_json::from_str::<Option<SpawnRecord>>(&stored).ok());
            let Some((process_id, group)) = decoded else {
                eprintln!("lightspeed-envd: removing unreadable process record {id}");
                records.remove(&id);
                continue;
            };
            table.slots.insert(process_id.clone(), Slot::Restarted);
            table.gone.push_back((process_id.clone(), now));
            if let Some(group) = group {
                groups.push((process_id, group));
            }
        }
        // Windows ended the Job Objects of the earlier instance with it, and
        // a persisted pid gives no authority over a process.
        #[cfg(not(windows))]
        {
            let boot = process_group::boot_id();
            groups.retain(|(process_id, group)| {
                let adopted =
                    group.kept && group.same_boot(boot.as_deref()) && group.group_survives();
                if adopted {
                    let group = group.group();
                    leftover_groups.insert(group.ownership_key(), (group, process_id.clone()));
                }
                !adopted
            });
            // The record of a stopped command outlives its group, and a later
            // command may have got the same id for what it left running.
            let running: Vec<SpawnRecord> = groups
                .iter()
                .filter(|(_, group)| {
                    !group.kept && !leftover_groups.contains_key(&group.group().ownership_key())
                })
                .map(|(_, group)| group.clone())
                .collect();
            end_groups(&running);
        }
        for (process_id, _) in &groups {
            records.set_group(process_id, None);
        }
        Ok(Self {
            inner: Arc::new(ManagerInner {
                #[cfg(windows)]
                closing: AtomicBool::new(false),
                config,
                records,
                table: Mutex::new(table),
                starts: watch::Sender::new(0),
                leftover_groups: Mutex::new(leftover_groups),
            }),
        })
    }

    /// Processes whose root has not exited.
    pub async fn running_count(&self) -> u32 {
        self.maintain();
        let table = self.table();
        let running = table
            .slots
            .values()
            .filter(|slot| match slot {
                Slot::Live(entry) => !entry.execution.with_state(|state| state.exited()),
                _ => false,
            })
            .count();
        u32::try_from(running).unwrap_or(u32::MAX)
    }

    /// Process groups whose root exited while members still run, adopted
    /// groups of an earlier instance included. They hold the idle clock
    /// like running work.
    pub fn leftover_group_count(&self) -> u32 {
        let table = self.table();
        let live = table
            .slots
            .values()
            .filter(|slot| match slot {
                Slot::Live(entry) => {
                    entry.execution.with_state(|state| state.exited())
                        && entry.execution.group_alive()
                }
                _ => false,
            })
            .count();
        let mut groups = lock(&self.inner.leftover_groups);
        groups.retain(|_, (group, process_id)| {
            let alive = group.alive();
            if !alive {
                match table.slots.get(process_id) {
                    // The next instance still has to know the id.
                    Some(Slot::Restarted) => self.inner.records.set_group(process_id, None),
                    _ => self.inner.records.remove(process_id.as_str()),
                }
            }
            alive
        });
        u32::try_from(live + groups.len()).unwrap_or(u32::MAX)
    }

    /// Starts a process, and with `read` also waits for it and answers its
    /// first page. A start with `read` can be repeated: it finds the process
    /// of its first attempt.
    pub async fn start(
        &self,
        ctx: &RequestContext,
        params: impl Into<StartAndReadProcessParams>,
    ) -> Result<Reply<StartProcessResponse>, ProtocolError> {
        let StartAndReadProcessParams {
            process_id,
            command,
            pty,
            read,
        } = params.into();
        let config = &self.inner.config;
        self.ensure_open()?;
        validate_command(&command, "command")?;
        if let Some(size) = pty {
            validate_pty(size, &command.input)?;
            if !config.pty_supported {
                return Err(ProtocolError::capability_unavailable(
                    Capability::ProcessPty,
                    "this daemon cannot run processes under a PTY",
                ));
            }
        }
        if let Some(read) = &read {
            self.check_ceilings("read.", read.max_bytes, read.wait_ms)?;
        }
        self.maintain();
        let identity = CommandIdentity {
            hash: command_hash(&command),
            pty,
        };
        let entry = loop {
            if read.is_some()
                && let Some(started) = self.find_started(ctx, &process_id, &identity).await?
            {
                break started;
            }
            config
                .folders
                .require(&command.folders, "command.folders")
                .await?;
            match self.reserve(&process_id) {
                Ok(reservation) => break self.launch(reservation, command, identity)?,
                // Another attempt of this start reserved it meanwhile.
                Err(_) if read.is_some() => {}
                Err(error) => return Err(error),
            }
        };
        let pid = entry.execution.pid();
        let Some(read) = read else {
            return Ok(Reply::new(StartProcessResponse { pid, read: None }));
        };
        let beginning = entry.execution.with_state(|state| {
            state.sink.begin_at_start();
            state.sink.series.beginning
        });
        // The process runs, so the start is answered however the wait ends.
        let _ = wait_for_output(&entry.execution, 0, &read, &ctx.cancel).await;
        let page = page(&entry.execution, 0, read.max_bytes);
        let next = page.output.next;
        let complete = is_complete(&page);
        let response = StartProcessResponse {
            pid,
            read: Some(Box::new(page)),
        };
        // Written is not received: the caller may repeat the start. So this
        // page moves the cursor and does not count as a complete read.
        Ok(Reply::with_commit(response, move || {
            entry.advance_cursor(beginning, next);
            if complete {
                entry.fully_answered.store(true, Ordering::Relaxed);
            }
        }))
    }

    /// The process that an earlier attempt of this start left under the id,
    /// or `None` for an id that was never used.
    async fn find_started(
        &self,
        ctx: &RequestContext,
        process_id: &ProcessId,
        identity: &CommandIdentity,
    ) -> Result<Option<Arc<Entry>>, ProtocolError> {
        match self.lookup(ctx, process_id).await {
            Ok(entry) if entry.command == *identity => Ok(Some(entry)),
            Ok(_) => Err(id_in_use(process_id)),
            Err(error) if is_unknown_id(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Runs `command` under the reserved id.
    fn launch(
        &self,
        mut reservation: Reservation<'_>,
        mut command: CommandSpec,
        identity: CommandIdentity,
    ) -> Result<Arc<Entry>, ProtocolError> {
        let config = &self.inner.config;
        let process_id = reservation.process_id.clone();
        let pty = identity.pty;
        #[cfg(not(windows))]
        let cwd = match &command.cwd {
            Some(path) => config
                .confinement
                .resolve_directory(path)
                .map_err(cwd_error)?,
            None => config.cwd.clone(),
        };
        #[cfg(windows)]
        let cwd_guard =
            crate::exec::pin_cwd(&config.confinement, command.cwd.as_ref(), &config.cwd)
                .map_err(cwd_error)?;
        #[cfg(windows)]
        let cwd = cwd_guard.path().to_owned();

        let options = ExecOptions {
            timeout: command.timeout_ms.map(Duration::from_millis),
            terminate_grace: Duration::from_millis(config.limits.terminate_grace_ms),
        };
        let sink = ProcessOutput {
            log: OutputLog::default(),
            cursor: 0,
            cap: config.limits.max_retained_output_bytes,
            series: ReadSeries::default(),
        };
        if let Some(names) = &command.secret_files {
            config.secrets.retain(names);
        }
        let secrets = config
            .secrets
            .deliver(std::mem::take(&mut command.secret_env))?;
        let prepared = PreparedCommand::new(command, secrets, cwd, &config.scrubbed_env, pty);
        // On record before it runs: a start that is repeated after this
        // daemon died must not run the command again.
        reservation.record();
        let running = config.folders.command();
        let execution = prepared.spawn(sink, options, config.limits.max_input_queue_bytes)?;
        let entry = Arc::new(Entry {
            execution: execution.clone(),
            command: identity,
            fully_read_at: Mutex::new(None),
            fully_answered: AtomicBool::new(false),
        });
        let group = SpawnRecord::new(execution.group(), &config.instance_id);
        self.inner.records.set_group(&process_id, Some(&group));
        reservation.complete(entry.clone());
        execution.start_input();
        let manager = self.clone();
        tokio::spawn(async move {
            execution.wait_until(|state| state.exited()).await;
            manager.record_exit(&process_id, &execution, group);
            running.leaves(move || execution.group_alive());
        });
        #[cfg(windows)]
        if let Err(error) = self.ensure_open() {
            entry.execution.stop(StoppedBy::Kill);
            return Err(error);
        }
        Ok(entry)
    }

    /// Tells the next instance that the command has nothing to end any more,
    /// and what may go on.
    fn record_exit(
        &self,
        process_id: &ProcessId,
        execution: &Execution<ProcessOutput>,
        group: SpawnRecord,
    ) {
        if !execution.group_alive() {
            self.inner.records.set_group(process_id, None);
        } else if execution.with_state(|state| state.stopped_by().is_none()) {
            let kept = SpawnRecord {
                kept: true,
                ..group
            };
            self.inner.records.set_group(process_id, Some(&kept));
        }
        // A stopped group is still being ended, and the next instance may
        // have to finish that.
        if self.inner.records.count_exit() {
            let state_dir = self.inner.config.state_dir.clone();
            tokio::task::spawn_blocking(move || {
                if let Err(error) = state_db::checkpoint(&state_dir) {
                    eprintln!("lightspeed-envd: could not checkpoint the database: {error}");
                }
            });
        }
    }

    /// Refuses a start once the environment is closing.
    fn ensure_open(&self) -> Result<(), ProtocolError> {
        #[cfg(windows)]
        if self
            .inner
            .closing
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(ProtocolError::failed_precondition(
                environment_protocol::error::PreconditionReason::EnvironmentClosed,
                "environment is closing",
            ));
        }
        Ok(())
    }

    /// Stop Windows ownership units on deliberate close even while other
    /// runtime/task references retain the managers.
    #[cfg(windows)]
    pub fn shutdown(&self) {
        self.inner
            .closing
            .store(true, std::sync::atomic::Ordering::Release);
        for slot in self.table().slots.values() {
            if let Slot::Live(entry) = slot {
                entry.execution.stop(StoppedBy::Kill);
            }
        }
        for (group, _) in lock(&self.inner.leftover_groups).values() {
            group.signal(crate::process_group::GroupSignal::Kill);
        }
    }

    pub async fn read(
        &self,
        ctx: &RequestContext,
        params: ReadProcessParams,
    ) -> Result<Reply<ReadProcessResponse>, ProtocolError> {
        self.check_ceilings("", params.max_bytes, params.wait_ms)?;
        if params.after.is_some() && params.tail_bytes.is_some() {
            return Err(ProtocolError::invalid_field(
                "tailBytes",
                "after and tailBytes exclude each other",
            ));
        }
        if let Some(series_id) = &params.series_id {
            validate_general_id("seriesId", series_id)
                .map_err(|error| ProtocolError::invalid_field("seriesId", error.to_string()))?;
            if params.after.is_some() || params.tail_bytes.is_some() || params.ack.is_some() {
                return Err(ProtocolError::invalid_field(
                    "seriesId",
                    "seriesId is for reads from the cursor and excludes after, tailBytes and ack",
                ));
            }
        }
        self.maintain();
        let entry = self.lookup(ctx, &params.process_id).await?;
        let execution = &entry.execution;

        let (start, end, beginning) = execution.with_state(|state| {
            let output = &mut state.sink;
            if let Some(series_id) = params.series_id {
                output.begin_series(series_id);
            }
            if let Some(ack) = params.ack {
                output.cursor = output.cursor.max(ack.min(output.log.end()));
            }
            let end = output.log.end();
            let start = match (params.after, params.tail_bytes) {
                (Some(after), _) => after,
                (None, Some(tail)) => end.saturating_sub(tail),
                (None, None) => output.cursor,
            };
            (start, end, output.series.beginning)
        });
        if start > end {
            return Err(ProtocolError::invalid_field(
                "after",
                format!("after {start} is past the end of the output ({end})"),
            ));
        }

        let window = FirstRead {
            max_bytes: params.max_bytes,
            wait_ms: params.wait_ms,
            return_on: params.return_on,
        };
        wait_for_output(execution, start, &window, &ctx.cancel).await?;
        let response = page(execution, start, params.max_bytes);

        let consuming = params.after.is_none() && params.tail_bytes.is_none();
        let complete = is_complete(&response);
        if !consuming && !complete {
            return Ok(Reply::new(response));
        }
        let next = response.output.next;
        Ok(Reply::with_commit(response, move || {
            if consuming {
                entry.advance_cursor(beginning, next);
            }
            if complete {
                lock(&entry.fully_read_at).get_or_insert_with(Instant::now);
            }
        }))
    }

    /// Waits until one of the processes is no longer running. Looks at their
    /// state only: no cursor moves and no retention starts.
    pub async fn wait(
        &self,
        ctx: &RequestContext,
        params: WaitProcessesParams,
    ) -> Result<WaitProcessesResponse, ProtocolError> {
        let WaitProcessesParams {
            process_ids,
            wait_ms,
        } = params;
        if process_ids.is_empty() {
            return Err(ProtocolError::invalid_field(
                "processIds",
                "processIds must name at least one process",
            ));
        }
        if process_ids.len() as u64 > u64::from(MAX_WAIT_PROCESSES) {
            return Err(ProtocolError::above_ceiling(
                "processIds",
                process_ids.len() as u64,
                u64::from(MAX_WAIT_PROCESSES),
            ));
        }
        self.check_ceilings("", 0, wait_ms)?;
        self.maintain();
        let mut processes = Vec::with_capacity(process_ids.len());
        for process_id in process_ids {
            match self.lookup(ctx, &process_id).await {
                Err(error) if error.kind() != ProtocolErrorKind::NotFound => return Err(error),
                found => processes.push((process_id, found)),
            }
        }
        if wait_ms > 0 && processes.iter().all(|(_, found)| found.is_ok()) {
            let ended = select_all(
                processes
                    .iter()
                    .flat_map(|(_, found)| found)
                    .map(|entry| Box::pin(entry.execution.wait_until(|state| state.settled()))),
            );
            tokio::select! {
                biased;
                _ = ended => {}
                () = ctx.cancel.cancelled() => return Err(ProtocolError::cancelled()),
                () = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
            }
        }
        let processes = processes
            .into_iter()
            .map(|(process_id, found)| match found {
                Ok(entry) => entry.execution.with_state(|state| {
                    if !state.settled() {
                        return ProcessWaitEntry::Running { process_id };
                    }
                    ProcessWaitEntry::Exited {
                        process_id,
                        exit: state.exit().cloned(),
                        stopped_by: state.stopped_by(),
                        error: state.error().cloned(),
                    }
                }),
                Err(error) => ProcessWaitEntry::Error { process_id, error },
            })
            .collect();
        Ok(WaitProcessesResponse { processes })
    }

    pub async fn write(
        &self,
        ctx: &RequestContext,
        params: WriteProcessParams,
    ) -> Result<WriteProcessResponse, ProtocolError> {
        self.maintain();
        let entry = self.lookup(ctx, &params.process_id).await?;
        let accepted_bytes = entry
            .execution
            .offer_input(params.data.as_slice(), params.close_input)?;
        Ok(WriteProcessResponse { accepted_bytes })
    }

    pub async fn terminate(
        &self,
        ctx: &RequestContext,
        params: TerminateProcessParams,
    ) -> Result<TerminateProcessResponse, ProtocolError> {
        self.maintain();
        let entry = self.lookup(ctx, &params.process_id).await?;
        let running = match params.signal {
            ProcessSignal::Interrupt => entry.execution.interrupt()?,
            ProcessSignal::Terminate => entry.execution.stop(StoppedBy::Terminate),
            ProcessSignal::Kill => entry.execution.stop(StoppedBy::Kill),
        };
        Ok(TerminateProcessResponse { running })
    }

    /// Refuses what a read may not ask for; `field` is the wire path of the
    /// object that carries the members, with a final dot unless it is the
    /// request itself.
    fn check_ceilings(
        &self,
        field: &str,
        max_bytes: u64,
        wait_ms: u64,
    ) -> Result<(), ProtocolError> {
        let config = &self.inner.config;
        for (name, value, ceiling) in [
            ("maxBytes", max_bytes, config.limits.max_read_bytes),
            ("waitMs", wait_ms, config.max_wait_ms),
        ] {
            if value > ceiling {
                return Err(ProtocolError::above_ceiling(
                    format!("{field}{name}"),
                    value,
                    ceiling,
                ));
            }
        }
        Ok(())
    }

    /// Claims `process_id` before any side effect: a running, retained,
    /// tombstoned or earlier-instance id is `alreadyExists`.
    fn reserve(&self, process_id: &ProcessId) -> Result<Reservation<'_>, ProtocolError> {
        let mut table = self.table();
        if table.slots.contains_key(process_id) {
            return Err(id_in_use(process_id));
        }
        table.slots.insert(process_id.clone(), Slot::Reserved);
        Ok(Reservation {
            inner: &self.inner,
            process_id: process_id.clone(),
            recorded: false,
            completed: false,
        })
    }

    /// The process under `process_id`. An id that a start is just spawning
    /// under is awaited, so nothing that follows a start overtakes it.
    async fn lookup(
        &self,
        ctx: &RequestContext,
        process_id: &ProcessId,
    ) -> Result<Arc<Entry>, ProtocolError> {
        let mut starts = self.inner.starts.subscribe();
        loop {
            starts.borrow_and_update();
            match self.table().slots.get(process_id) {
                Some(Slot::Live(entry)) => return Ok(entry.clone()),
                Some(Slot::Tombstone(ended)) => {
                    return Err(ProtocolError::not_found_because(
                        NotFoundReason::Expired,
                        format!(
                            "process {process_id} {ended} and its output is no longer retained"
                        ),
                    ));
                }
                Some(Slot::Restarted) => {
                    return Err(ProtocolError::not_found_because(
                        NotFoundReason::DaemonRestarted,
                        format!(
                            "process {process_id} was lost: the daemon restarted after its start"
                        ),
                    ));
                }
                None => {
                    return Err(ProtocolError::not_found(format!(
                        "unknown process id: {process_id}"
                    )));
                }
                Some(Slot::Reserved) => {}
            }
            tokio::select! {
                () = ctx.cancel.cancelled() => return Err(ProtocolError::cancelled()),
                _ = starts.changed() => {}
            }
        }
    }

    /// Evicts settled entries past their retention or beyond the budgets of
    /// exited processes, and forgets ids that are long gone. Beyond the
    /// budgets, output that somebody already has goes before output that
    /// nobody read, and then the oldest exit first.
    fn maintain(&self) {
        let limits = &self.inner.config.limits;
        let now = Instant::now();
        let after_read = Duration::from_millis(limits.retention_after_exit_ms);
        let unread = Duration::from_millis(limits.unread_retention_ms);
        let mut table = self.table();

        let mut settled = Vec::new();
        let mut evict = Vec::new();
        let mut total = 0;
        for (process_id, slot) in &table.slots {
            let Slot::Live(entry) = slot else {
                continue;
            };
            let Some((settled_at, retained)) = entry.execution.with_state(|state| {
                state
                    .settled_at()
                    .map(|at| (at, state.sink.log.retained_bytes()))
            }) else {
                continue;
            };
            let read_at = *lock(&entry.fully_read_at);
            let expired =
                read_at.is_some_and(|at| now >= at + after_read) || now >= settled_at + unread;
            if expired {
                evict.push(process_id.clone());
            } else {
                total += retained;
                let wanted = read_at.is_none() && !entry.fully_answered.load(Ordering::Relaxed);
                settled.push((wanted, settled_at, retained, process_id));
            }
        }
        let mut excess = settled.len().saturating_sub(MAX_EXITED);
        if excess > 0 || total > limits.max_exited_retained_bytes {
            settled.sort();
            for (_, _, retained, process_id) in settled {
                if excess == 0 && total <= limits.max_exited_retained_bytes {
                    break;
                }
                excess = excess.saturating_sub(1);
                total -= retained;
                evict.push(process_id.clone());
            }
        }

        for process_id in evict {
            let Some(Slot::Live(entry)) = table.slots.remove(&process_id) else {
                continue;
            };
            let ended = entry.execution.with_state(|state| {
                let mut ended = state
                    .exit()
                    .map_or_else(|| "ended".to_owned(), describe_exit);
                if let Some(stopped_by) = state.stopped_by() {
                    let _ = write!(ended, " (stopped by {stopped_by:?})");
                }
                // Readers a leftover keeps on the pipes outlive the entry;
                // they discard, and the retained output goes now.
                state.sink.log = OutputLog::default();
                ended
            });
            let group = entry.execution.group();
            if entry.execution.group_alive() {
                lock(&self.inner.leftover_groups)
                    .insert(group.ownership_key(), (group, process_id.clone()));
            } else {
                self.inner.records.remove(process_id.as_str());
            }
            table
                .slots
                .insert(process_id.clone(), Slot::Tombstone(ended));
            table.gone.push_back((process_id, now));
        }

        while let Some((_, since)) = table.gone.front() {
            if table.gone.len() <= MAX_GONE && now < *since + GONE_RETENTION {
                break;
            }
            let (process_id, _) = table.gone.pop_front().expect("front exists");
            // The record of a group that still runs stays for the next
            // instance.
            if let Some(Slot::Restarted) = table.slots.remove(&process_id)
                && !lock(&self.inner.leftover_groups)
                    .values()
                    .any(|(_, owner)| *owner == process_id)
            {
                self.inner.records.remove(process_id.as_str());
            }
        }
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        lock(&self.inner.table)
    }
}

/// Waits until a read from `start` has what it waits for or its time is
/// over; an error when it was cancelled.
async fn wait_for_output(
    execution: &Execution<ProcessOutput>,
    start: u64,
    read: &FirstRead,
    cancel: &CancellationToken,
) -> Result<(), ProtocolError> {
    if read.wait_ms == 0 {
        return Ok(());
    }
    let ready = execution.wait_until(|state| {
        state.settled()
            || match read.return_on {
                ReturnOn::AnyOutput => state.sink.log.end() > start,
                ReturnOn::Window => state.sink.log.end() - start >= read.max_bytes,
                ReturnOn::Exit => false,
            }
    });
    tokio::select! {
        biased;
        () = ready => Ok(()),
        () = cancel.cancelled() => Err(ProtocolError::cancelled()),
        () = tokio::time::sleep(Duration::from_millis(read.wait_ms)) => Ok(()),
    }
}

/// A page of output from `start`, with the state of the process.
fn page(execution: &Execution<ProcessOutput>, start: u64, max_bytes: u64) -> ReadProcessResponse {
    let (mut response, settled) = execution.with_state(|state| {
        let page = state.sink.log.page(start, max_bytes, MAX_PAGE_CHUNKS);
        let settled = state.settled();
        let response = ReadProcessResponse {
            output: OutputPage {
                chunks: page.chunks,
                next: page.next,
                end: state.sink.log.end(),
                gaps: page.gaps,
            },
            state: if settled {
                ExecState::Exited
            } else {
                ExecState::Running
            },
            exit: state.exit().filter(|_| settled).cloned(),
            stopped_by: state.stopped_by().filter(|_| settled),
            error: state.error().cloned(),
            pid: execution.pid(),
            leftovers: None,
        };
        (response, settled)
    });
    if settled {
        response.leftovers = execution.sample_leftovers();
    }
    response
}

/// The page returns the settled exit and leaves nothing unread.
fn is_complete(page: &ReadProcessResponse) -> bool {
    page.state == ExecState::Exited && page.output.next == page.output.end
}

fn id_in_use(process_id: &ProcessId) -> ProtocolError {
    ProtocolError::already_exists(format!("process id {process_id} is already in use"))
}

/// Whether a lookup found that the daemon never knew the id, as opposed to
/// one whose process is gone.
fn is_unknown_id(error: &ProtocolError) -> bool {
    matches!(
        error.data,
        environment_protocol::error::ErrorData::NotFound { reason: None }
    )
}

fn validate_pty(size: PtySize, input: &ExecInput) -> Result<(), ProtocolError> {
    let valid = 1..=PtySize::MAX_DIMENSION;
    if !valid.contains(&size.rows) || !valid.contains(&size.cols) {
        return Err(ProtocolError::invalid_field(
            "pty",
            format!("PTY rows and cols must be 1 to {}", PtySize::MAX_DIMENSION),
        ));
    }
    if matches!(input, ExecInput::Pipe {}) {
        return Err(ProtocolError::invalid_field(
            "command.input",
            "a PTY is the input; pipe input cannot be combined with pty",
        ));
    }
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use crate::exec::test_script as script;
    use std::collections::BTreeMap;

    use environment_protocol::{
        bytes::ByteChunk,
        data::{
            exec::{ExitStatus, GapReason},
            process::StartProcessParams,
            secret::{SecretDelivery, SecretEncoding, SecretVariable},
        },
        error::{ErrorData, PreconditionReason, ProtocolErrorKind},
    };

    use super::*;
    #[cfg(unix)]
    use environment_protocol::data::exec::SignalName;

    fn limits() -> ProcessLimits {
        ProcessLimits {
            max_read_bytes: 4 * 1024 * 1024,
            max_retained_output_bytes: 4 * 1024 * 1024,
            retention_after_exit_ms: 60_000,
            unread_retention_ms: 7_200_000,
            max_exited_retained_bytes: 64 * 1024 * 1024,
            terminate_grace_ms: 200,
            max_input_queue_bytes: 64 * 1024,
        }
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        state_dir: PathBuf,
        manager: ProcessManager,
    }

    fn fixture_with(limits: ProcessLimits) -> Fixture {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_owned();
        let state_dir = root.join("state");
        let manager = manager_at(&root, &state_dir, limits, "envd_first");
        Fixture {
            _temp: temp,
            root,
            state_dir,
            manager,
        }
    }

    fn fixture() -> Fixture {
        fixture_with(limits())
    }

    fn manager_at(
        root: &std::path::Path,
        state_dir: &std::path::Path,
        limits: ProcessLimits,
        instance: &str,
    ) -> ProcessManager {
        let confinement =
            Confinement::new(root.to_owned(), state_dir.to_owned()).expect("confinement");
        ProcessManager::new(ProcessConfig {
            cwd: root.to_owned(),
            confinement: Arc::new(confinement),
            state_dir: state_dir.to_owned(),
            secrets: Arc::new(SecretFiles::new(state_dir)),
            scrubbed_env: crate::config::scrubbed_env_names(),
            instance_id: DaemonInstanceId::new(instance).unwrap(),
            limits,
            max_wait_ms: 60_000,
            pty_supported: true,
            folders: FolderGate::default(),
        })
        .expect("manager")
    }

    #[test]
    fn runtime_tokens_are_not_inherited_by_commands() {
        const CHILD: &str = "LIGHTSPEED_TEST_RPC_SCRUB_CHILD";
        const TOKENS: [&str; 6] = [
            "LIGHTSPEED_API_TOKEN",
            "LIGHTSPEED_API_TOKEN_FILE",
            "LIGHTSPEED_API_TOKEN_PLATFORM",
            "LIGHTSPEED_API_TOKEN_OPERATOR_FILE",
            "LIGHTSPEED_PLATFORM_API_TOKEN",
            "LIGHTSPEED_PLATFORM_API_TOKEN_FILE",
        ];
        if std::env::var_os(CHILD).is_none() {
            // Give an isolated test process the environment. Never mutate the
            // concurrent test runner's process-wide environment.
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "process::tests::runtime_tokens_are_not_inherited_by_commands",
                ])
                .env(CHILD, "1")
                .envs(TOKENS.map(|name| (name, "fixture-runtime-secret-never-inherited")))
                .status()
                .expect("start isolated environment fixture");
            assert!(status.success(), "isolated environment fixture failed");
            return;
        }
        for name in TOKENS {
            assert!(
                std::env::var_os(name).is_some(),
                "fixture must contain {name}"
            );
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let fixture = fixture();
                #[cfg(unix)]
                let check = TOKENS
                    .map(|name| format!("test -z \"${{{name}+present}}\" || exit 1"))
                    .join("; ");
                #[cfg(windows)]
                let check = TOKENS
                    .map(|name| format!("if (Test-Path Env:{name}) {{ exit 1 }}"))
                    .join("; ");
                let params = shell("scrubbed", &check);
                fixture.manager.start(&ctx(), params).await.unwrap();
                let (_, response) = read_to_end(&fixture.manager, "scrubbed").await;
                assert_eq!(response.exit, Some(ExitStatus::Code { code: 0 }));
                #[cfg(unix)]
                {
                    let mut params = shell("scrubbed-pty", &check);
                    params.pty =
                        Some(environment_protocol::data::exec::PtySize { rows: 24, cols: 80 });
                    fixture.manager.start(&ctx(), params).await.unwrap();
                    let (_, response) = read_to_end(&fixture.manager, "scrubbed-pty").await;
                    assert_eq!(response.exit, Some(ExitStatus::Code { code: 0 }));
                }
            });
    }

    fn ctx() -> RequestContext {
        RequestContext::detached()
    }

    fn id(value: &str) -> ProcessId {
        ProcessId::new(value).unwrap()
    }

    fn shell(process_id: &str, script: &str) -> StartProcessParams {
        StartProcessParams {
            process_id: id(process_id),
            command: CommandSpec {
                argv: crate::exec::test_shell_argv(script),
                cwd: None,
                env: BTreeMap::new(),
                secret_env: BTreeMap::new(),
                secret_files: None,
                input: ExecInput::None {},
                timeout_ms: Some(30_000),
                folders: Vec::new(),
            },
            pty: None,
        }
    }

    fn read_params(process_id: &str, return_on: ReturnOn, wait_ms: u64) -> ReadProcessParams {
        ReadProcessParams {
            process_id: id(process_id),
            after: None,
            tail_bytes: None,
            ack: None,
            series_id: None,
            max_bytes: 4 * 1024 * 1024,
            wait_ms,
            return_on,
        }
    }

    fn first_read(return_on: ReturnOn, wait_ms: u64) -> FirstRead {
        FirstRead {
            max_bytes: 4 * 1024 * 1024,
            wait_ms,
            return_on,
        }
    }

    /// Starts and reads as one request whose answer arrives.
    async fn start_and_read(
        manager: &ProcessManager,
        params: StartProcessParams,
        read: FirstRead,
    ) -> Result<ReadProcessResponse, ProtocolError> {
        let answer = written(manager.start(&ctx(), params.and_read(read)).await?);
        let page = *answer.read.expect("a start with read answers the page");
        assert_eq!(answer.pid, page.pid);
        Ok(page)
    }

    async fn wait_for(
        manager: &ProcessManager,
        process_ids: &[&str],
        wait_ms: u64,
    ) -> Vec<ProcessWaitEntry> {
        let params = WaitProcessesParams {
            process_ids: process_ids.iter().copied().map(id).collect(),
            wait_ms,
        };
        let answer = manager.wait(&ctx(), params).await.expect("wait");
        let answered: Vec<&str> = answer
            .processes
            .iter()
            .map(|entry| entry.process_id().as_str())
            .collect();
        assert_eq!(answered, process_ids, "one entry per id, in order");
        answer.processes
    }

    async fn stop(manager: &ProcessManager, process_id: &str) {
        manager
            .terminate(
                &ctx(),
                TerminateProcessParams {
                    process_id: id(process_id),
                    signal: ProcessSignal::Kill,
                },
            )
            .await
            .expect("kill");
    }

    fn written<T>(reply: Reply<T>) -> T {
        if let Some(hook) = reply.on_written {
            hook();
        }
        reply.value
    }

    fn data(response: &ReadProcessResponse) -> Vec<u8> {
        response
            .output
            .chunks
            .iter()
            .flat_map(|chunk| chunk.data.as_slice().to_vec())
            .collect()
    }

    /// Cursor reads until the settled exit with nothing left unread.
    async fn read_to_end(
        manager: &ProcessManager,
        process_id: &str,
    ) -> (Vec<u8>, ReadProcessResponse) {
        let mut bytes = Vec::new();
        loop {
            let reply = manager
                .read(&ctx(), read_params(process_id, ReturnOn::AnyOutput, 10_000))
                .await
                .expect("read");
            let response = written(reply);
            bytes.extend(data(&response));
            if response.state == ExecState::Exited && response.output.next == response.output.end {
                return (bytes, response);
            }
        }
    }

    fn not_found_reason(error: &ProtocolError) -> Option<NotFoundReason> {
        match &error.data {
            ErrorData::NotFound { reason } => *reason,
            _ => panic!("expected notFound, got {error:?}"),
        }
    }

    #[cfg(unix)]
    async fn wait_for_pid_file(path: &std::path::Path) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(content) = std::fs::read_to_string(path)
                && let Ok(pid) = content.trim().parse()
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "pid file was not written");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    fn process_alive(pid: i32) -> bool {
        rustix::process::Pid::from_raw(pid)
            .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
    }

    #[cfg(unix)]
    fn kill(pid: i32) {
        let _ = rustix::process::kill_process(
            rustix::process::Pid::from_raw(pid).expect("pid"),
            rustix::process::Signal::KILL,
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reports_both_streams_exit_code_and_pid() {
        let fixture = fixture();
        let started = fixture
            .manager
            .start(
                &ctx(),
                shell(
                    "p1",
                    script(
                        "printf out; printf err >&2; exit 3",
                        "[Console]::Out.Write('out'); [Console]::Error.Write('err'); exit 3",
                    ),
                ),
            )
            .await
            .expect("start");
        let (bytes, response) = read_to_end(&fixture.manager, "p1").await;
        assert_eq!(response.pid, started.value.pid);
        assert_eq!(response.exit, Some(ExitStatus::Code { code: 3 }));
        assert_eq!(response.stopped_by, None);
        assert!(
            response.leftovers.is_none(),
            "unexpected leftovers: {:?}",
            response.leftovers
        );
        // The two streams interleave in arrival order.
        let mut sorted = bytes;
        sorted.sort_unstable();
        let mut expected = b"outerr".to_vec();
        expected.sort_unstable();
        assert_eq!(sorted, expected);
        assert_eq!(response.output.end, 6);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn large_bytes_input_never_blocks_the_start() {
        // More input than any pipe buffer, to a child that writes before it
        // has read everything: the start must not wait for the input.
        let fixture = fixture();
        let input: Vec<u8> = (0..1024 * 1024u32).map(|i| b'a' + (i % 26) as u8).collect();
        let mut params = shell(
            "cat",
            script(
                "cat",
                "[Console]::OpenStandardInput().CopyTo([Console]::OpenStandardOutput())",
            ),
        );
        params.command.input = ExecInput::Bytes {
            data: ByteChunk::from(input.clone()),
        };
        tokio::time::timeout(
            Duration::from_secs(5),
            fixture.manager.start(&ctx(), params),
        )
        .await
        .expect("the start answers at once")
        .expect("start");
        let (bytes, response) = read_to_end(&fixture.manager, "cat").await;
        assert_eq!(response.exit, Some(ExitStatus::Code { code: 0 }));
        assert_eq!(bytes, input, "every byte went through");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_large_pty_write_never_freezes_the_daemon() {
        // A PTY child that never reads: a write must not block the runtime
        // thread under the entry lock until the child is killed.
        let fixture = fixture();
        let mut params = shell("pty", script("sleep 30", "Start-Sleep -Seconds 30"));
        params.pty = Some(PtySize { rows: 24, cols: 80 });
        fixture.manager.start(&ctx(), params).await.expect("start");
        let chunk = vec![b'x'; 16 * 1024];
        let mut accepted = 0;
        for _ in 0..64 {
            let write = tokio::time::timeout(
                Duration::from_secs(1),
                fixture.manager.write(
                    &ctx(),
                    WriteProcessParams {
                        process_id: id("pty"),
                        data: ByteChunk::from(chunk.clone()),
                        close_input: false,
                    },
                ),
            )
            .await
            .expect("a write answers without blocking")
            .expect("write");
            accepted += write.accepted_bytes;
        }
        // Whether the terminal blocks or discards input a child never reads
        // differs by platform; either way no write may exceed what was sent.
        assert!(accepted <= 64 * 16 * 1024);
        // The runtime thread is free, and a kill still works.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let terminated = fixture
            .manager
            .terminate(
                &ctx(),
                TerminateProcessParams {
                    process_id: id("pty"),
                    signal: ProcessSignal::Kill,
                },
            )
            .await
            .expect("kill");
        assert!(terminated.running);
        let (_, response) = read_to_end(&fixture.manager, "pty").await;
        assert_eq!(response.stopped_by, Some(StoppedBy::Kill));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pipe_input_streams_until_closed() {
        let fixture = fixture();
        let mut params = shell(
            "pipe",
            script(
                "cat; echo done",
                "[Console]::OpenStandardInput().CopyTo([Console]::OpenStandardOutput()); [Console]::Write(\"done`n\")",
            ),
        );
        params.command.input = ExecInput::Pipe {};
        fixture.manager.start(&ctx(), params).await.expect("start");
        let write = |data: &'static [u8], close_input| WriteProcessParams {
            process_id: id("pipe"),
            data: ByteChunk::from(data),
            close_input,
        };
        assert_eq!(
            fixture
                .manager
                .write(&ctx(), write(b"hello ", false))
                .await
                .unwrap()
                .accepted_bytes,
            6
        );
        assert_eq!(
            fixture
                .manager
                .write(&ctx(), write(b"world\n", true))
                .await
                .unwrap()
                .accepted_bytes,
            6
        );
        let (bytes, response) = read_to_end(&fixture.manager, "pipe").await;
        assert_eq!(bytes, b"hello world\ndone\n");
        assert_eq!(response.exit, Some(ExitStatus::Code { code: 0 }));
        let error = fixture
            .manager
            .write(&ctx(), write(b"late", false))
            .await
            .unwrap_err();
        assert!(matches!(
            error.data,
            ErrorData::FailedPrecondition {
                reason: PreconditionReason::InputClosed
            }
        ));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn nothing_is_typed_into_a_terminal_after_its_command_exited() {
        let fixture = fixture();
        // The leftover keeps the terminal open, so an echo would be captured.
        let mut params = shell("pty", "trap '' HUP; sleep 1 & printf done");
        params.pty = Some(PtySize { rows: 24, cols: 80 });
        fixture.manager.start(&ctx(), params).await.expect("start");
        let (bytes, _) = read_to_end(&fixture.manager, "pty").await;
        assert_eq!(String::from_utf8_lossy(&bytes), "done");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn closing_a_terminals_input_ends_it_also_within_a_line() {
        let fixture = fixture();
        for (name, typed, expected) in [
            ("line", "abc\n", "abc\r\nabc\r\ndone"),
            ("within", "abc", "abcabcdone"),
        ] {
            let mut params = shell(name, "cat; printf done");
            params.pty = Some(PtySize { rows: 24, cols: 80 });
            fixture.manager.start(&ctx(), params).await.expect("start");
            let write = WriteProcessParams {
                process_id: id(name),
                data: ByteChunk::from(typed.as_bytes()),
                close_input: true,
            };
            fixture.manager.write(&ctx(), write).await.expect("write");
            let (bytes, response) = read_to_end(&fixture.manager, name).await;
            // macOS shows the end of input and moves the cursor back over it.
            let shown = String::from_utf8_lossy(&bytes).replace("^D\u{8}\u{8}", "");
            assert_eq!(shown, expected);
            assert_eq!(response.exit, Some(ExitStatus::Code { code: 0 }));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_cursor_moves_only_once_the_reply_is_written() {
        let fixture = fixture();
        fixture
            .manager
            .start(
                &ctx(),
                shell(
                    "cursor",
                    script(
                        "printf first; sleep 30",
                        "[Console]::Write('first'); Start-Sleep -Seconds 30",
                    ),
                ),
            )
            .await
            .expect("start");
        let lost = fixture
            .manager
            .read(&ctx(), read_params("cursor", ReturnOn::AnyOutput, 5_000))
            .await
            .expect("read");
        assert_eq!(data(&lost.value), b"first");
        // The connection dropped before the frame went out: no hook runs.
        drop(lost);
        let again = written(
            fixture
                .manager
                .read(&ctx(), read_params("cursor", ReturnOn::AnyOutput, 5_000))
                .await
                .expect("read again"),
        );
        assert_eq!(data(&again), b"first", "nothing was consumed");
        let after = fixture
            .manager
            .read(&ctx(), read_params("cursor", ReturnOn::AnyOutput, 0))
            .await
            .expect("read after commit")
            .value;
        assert!(after.output.chunks.is_empty());
        assert_eq!(after.output.next, 5);

        // A cancelled wait answers aborted and consumes nothing either.
        let cancelled = ctx();
        cancelled.cancel.cancel();
        let error = fixture
            .manager
            .read(&cancelled, read_params("cursor", ReturnOn::Exit, 5_000))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::Aborted);
        fixture
            .manager
            .terminate(
                &ctx(),
                TerminateProcessParams {
                    process_id: id("cursor"),
                    signal: ProcessSignal::Kill,
                },
            )
            .await
            .expect("kill");
    }

    /// One read of a finished process, whose answer was written, whether or
    /// not anybody got it.
    async fn read_page(manager: &ProcessManager, series_id: Option<&str>, max: u64) -> Vec<u8> {
        let params = ReadProcessParams {
            series_id: series_id.map(str::to_owned),
            max_bytes: max,
            ..read_params("series", ReturnOn::Exit, 10_000)
        };
        data(&written(manager.read(&ctx(), params).await.expect("read")))
    }

    fn eight_bytes() -> StartProcessParams {
        shell(
            "series",
            script("printf abcdefgh", "[Console]::Write('abcdefgh')"),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_series_that_begins_again_gets_its_lost_answers_again() {
        let fixture = fixture();
        let manager = &fixture.manager;
        manager.start(&ctx(), eight_bytes()).await.expect("start");
        assert_eq!(read_page(manager, Some("one"), 3).await, b"abc");
        assert_eq!(read_page(manager, None, 2).await, b"de");
        // A look at the state takes nothing and is no part of any series.
        assert_eq!(read_page(manager, None, 0).await, b"");
        for _ in 0..2 {
            assert_eq!(read_page(manager, Some("one"), 3).await, b"abc");
        }
        assert_eq!(read_page(manager, None, 2).await, b"de");

        // Another name begins where the cursor is, and ends the last series.
        for _ in 0..2 {
            assert_eq!(read_page(manager, Some("two"), 2).await, b"fg");
        }
        for _ in 0..2 {
            assert_eq!(
                read_page(manager, Some("one"), 9).await,
                b"h",
                "a complete read can begin again as well"
            );
        }
        assert_eq!(read_page(manager, None, 9).await, b"");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_late_answer_of_a_lost_read_does_not_move_the_cursor() {
        let fixture = fixture();
        let manager = &fixture.manager;
        manager.start(&ctx(), eight_bytes()).await.expect("start");
        let params = ReadProcessParams {
            series_id: Some("one".to_owned()),
            ..read_params("series", ReturnOn::Exit, 10_000)
        };
        // Its connection broke, but the daemon doesn't know that yet.
        let late = manager.read(&ctx(), params).await.expect("read");
        assert_eq!(read_page(manager, Some("one"), 3).await, b"abc");
        assert_eq!(data(&written(late)), b"abcdefgh");
        assert_eq!(read_page(manager, None, 9).await, b"defgh");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_repeated_start_begins_the_reads_after_it_again() {
        let fixture = fixture();
        let manager = &fixture.manager;
        let read = FirstRead {
            max_bytes: 3,
            ..first_read(ReturnOn::Exit, 10_000)
        };
        for _ in 0..2 {
            let page = start_and_read(manager, eight_bytes(), read)
                .await
                .expect("start");
            assert_eq!(data(&page), b"abc");
            assert_eq!(read_page(manager, None, 2).await, b"de");
            assert_eq!(read_page(manager, Some("rest"), 9).await, b"fgh");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_series_needs_a_valid_name_and_reads_from_the_cursor() {
        let fixture = fixture();
        let manager = &fixture.manager;
        manager.start(&ctx(), eight_bytes()).await.expect("start");
        let named = |series_id: &str| ReadProcessParams {
            series_id: Some(series_id.to_owned()),
            ..read_params("series", ReturnOn::Exit, 10_000)
        };
        for refused in [
            named(""),
            named(&"x".repeat(129)),
            ReadProcessParams {
                after: Some(0),
                ..named("one")
            },
            ReadProcessParams {
                tail_bytes: Some(1),
                ..named("one")
            },
            ReadProcessParams {
                ack: Some(0),
                ..named("one")
            },
        ] {
            let error = manager.read(&ctx(), refused).await.unwrap_err();
            assert!(
                matches!(
                    &error.data,
                    ErrorData::InvalidParams { field: Some(field), .. } if field == "seriesId"
                ),
                "{error:?}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_end_of_a_large_output_survives_and_exit_waits_for_it() {
        // A command that prints far more than is retained and then its
        // summary: the read at exit shows the head, one gap and the end.
        let fixture = fixture_with(ProcessLimits {
            max_retained_output_bytes: 64 * 1024,
            ..limits()
        });
        fixture
            .manager
            .start(
                &ctx(),
                shell(
                    "build",
                    script("i=0; while [ $i -lt 20000 ]; do echo line-$i; i=$((i+1)); done; echo 'FAILED: 3 tests'", "for ($i=0; $i -lt 20000; $i++) { [Console]::Write(\"line-$i`n\") }; [Console]::Write(\"FAILED: 3 tests`n\")"),
                ),
            )
            .await
            .expect("start");
        let response = written(
            fixture
                .manager
                .read(&ctx(), read_params("build", ReturnOn::Exit, 30_000))
                .await
                .expect("read"),
        );
        assert_eq!(response.state, ExecState::Exited);
        assert_eq!(
            response.output.next, response.output.end,
            "nothing left unread"
        );
        assert_eq!(response.output.gaps.len(), 1);
        assert_eq!(response.output.gaps[0].reason, GapReason::Overflow);
        let text = String::from_utf8(data(&response)).unwrap();
        assert!(text.starts_with("line-0\n"));
        assert!(
            text.ends_with("FAILED: 3 tests\n"),
            "the summary at the end survives"
        );
        let gap = response.output.gaps[0].omitted_bytes;
        assert_eq!(text.len() as u64 + gap, response.output.end);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pages_at_explicit_offsets_never_consume_and_tail_reads_start_at_the_end() {
        let fixture = fixture();
        fixture
            .manager
            .start(
                &ctx(),
                shell(
                    "pages",
                    script("printf abcdefgh", "[Console]::Write('abcdefgh')"),
                ),
            )
            .await
            .expect("start");
        let mut params = read_params("pages", ReturnOn::Exit, 10_000);
        // `after` past the output produced so far is refused before any
        // wait, so settle the process first with a non-consuming read.
        params.after = Some(0);
        let settled = written(fixture.manager.read(&ctx(), params.clone()).await.unwrap());
        assert_eq!(settled.state, ExecState::Exited);
        assert_eq!(settled.output.end, 8);
        params.after = Some(2);
        params.max_bytes = 3;
        let page = written(fixture.manager.read(&ctx(), params.clone()).await.unwrap());
        assert_eq!(data(&page), b"cde");
        assert_eq!(page.output.next, 5);
        params.after = None;
        params.tail_bytes = Some(2);
        let tail = written(fixture.manager.read(&ctx(), params.clone()).await.unwrap());
        assert_eq!(data(&tail), b"gh");
        params.tail_bytes = None;
        params.after = Some(9);
        let error = fixture.manager.read(&ctx(), params).await.unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::InvalidParams);
        let (all, _) = read_to_end(&fixture.manager, "pages").await;
        assert_eq!(all, b"abcdefgh", "offset reads left the cursor at 0");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_duplicate_id_runs_nothing() {
        let fixture = fixture();
        let command_script = script(
            "echo run >> runs.txt",
            "[IO.File]::AppendAllText((Join-Path $pwd 'runs.txt'), \"run`n\")",
        );
        fixture
            .manager
            .start(&ctx(), shell("dup", command_script))
            .await
            .expect("start");
        let error = fixture
            .manager
            .start(&ctx(), shell("dup", command_script))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::AlreadyExists);
        read_to_end(&fixture.manager, "dup").await;
        let runs = std::fs::read_to_string(fixture.root.join("runs.txt")).unwrap();
        assert_eq!(runs, "run\n", "the command ran once");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_start_with_a_read_answers_a_finished_command_at_once() {
        let fixture = fixture();
        let page = start_and_read(
            &fixture.manager,
            shell(
                "short",
                script("printf done; exit 3", "[Console]::Write('done'); exit 3"),
            ),
            first_read(ReturnOn::Exit, 10_000),
        )
        .await
        .expect("start");
        assert_eq!(data(&page), b"done");
        assert_eq!(page.state, ExecState::Exited);
        assert_eq!(page.exit, Some(ExitStatus::Code { code: 3 }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reads_go_on_where_the_page_of_a_start_ended() {
        let fixture = fixture();
        let mut params = shell(
            "talk",
            script(
                "printf first; cat",
                "[Console]::Write('first'); [Console]::OpenStandardInput().CopyTo([Console]::OpenStandardOutput())",
            ),
        );
        params.command.input = ExecInput::Pipe {};
        let page = start_and_read(
            &fixture.manager,
            params,
            first_read(ReturnOn::AnyOutput, 10_000),
        )
        .await
        .expect("start");
        assert_eq!(data(&page), b"first");
        assert_eq!(page.state, ExecState::Running);
        assert_eq!(page.exit, None);
        fixture
            .manager
            .write(
                &ctx(),
                WriteProcessParams {
                    process_id: id("talk"),
                    data: ByteChunk::from(&b" second"[..]),
                    close_input: true,
                },
            )
            .await
            .expect("write");
        let (rest, _) = read_to_end(&fixture.manager, "talk").await;
        assert_eq!(rest, b" second");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_repeated_start_with_a_read_finds_the_process_and_its_whole_output() {
        let fixture = fixture();
        let command = |variable: &str| {
            let mut params = shell(
                "once",
                script(
                    "echo run >> runs.txt; printf output",
                    "[IO.File]::AppendAllText((Join-Path $pwd 'runs.txt'), \"run`n\"); [Console]::Write('output')",
                ),
            );
            params.command.env = BTreeMap::from([("TOKEN".to_owned(), variable.to_owned())]);
            params
        };
        let read = first_read(ReturnOn::Exit, 10_000);
        let first = start_and_read(&fixture.manager, command("a"), read)
            .await
            .expect("start");
        assert_eq!(data(&first), b"output");
        // Its answer was written to a connection that broke. The variables may
        // have changed since.
        let again = start_and_read(&fixture.manager, command("b"), read)
            .await
            .expect("repeated start");
        assert_eq!(again, first);
        let runs = std::fs::read_to_string(fixture.root.join("runs.txt")).unwrap();
        assert_eq!(runs, "run\n", "the command ran once");

        // Neither another command nor another terminal is a repeated start,
        // and a start without a read never is.
        let mut other_pty = command("a");
        other_pty.pty = Some(PtySize { rows: 24, cols: 80 });
        for other in [shell("once", "exit 1"), other_pty] {
            let error = start_and_read(&fixture.manager, other, read)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ProtocolErrorKind::AlreadyExists);
        }
        let error = fixture
            .manager
            .start(&ctx(), command("a"))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::AlreadyExists);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_start_is_repeated_even_if_the_command_removed_its_directory() {
        let fixture = fixture();
        let directory = fixture.root.canonicalize().unwrap().join("gone");
        std::fs::create_dir(&directory).unwrap();
        let mut params = shell("cleanup", "rm -r \"$PWD\"; printf removed");
        params.command.cwd = Some(
            environment_protocol::paths::EnvironmentPath::new(directory.to_str().unwrap()).unwrap(),
        );
        for _ in 0..2 {
            let page = start_and_read(
                &fixture.manager,
                params.clone(),
                first_read(ReturnOn::Exit, 10_000),
            )
            .await
            .expect("start");
            assert_eq!(data(&page), b"removed");
        }
        // A command that cannot start uses no id up.
        params.process_id = id("never");
        for _ in 0..2 {
            let error = start_and_read(
                &fixture.manager,
                params.clone(),
                first_read(ReturnOn::Exit, 0),
            )
            .await
            .unwrap_err();
            assert_eq!(
                error.data,
                ErrorData::ProcessFailed {
                    reason: Some(environment_protocol::error::StartFailure::WorkingDirectory)
                }
            );
        }
        let records = fixture.manager.inner.records.all().unwrap();
        assert_eq!(records.len(), 1, "{records:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn attempts_of_one_start_at_the_same_time_run_it_once() {
        let fixture = fixture();
        let attempts: Vec<_> = (0..8)
            .map(|_| {
                let manager = fixture.manager.clone();
                tokio::spawn(async move {
                    let command = shell(
                        "race",
                        script(
                            "echo run >> runs.txt",
                            "[IO.File]::AppendAllText((Join-Path $pwd 'runs.txt'), \"run`n\")",
                        ),
                    );
                    start_and_read(&manager, command, first_read(ReturnOn::Exit, 30_000)).await
                })
            })
            .collect();
        for attempt in attempts {
            let page = attempt.await.expect("task").expect("start");
            assert_eq!(page.exit, Some(ExitStatus::Code { code: 0 }));
        }
        let runs = std::fs::read_to_string(fixture.root.join("runs.txt")).unwrap();
        assert_eq!(runs, "run\n");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_cancelled_wait_still_answers_the_start() {
        let fixture = fixture();
        let cancelled = ctx();
        cancelled.cancel.cancel();
        let params = shell("long", script("sleep 30", "Start-Sleep -Seconds 30"))
            .and_read(first_read(ReturnOn::Exit, 30_000));
        let answer = tokio::time::timeout(
            Duration::from_secs(5),
            fixture.manager.start(&cancelled, params),
        )
        .await
        .expect("the wait ends")
        .expect("start");
        assert_eq!(answer.value.read.unwrap().state, ExecState::Running);
        stop(&fixture.manager, "long").await;

        let mut above = first_read(ReturnOn::Exit, 60_001);
        let error = start_and_read(&fixture.manager, shell("above", "exit 0"), above)
            .await
            .unwrap_err();
        assert!(matches!(
            &error.data,
            ErrorData::InvalidParams { field: Some(field), .. } if field == "read.waitMs"
        ));
        above.wait_ms = 0;
        above.max_bytes = u64::MAX;
        let error = start_and_read(&fixture.manager, shell("above", "exit 0"), above)
            .await
            .unwrap_err();
        assert!(matches!(
            &error.data,
            ErrorData::InvalidParams { field: Some(field), .. } if field == "read.maxBytes"
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn only_a_read_starts_the_short_retention() {
        let fixture = fixture_with(ProcessLimits {
            retention_after_exit_ms: 50,
            ..limits()
        });
        let command = || shell("kept", script("printf x", "[Console]::Write('x')"));
        let read = first_read(ReturnOn::Exit, 10_000);
        start_and_read(&fixture.manager, command(), read)
            .await
            .expect("start");
        assert!(matches!(
            wait_for(&fixture.manager, &["kept"], 0).await[0],
            ProcessWaitEntry::Exited { .. }
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
        // The answer may have been lost, so the output is still there.
        let page = start_and_read(&fixture.manager, command(), read)
            .await
            .expect("repeated start");
        assert_eq!(data(&page), b"x");

        read_to_end(&fixture.manager, "kept").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let error = start_and_read(&fixture.manager, command(), read)
            .await
            .unwrap_err();
        assert_eq!(not_found_reason(&error), Some(NotFoundReason::Expired));
        let [ProcessWaitEntry::Error { error, .. }] =
            &wait_for(&fixture.manager, &["kept"], 10_000).await[..]
        else {
            panic!("an evicted process has no state");
        };
        assert_eq!(not_found_reason(error), Some(NotFoundReason::Expired));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn exited_processes_are_bounded_in_number() {
        let fixture = fixture();
        for number in 0..=MAX_EXITED {
            start_and_read(
                &fixture.manager,
                shell(&format!("p{number}"), script("true", "exit 0")),
                first_read(ReturnOn::Exit, 10_000),
            )
            .await
            .expect("start");
        }
        let entries = wait_for(&fixture.manager, &["p0", "p1"], 0).await;
        assert!(matches!(entries[0], ProcessWaitEntry::Error { .. }));
        assert!(matches!(entries[1], ProcessWaitEntry::Exited { .. }));
    }

    /// Nobody has seen the end of a command that was left running, so the
    /// short commands after it must not push it out.
    #[tokio::test(flavor = "current_thread")]
    async fn output_that_nobody_read_outlives_output_that_was_answered() {
        let fixture = fixture_with(ProcessLimits {
            max_exited_retained_bytes: 40,
            ..limits()
        });
        let manager = &fixture.manager;
        manager
            .start(
                &ctx(),
                shell(
                    "unread",
                    script("printf result", "[Console]::Write('result')"),
                ),
            )
            .await
            .expect("start");
        wait_for(manager, &["unread"], 10_000).await;
        for number in 0..=MAX_EXITED {
            start_and_read(
                manager,
                shell(
                    &format!("p{number}"),
                    script("printf 0123456789", "[Console]::Write('0123456789')"),
                ),
                first_read(ReturnOn::Exit, 10_000),
            )
            .await
            .expect("start");
        }
        assert!(matches!(
            wait_for(manager, &["p0"], 0).await[0],
            ProcessWaitEntry::Error { .. }
        ));
        assert_eq!(read_to_end(manager, "unread").await.0, b"result");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_wait_ends_with_the_first_process_and_reads_nothing() {
        let fixture = fixture();
        let mut talker = shell(
            "ends",
            script(
                "printf output; cat; exit 4",
                "[Console]::Write('output'); [Console]::OpenStandardInput().CopyTo([Console]::OpenStandardOutput()); exit 4",
            ),
        );
        talker.command.input = ExecInput::Pipe {};
        fixture.manager.start(&ctx(), talker).await.expect("start");
        fixture
            .manager
            .start(
                &ctx(),
                shell("runs", script("sleep 30", "Start-Sleep -Seconds 30")),
            )
            .await
            .expect("start");

        // Output ends no wait, and neither does its time end a process.
        let started = Instant::now();
        let entries = wait_for(&fixture.manager, &["runs", "ends"], 300).await;
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(entries.iter().all(ProcessWaitEntry::is_running));

        let manager = fixture.manager.clone();
        let waiting =
            tokio::spawn(async move { wait_for(&manager, &["runs", "ends"], 30_000).await });
        tokio::task::yield_now().await;
        fixture
            .manager
            .write(
                &ctx(),
                WriteProcessParams {
                    process_id: id("ends"),
                    data: ByteChunk::default(),
                    close_input: true,
                },
            )
            .await
            .expect("close input");
        let entries = tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the wait ends with the process")
            .expect("task");
        assert!(entries[0].is_running());
        assert_eq!(
            entries[1],
            ProcessWaitEntry::Exited {
                process_id: id("ends"),
                exit: Some(ExitStatus::Code { code: 4 }),
                stopped_by: None,
                error: None,
            }
        );
        let (bytes, _) = read_to_end(&fixture.manager, "ends").await;
        assert_eq!(bytes, b"output", "nothing was consumed");

        stop(&fixture.manager, "runs").await;
        assert!(matches!(
            wait_for(&fixture.manager, &["runs"], 10_000).await[0],
            ProcessWaitEntry::Exited {
                stopped_by: Some(StoppedBy::Kill),
                ..
            }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_wait_names_unknown_ids_at_once_and_is_bounded() {
        let fixture = fixture();
        fixture
            .manager
            .start(
                &ctx(),
                shell("runs", script("sleep 30", "Start-Sleep -Seconds 30")),
            )
            .await
            .expect("start");
        let started = Instant::now();
        let entries = wait_for(&fixture.manager, &["runs", "never"], 30_000).await;
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(entries[0].is_running());
        let ProcessWaitEntry::Error { error, .. } = &entries[1] else {
            panic!("an unknown id has no state");
        };
        assert_eq!(not_found_reason(error), None);

        let params = |process_ids: Vec<ProcessId>, wait_ms| WaitProcessesParams {
            process_ids,
            wait_ms,
        };
        for refused in [
            params(Vec::new(), 0),
            params(vec![id("runs"); MAX_WAIT_PROCESSES as usize + 1], 0),
            params(vec![id("runs")], 60_001),
        ] {
            let error = fixture.manager.wait(&ctx(), refused).await.unwrap_err();
            assert_eq!(error.kind(), ProtocolErrorKind::InvalidParams);
        }
        let cancelled = ctx();
        cancelled.cancel.cancel();
        let error = fixture
            .manager
            .wait(&cancelled, params(vec![id("runs")], 30_000))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::Aborted);
        stop(&fixture.manager, "runs").await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unread_exited_processes_expire_into_tombstones() {
        let fixture = fixture_with(ProcessLimits {
            unread_retention_ms: 50,
            ..limits()
        });
        fixture
            .manager
            .start(&ctx(), shell("old", script("true", "exit 0")))
            .await
            .expect("start");
        for _ in 0..200 {
            if fixture.manager.running_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(process_group::OUTPUT_DRAIN_GRACE + Duration::from_millis(100)).await;
        fixture.manager.running_count().await;
        let error = fixture
            .manager
            .read(&ctx(), read_params("old", ReturnOn::Exit, 0))
            .await
            .unwrap_err();
        assert_eq!(not_found_reason(&error), Some(NotFoundReason::Expired));
        let error = fixture
            .manager
            .start(&ctx(), shell("old", script("true", "exit 0")))
            .await
            .unwrap_err();
        assert_eq!(
            error.kind(),
            ProtocolErrorKind::AlreadyExists,
            "a tombstoned id is not reused"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unknown_handles_are_not_found_on_every_method() {
        let fixture = fixture();
        let read = fixture
            .manager
            .read(&ctx(), read_params("nope", ReturnOn::Exit, 0))
            .await
            .unwrap_err();
        assert_eq!(not_found_reason(&read), None);
        let write = fixture
            .manager
            .write(
                &ctx(),
                WriteProcessParams {
                    process_id: id("nope"),
                    data: ByteChunk::default(),
                    close_input: true,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(write.kind(), ProtocolErrorKind::NotFound);
        let terminate = fixture
            .manager
            .terminate(
                &ctx(),
                TerminateProcessParams {
                    process_id: id("nope"),
                    signal: ProcessSignal::Kill,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(terminate.kind(), ProtocolErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn signal_deaths_are_named_on_pipes_and_ptys() {
        let fixture = fixture();
        fixture
            .manager
            .start(&ctx(), shell("segv", "kill -SEGV $$"))
            .await
            .expect("start");
        let mut pty = shell("pty-term", "kill -TERM $$");
        pty.pty = Some(PtySize { rows: 24, cols: 80 });
        fixture.manager.start(&ctx(), pty).await.expect("start PTY");
        let (_, segv) = read_to_end(&fixture.manager, "segv").await;
        assert!(matches!(
            segv.exit,
            Some(ExitStatus::Signal { ref signal, .. }) if signal == &SignalName::new("SIGSEGV").unwrap()
        ));
        let (_, term) = read_to_end(&fixture.manager, "pty-term").await;
        assert_eq!(
            term.exit,
            Some(ExitStatus::Signal {
                signal: SignalName::new("SIGTERM").unwrap(),
                core_dumped: false,
            }),
            "a PTY signal death is not exit code 1"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn terminate_escalates_to_kill_after_the_grace() {
        let fixture = fixture();
        fixture
            .manager
            .start(&ctx(), shell("stubborn", "trap '' TERM; sleep 30"))
            .await
            .expect("start");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let terminated = fixture
            .manager
            .terminate(
                &ctx(),
                TerminateProcessParams {
                    process_id: id("stubborn"),
                    signal: ProcessSignal::Terminate,
                },
            )
            .await
            .expect("terminate");
        assert!(terminated.running);
        let (_, response) = read_to_end(&fixture.manager, "stubborn").await;
        assert_eq!(response.stopped_by, Some(StoppedBy::Terminate));
        assert_eq!(
            response.exit,
            Some(ExitStatus::Signal {
                signal: SignalName::new("SIGKILL").unwrap(),
                core_dumped: false,
            })
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_timeout_stops_the_group() {
        let fixture = fixture();
        let mut params = shell("slow", "sleep 30 & echo $! > orphan.pid; sleep 30");
        params.command.timeout_ms = Some(200);
        fixture.manager.start(&ctx(), params).await.expect("start");
        let orphan = wait_for_pid_file(&fixture.root.join("orphan.pid")).await;
        let (_, response) = read_to_end(&fixture.manager, "slow").await;
        assert_eq!(response.stopped_by, Some(StoppedBy::Timeout));
        for _ in 0..100 {
            if !process_alive(orphan) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!process_alive(orphan), "the group was stopped");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn natural_exit_keeps_and_reports_leftovers() {
        let fixture = fixture();
        fixture
            .manager
            .start(
                &ctx(),
                shell(
                    "service",
                    "nohup sleep 30 >/dev/null 2>&1 & echo $! > orphan.pid; exit 0",
                ),
            )
            .await
            .expect("start");
        let orphan = wait_for_pid_file(&fixture.root.join("orphan.pid")).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (_, response) = read_to_end(&fixture.manager, "service").await;
        let leftovers = response.leftovers.expect("leftovers reported");
        assert_eq!(leftovers.processes[0].pid, orphan as u32);
        assert!(process_alive(orphan), "never swept on natural exit");
        assert_eq!(fixture.manager.leftover_group_count(), 1);
        assert_eq!(fixture.manager.running_count().await, 0);
        kill(orphan);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test(flavor = "current_thread")]
    async fn a_restarted_daemon_ends_running_commands_and_remembers_their_ids() {
        let fixture = fixture();
        // One command is a tree that ignores the polite signal. The root of
        // the other is gone by the time the daemon starts again.
        for (process_id, command) in [
            (
                "tree",
                "trap '' TERM; sleep 30 & echo $! > tree.pid; sleep 30",
            ),
            ("headless", "sleep 30 & echo $! > headless.pid; sleep 30"),
        ] {
            fixture
                .manager
                .start(&ctx(), shell(process_id, command))
                .await
                .expect("start");
        }
        let tree = wait_for_pid_file(&fixture.root.join("tree.pid")).await;
        let headless = wait_for_pid_file(&fixture.root.join("headless.pid")).await;
        start_and_read(
            &fixture.manager,
            shell("finished", "true"),
            first_read(ReturnOn::Exit, 10_000),
        )
        .await
        .expect("start");
        // The first daemon stops looking after its processes.
        let records = fixture.manager.inner.records.all().unwrap();
        let root = page(
            &fixture
                .manager
                .lookup(&ctx(), &id("headless"))
                .await
                .unwrap()
                .execution,
            0,
            0,
        )
        .pid;
        kill(root as i32);
        wait_for(&fixture.manager, &["headless"], 10_000).await;
        assert!(process_alive(headless), "only the root ended");
        let state = state_db::connect(&fixture.state_dir, Durability::Buffered).unwrap();
        for (process_id, group) in &records {
            state
                .execute(
                    "UPDATE processes SET spawn = ?2 WHERE id = ?1",
                    [process_id, group],
                )
                .unwrap();
        }

        for instance in ["envd_second", "envd_third"] {
            let restarted = manager_at(&fixture.root, &fixture.state_dir, limits(), instance);
            assert!(!process_alive(tree), "ended before the daemon is ready");
            assert!(!process_alive(headless), "ended without its root");
            assert_eq!(restarted.leftover_group_count(), 0);
            for process_id in ["tree", "headless", "finished"] {
                let read = restarted
                    .read(&ctx(), read_params(process_id, ReturnOn::Exit, 0))
                    .await
                    .unwrap_err();
                let start = start_and_read(
                    &restarted,
                    shell(process_id, "echo again >> again.txt"),
                    first_read(ReturnOn::Exit, 0),
                )
                .await
                .unwrap_err();
                let [ProcessWaitEntry::Error { error: wait, .. }] =
                    &wait_for(&restarted, &[process_id], 10_000).await[..]
                else {
                    panic!("a lost process has no state");
                };
                for error in [&read, &start, wait] {
                    assert_eq!(
                        not_found_reason(error),
                        Some(NotFoundReason::DaemonRestarted)
                    );
                }
                let plain = restarted
                    .start(&ctx(), shell(process_id, "echo again >> again.txt"))
                    .await
                    .unwrap_err();
                assert_eq!(plain.kind(), ProtocolErrorKind::AlreadyExists);
            }
        }
        assert!(!fixture.root.join("again.txt").exists());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test(flavor = "current_thread")]
    async fn a_restarted_daemon_adopts_what_finished_commands_left_running() {
        let fixture = fixture();
        fixture
            .manager
            .start(
                &ctx(),
                shell(
                    "survivor",
                    "nohup sleep 30 >/dev/null 2>&1 & echo $! > orphan.pid; exit 0",
                ),
            )
            .await
            .expect("start");
        let orphan = wait_for_pid_file(&fixture.root.join("orphan.pid")).await;
        fixture
            .manager
            .start(&ctx(), shell("gone", script("true", "exit 0")))
            .await
            .expect("start");
        read_to_end(&fixture.manager, "survivor").await;
        read_to_end(&fixture.manager, "gone").await;

        let restarted = manager_at(&fixture.root, &fixture.state_dir, limits(), "envd_second");
        let error = restarted
            .read(&ctx(), read_params("survivor", ReturnOn::Exit, 0))
            .await
            .unwrap_err();
        assert_eq!(
            not_found_reason(&error),
            Some(NotFoundReason::DaemonRestarted)
        );
        assert_eq!(
            restarted.leftover_group_count(),
            1,
            "the surviving group is adopted"
        );
        assert!(process_alive(orphan), "adopted, never killed");
        kill(orphan);
        for _ in 0..100 {
            if restarted.leftover_group_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(restarted.leftover_group_count(), 0);
        let records = restarted.inner.records.all().unwrap();
        assert!(
            records.iter().all(|(_, group)| group == "null"),
            "only the ids are left of dead groups: {records:?}"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test(flavor = "current_thread")]
    async fn the_record_of_a_stopped_command_does_not_end_a_later_group_with_its_id() {
        let fixture = fixture();
        fixture
            .manager
            .start(
                &ctx(),
                shell(
                    "service",
                    "nohup sleep 30 >/dev/null 2>&1 & echo $! > service.pid; exit 0",
                ),
            )
            .await
            .expect("start");
        let service = wait_for_pid_file(&fixture.root.join("service.pid")).await;
        read_to_end(&fixture.manager, "service").await;
        // An earlier command had the same group id. It was stopped before its
        // children were gone, so its record still names the group.
        let records = &fixture.manager.inner.records;
        let (_, kept) = records.all().unwrap().pop().expect("a record");
        let mut group: SpawnRecord = serde_json::from_str(&kept).unwrap();
        assert!(group.kept);
        group.kept = false;
        group.leader_start_time = group.leader_start_time.map(|started| started - 1);
        records.reserve(&id("stopped"));
        records.set_group(&id("stopped"), Some(&group));

        let restarted = manager_at(&fixture.root, &fixture.state_dir, limits(), "envd_second");
        assert!(process_alive(service), "the service goes on");
        assert_eq!(restarted.leftover_group_count(), 1);
        kill(service);
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn native_spawn_pins_a_working_directory_with_spaces_and_unicode() {
        let fixture = fixture();
        let directory = fixture.root.join("work space 雪");
        std::fs::create_dir(&directory).unwrap();
        let expected =
            crate::windows_security::local_drive_path(&directory.canonicalize().unwrap()).unwrap();
        let wire = environment_protocol::paths::EnvironmentPath::from_native(
            expected.to_str().unwrap(),
            environment_protocol::paths::PathConvention::Windows,
        )
        .unwrap();
        let mut params = shell(
            "cwd",
            "[Console]::OutputEncoding = New-Object Text.UTF8Encoding($false); [Console]::Write((Get-Location).Path)",
        );
        params.command.cwd = Some(wire);
        fixture.manager.start(&ctx(), params).await.unwrap();
        let (bytes, response) = read_to_end(&fixture.manager, "cwd").await;
        assert_eq!(response.exit, Some(ExitStatus::Code { code: 0 }));
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            expected.to_str().unwrap()
        );
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn restart_records_do_not_adopt_pids_and_shutdown_closes_live_clones() {
        let fixture = fixture();
        fixture
            .manager
            .start(&ctx(), shell("owned", "Start-Sleep -Seconds 30"))
            .await
            .unwrap();
        let clone = fixture.manager.clone();
        let restarted = manager_at(&fixture.root, &fixture.state_dir, limits(), "envd_second");
        let error = restarted
            .read(&ctx(), read_params("owned", ReturnOn::Exit, 0))
            .await
            .unwrap_err();
        assert_eq!(
            not_found_reason(&error),
            Some(NotFoundReason::DaemonRestarted)
        );
        assert_eq!(restarted.leftover_group_count(), 0);
        assert_eq!(
            clone.running_count().await,
            1,
            "a persisted PID confers no authority over an independently live job"
        );
        fixture.manager.shutdown();
        let (_, response) = read_to_end(&clone, "owned").await;
        assert_eq!(response.stopped_by, Some(StoppedBy::Kill));
        let error = clone
            .start(&ctx(), shell("late", "exit 0"))
            .await
            .unwrap_err();
        assert!(matches!(
            error.data,
            ErrorData::FailedPrecondition {
                reason: PreconditionReason::EnvironmentClosed
            }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn secrets_are_redacted_and_ptys_need_the_capability() {
        let fixture = fixture();
        let mut params = shell(
            "secret",
            script("printf \"$TOKEN\"", "[Console]::Write($env:TOKEN)"),
        );
        params.command.secret_env =
            BTreeMap::from([("TOKEN".to_owned(), SecretVariable::value("hunter2"))]);
        fixture.manager.start(&ctx(), params).await.expect("start");
        let (bytes, _) = read_to_end(&fixture.manager, "secret").await;
        assert_eq!(bytes, b"<redacted>");

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let confinement = Confinement::new(root.clone(), root.join("state")).unwrap();
        let without_pty = ProcessManager::new(ProcessConfig {
            cwd: root.clone(),
            confinement: Arc::new(confinement),
            state_dir: root.join("state"),
            secrets: Arc::new(SecretFiles::new(&root.join("state"))),
            scrubbed_env: Vec::new(),
            instance_id: DaemonInstanceId::new("envd_nopty").unwrap(),
            limits: limits(),
            max_wait_ms: 1_000,
            pty_supported: false,
            folders: FolderGate::default(),
        })
        .unwrap();
        let mut pty = shell("pty", script("true", "exit 0"));
        pty.pty = Some(PtySize { rows: 24, cols: 80 });
        let error = without_pty.start(&ctx(), pty).await.unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::CapabilityUnavailable);
        let mut wait = read_params("pty", ReturnOn::Exit, 1_001);
        wait.max_bytes = 0;
        let error = without_pty.read(&ctx(), wait).await.unwrap_err();
        assert_eq!(
            error.kind(),
            ProtocolErrorKind::InvalidParams,
            "waitMs above the ceiling"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_secret_file_reaches_the_command_and_stays_masked_and_private() {
        let fixture = fixture();
        let file = |value: &str, encoding| SecretVariable {
            delivery: SecretDelivery::File,
            encoding,
            ..SecretVariable::value(value)
        };
        let mut params = shell(
            "files",
            script(
                "printf '%s\\n' \"$TEXT\" \"$ENCODED\"; cat \"$TEXT\" \"$ENCODED\"",
                "[Console]::Write($env:TEXT + [char]10 + $env:ENCODED + [char]10); \
                 [Console]::Write([IO.File]::ReadAllText($env:TEXT) + [IO.File]::ReadAllText($env:ENCODED))",
            ),
        );
        params.command.secret_env = BTreeMap::from([
            ("TEXT".to_owned(), file("hunter2", None)),
            // The encoded form of "swordfish" and a line break.
            (
                "ENCODED".to_owned(),
                file("c3dvcmRmaXNoCg==", Some(SecretEncoding::Base64)),
            ),
        ]);
        fixture.manager.start(&ctx(), params).await.expect("start");
        let (bytes, _) = read_to_end(&fixture.manager, "files").await;
        let output = String::from_utf8(bytes).unwrap();
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines[2..], ["<redacted>", "<redacted>"], "{output}");
        assert_eq!(
            std::fs::read(lines[0]).unwrap(),
            b"hunter2\n",
            "text gets a final line break"
        );
        assert_eq!(std::fs::read(lines[1]).unwrap(), b"swordfish\n");
        assert!(std::path::Path::new(lines[0]).starts_with(&fixture.state_dir));

        // The state directory lies below the filesystem root here, and the
        // files in it are refused all the same.
        let confinement = &fixture.manager.inner.config.confinement;
        let secret = confinement
            .root_path()
            .join(&environment_protocol::paths::TreePath::new("state/secrets/TEXT").unwrap())
            .unwrap();
        let error = confinement.resolve(&secret).unwrap_err();
        assert!(matches!(
            error.data,
            ErrorData::PermissionDenied {
                reason: Some(environment_protocol::error::PermissionReason::DaemonState)
            }
        ));

        let mut without = shell("without", script("true", "exit 0"));
        without.command.secret_files = Some(vec!["ENCODED".to_owned()]);
        fixture.manager.start(&ctx(), without).await.expect("start");
        assert!(!std::path::Path::new(lines[0]).exists(), "no longer listed");
        assert!(std::path::Path::new(lines[1]).exists());
    }
}
