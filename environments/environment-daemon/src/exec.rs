//! How a command runs.
//!
//! One [`Execution`] is one root process spawned from a
//! [`CommandSpec`]: it runs as the leader of its own process group, its
//! stdout, stderr or PTY output is redacted and captured into a byte-offset
//! [`OutputSink`], its input is fed by a writer of its own, and its exit is
//! observed independently of its pipes. What it leaves running stays.
//!
//! Start order: validate, spawn, attach the output readers, the exit
//! watcher and the deadline, and only then start the input writer, so no
//! amount of input can block the start or keep a timeout from firing.

mod execution;
mod input;
pub(crate) mod log;
pub(crate) mod outcome;
pub(crate) mod spawn_record;
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(all(test, windows))]
mod windows_tests;

#[cfg(not(windows))]
use std::process::Stdio;
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};

use environment_protocol::{
    bytes::{SecretString, encode_hex},
    data::{
        exec::{CommandSpec, ExecInput, PtySize},
        secret::SecretVariable,
    },
    error::{ErrorData, PreconditionReason, ProtocolError, StartFailure},
    paths::EnvironmentPath,
};
#[cfg(not(windows))]
use portable_pty::{CommandBuilder, native_pty_system};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
#[cfg(not(windows))]
use tokio::process::Command;

#[cfg(not(windows))]
use crate::process_group;
use crate::secrets::{self, DeliveredSecrets};

pub(crate) use execution::{ExecOptions, Execution, OutputSink};
#[cfg(not(windows))]
use input::{Input, InputSink};

/// Checks a command before anything runs. `field` is the wire path of the
/// command, such as `command`.
pub(crate) fn validate_command(spec: &CommandSpec, field: &str) -> Result<(), ProtocolError> {
    if spec.argv.is_empty() {
        return Err(ProtocolError::invalid_field(
            format!("{field}.argv"),
            "argv must name a program",
        ));
    }
    if spec.argv[0].is_empty() {
        return Err(ProtocolError::invalid_field(
            format!("{field}.argv"),
            "argv[0] must not be empty",
        ));
    }
    if spec.argv.iter().any(|arg| arg.contains('\0')) {
        return Err(ProtocolError::invalid_field(
            format!("{field}.argv"),
            "arguments must not contain NUL",
        ));
    }
    validate_variables(
        &spec.env,
        &spec.secret_env,
        spec.secret_files.as_deref(),
        &format!("{field}."),
    )?;
    if spec.timeout_ms == Some(0) {
        return Err(ProtocolError::invalid_field(
            format!("{field}.timeoutMs"),
            "timeoutMs must be positive; omit it for no deadline",
        ));
    }
    Ok(())
}

/// Tells a repeated start from another command under the same id. Input
/// bytes enter only as their digest. Variables are left out, plain and secret
/// ones: they follow the settings of the environment, which may change between
/// a start and its retry.
pub(crate) fn command_hash(command: &CommandSpec) -> String {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Material<'a> {
        argv: &'a [String],
        cwd: Option<&'a EnvironmentPath>,
        input: String,
        timeout_ms: Option<u64>,
    }
    let digest = |bytes: &[u8]| encode_hex(&Sha256::digest(bytes));
    let material = Material {
        argv: &command.argv,
        cwd: command.cwd.as_ref(),
        input: match &command.input {
            ExecInput::None {} => "none".to_owned(),
            ExecInput::Bytes { data } => format!("bytes:{}", digest(data.as_slice())),
            ExecInput::Pipe {} => "pipe".to_owned(),
        },
        timeout_ms: command.timeout_ms,
    };
    digest(&serde_json::to_vec(&material).expect("hash material encodes"))
}

/// Checks the `env`, `secretEnv` and `secretFiles` of a command or a server
/// start. `field` is the wire path of the object that carries them, with a
/// final dot unless it is the request itself.
pub(crate) fn validate_variables(
    env: &BTreeMap<String, String>,
    secret_env: &BTreeMap<String, SecretVariable>,
    secret_files: Option<&[String]>,
    field: &str,
) -> Result<(), ProtocolError> {
    for (name, value) in env {
        validate_env_name(name, &format!("{field}env"))?;
        if value.contains('\0') {
            return Err(ProtocolError::invalid_field(
                format!("{field}env"),
                format!("value of {name} contains NUL"),
            ));
        }
    }
    for name in secret_env.keys() {
        validate_env_name(name, &format!("{field}secretEnv"))?;
        if env.contains_key(name) {
            return Err(ProtocolError::invalid_field(
                format!("{field}secretEnv"),
                format!("{name} is also set in env"),
            ));
        }
    }
    #[cfg(windows)]
    {
        let names: Vec<_> = env.keys().chain(secret_env.keys()).collect();
        for (index, name) in names.iter().enumerate() {
            if names[..index]
                .iter()
                .any(|other| windows::same_env_name(name, other))
            {
                return Err(ProtocolError::invalid_field(
                    format!("{field}env"),
                    "Windows environment variable names collide ignoring case",
                ));
            }
        }
    }
    secrets::validate(secret_env, secret_files, field)
}

#[cfg(windows)]
pub(crate) use windows::same_env_name;

#[cfg(not(windows))]
pub(crate) fn same_env_name(left: &str, right: &str) -> bool {
    left == right
}

pub(crate) fn validate_env_name(name: &str, field: &str) -> Result<(), ProtocolError> {
    if name.is_empty() || name.contains('=') || name.contains('\0') {
        return Err(ProtocolError::invalid_field(
            field,
            format!("invalid variable name {name:?}"),
        ));
    }
    Ok(())
}

/// The error of a program that the system did not start in `cwd`.
pub(crate) fn spawn_error(message: String, error: &io::Error, cwd: &Path) -> ProtocolError {
    /// `ENOEXEC`, or `ERROR_BAD_EXE_FORMAT`.
    const UNKNOWN_FORMAT: i32 = if cfg!(windows) { 193 } else { 8 };
    let reason = match error.kind() {
        // The system reports a missing directory like a missing program.
        _ if !cwd.is_dir() => Some(StartFailure::WorkingDirectory),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
            Some(StartFailure::CommandNotFound)
        }
        io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput => {
            Some(StartFailure::NotExecutable)
        }
        _ if error.raw_os_error() == Some(UNKNOWN_FORMAT) => Some(StartFailure::NotExecutable),
        _ => None,
    };
    ProtocolError::start_failed(reason, message)
}

/// The error of a command whose `cwd` was refused with `error`.
pub(crate) fn cwd_error(error: ProtocolError) -> ProtocolError {
    match error.data {
        ErrorData::NotFound { reason: None }
        | ErrorData::FailedPrecondition {
            reason: PreconditionReason::NotDirectory,
        } => ProtocolError::start_failed(
            Some(StartFailure::WorkingDirectory),
            format!("working directory: {}", error.message),
        ),
        _ => error,
    }
}

#[cfg(windows)]
pub(crate) fn pin_cwd(
    confinement: &crate::filesystem::Confinement,
    requested: Option<&environment_protocol::paths::EnvironmentPath>,
    default: &std::path::Path,
) -> Result<crate::filesystem::PinnedDirectory, ProtocolError> {
    let path = match requested {
        Some(path) => path.clone(),
        None => {
            // The daemon's trusted default can have a short-name alias or a
            // canonical Win32 prefix. Normalize it before wire conversion;
            // explicit client paths still pass through confinement unchanged.
            let canonical = default.canonicalize().map_err(|error| {
                ProtocolError::process_failed(format!("resolve default working directory: {error}"))
            })?;
            let native =
                crate::windows_security::local_drive_path(&canonical).map_err(|error| {
                    ProtocolError::process_failed(format!(
                        "resolve default working directory: {error}"
                    ))
                })?;
            environment_protocol::paths::EnvironmentPath::from_native(
                native.to_str().ok_or_else(|| {
                    ProtocolError::invalid_field("cwd", "working directory is not Unicode")
                })?,
                environment_protocol::paths::PathConvention::Windows,
            )
            .map_err(|error| ProtocolError::invalid_field("cwd", error.to_string()))?
        }
    };
    confinement.pin_directory(&path)
}

/// A validated command with its working directory resolved, ready to
/// spawn.
pub(crate) struct PreparedCommand {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    /// Variables that hold a secret, or the path of its file.
    pub secret_env: BTreeMap<String, SecretString>,
    /// What the output must not show.
    pub redactions: Vec<Vec<u8>>,
    /// Daemon variables no child inherits.
    pub scrubbed_env: Vec<String>,
    pub input: ExecInput,
    pub pty: Option<PtySize>,
}

impl PreparedCommand {
    /// `secrets` are those of `spec`, delivered.
    pub fn new(
        spec: CommandSpec,
        secrets: DeliveredSecrets,
        cwd: PathBuf,
        scrubbed_env: &[String],
        pty: Option<PtySize>,
    ) -> Self {
        Self {
            argv: spec.argv,
            cwd,
            env: spec.env,
            secret_env: secrets.env,
            redactions: secrets.redactions,
            scrubbed_env: scrubbed_env.to_vec(),
            input: spec.input,
            pty,
        }
    }

    /// Spawns the root and starts capture, exit watching and the deadline.
    /// The input writer starts with [`Execution::start_input`].
    pub fn spawn<S: OutputSink>(
        mut self,
        sink: S,
        options: ExecOptions,
        input_queue_bytes: u64,
    ) -> Result<Execution<S>, ProtocolError> {
        let redactions = std::mem::take(&mut self.redactions);
        #[cfg(windows)]
        return windows::spawn(self, sink, options, redactions, input_queue_bytes);
        #[cfg(not(windows))]
        {
            if let Some(size) = self.pty {
                self.spawn_pty(size, sink, options, redactions, input_queue_bytes)
            } else {
                self.spawn_pipes(sink, options, redactions, input_queue_bytes)
            }
        }
    }

    #[cfg(not(windows))]
    fn spawn_pipes<S: OutputSink>(
        self,
        sink: S,
        options: ExecOptions,
        redactions: Vec<Vec<u8>>,
        input_queue_bytes: u64,
    ) -> Result<Execution<S>, ProtocolError> {
        let mut command = Command::new(&self.argv[0]);
        command
            .args(&self.argv[1..])
            .current_dir(&self.cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(match self.input {
                ExecInput::None {} => Stdio::null(),
                ExecInput::Bytes { .. } | ExecInput::Pipe {} => Stdio::piped(),
            });
        for name in &self.scrubbed_env {
            command.env_remove(name);
        }
        command.envs(&self.env);
        for (name, value) in &self.secret_env {
            command.env(name, value.expose());
        }
        process_group::spawn_in_own_group(&mut command);
        let mut child = command.spawn().map_err(|error| {
            spawn_error(
                format!("spawn {:?}: {error}", self.argv[0]),
                &error,
                &self.cwd,
            )
        })?;
        let pid = child
            .id()
            .ok_or_else(|| ProtocolError::process_failed("spawned process has no pid"))?;
        let input = match (self.input, child.stdin.take()) {
            (ExecInput::Bytes { data }, Some(stdin)) => Input::new(
                InputSink::Pipe(stdin),
                Some(data.into_inner()),
                true,
                false,
                0,
            ),
            (ExecInput::Pipe {}, Some(stdin)) => {
                Input::new(InputSink::Pipe(stdin), None, false, true, input_queue_bytes)
            }
            _ => Input::none(),
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        Ok(Execution::start_pipes(
            pid, child, stdout, stderr, input, sink, redactions, options,
        ))
    }

    #[cfg(not(windows))]
    fn spawn_pty<S: OutputSink>(
        self,
        size: PtySize,
        sink: S,
        options: ExecOptions,
        redactions: Vec<Vec<u8>>,
        input_queue_bytes: u64,
    ) -> Result<Execution<S>, ProtocolError> {
        let pair = native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: u16::try_from(size.rows).unwrap_or(u16::MAX),
                cols: u16::try_from(size.cols).unwrap_or(u16::MAX),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| ProtocolError::process_failed(format!("open PTY: {error}")))?;
        let mut command = CommandBuilder::new(&self.argv[0]);
        command.args(&self.argv[1..]);
        command.cwd(&self.cwd);
        for name in &self.scrubbed_env {
            command.env_remove(name);
        }
        for (name, value) in &self.env {
            command.env(name, value);
        }
        for (name, value) in &self.secret_env {
            command.env(name, value.expose());
        }
        // Every fallible step on the master comes before the spawn, so a
        // started child is never left unsupervised by a failed start.
        let master = pair.master;
        let reader = master
            .try_clone_reader()
            .map_err(|error| ProtocolError::process_failed(format!("PTY reader: {error}")))?;
        let writer = pty_writer(master.as_ref())
            .map_err(|error| ProtocolError::process_failed(format!("PTY writer: {error}")))?;
        let mut child = pair.slave.spawn_command(command).map_err(|error| {
            ProtocolError::process_failed(format!("spawn {:?} on a PTY: {error}", self.argv[0]))
        })?;
        // The child holds the slave now; the reader sees end of file only
        // once every holder closed it.
        drop(pair.slave);
        // The PTY child is a session leader, so its pid is its group id.
        let Some(pid) = child.process_id() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ProtocolError::process_failed("spawned process has no pid"));
        };
        let initial = match self.input {
            ExecInput::Bytes { data } => Some(data.into_inner()),
            ExecInput::None {} | ExecInput::Pipe {} => None,
        };
        let input = Input::new(
            InputSink::Pty(Box::new(writer)),
            initial,
            false,
            true,
            input_queue_bytes,
        );
        Ok(Execution::start_pty(
            pid, child, master, reader, input, sink, redactions, options,
        ))
    }
}

/// A plain writer to the terminal. The one from `take_writer` types a newline
/// and `VEOF` when it is dropped. After the command exited, that would show
/// up in its output and reach whatever it left running on the terminal.
#[cfg(not(windows))]
fn pty_writer(master: &dyn portable_pty::MasterPty) -> io::Result<std::fs::File> {
    let fd = master
        .as_raw_fd()
        .ok_or_else(|| io::Error::other("the PTY has no descriptor"))?;
    // SAFETY: `master` owns the descriptor and outlives this borrow.
    let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    Ok(fd.try_clone_to_owned()?.into())
}

#[cfg(test)]
pub(crate) fn test_script<'a>(unix: &'a str, windows: &'a str) -> &'a str {
    if cfg!(windows) { windows } else { unix }
}

#[cfg(all(test, windows))]
pub(crate) fn test_native_command(mode: &str) -> CommandSpec {
    CommandSpec {
        argv: windows_tests::arguments(),
        cwd: None,
        env: BTreeMap::from([(windows_tests::MODE.into(), mode.into())]),
        secret_env: BTreeMap::new(),
        secret_files: None,
        input: ExecInput::None {},
        timeout_ms: Some(10_000),
        folders: Vec::new(),
    }
}

#[cfg(test)]
pub(crate) fn test_shell_argv(script: &str) -> Vec<String> {
    if cfg!(windows) {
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
    }
}

#[cfg(test)]
mod tests {
    use environment_protocol::{
        bytes::ByteChunk,
        error::{ErrorData, ProtocolErrorKind},
    };

    use super::*;

    fn spec(argv: &[&str]) -> CommandSpec {
        CommandSpec {
            argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: None,
            env: BTreeMap::new(),
            secret_env: BTreeMap::new(),
            secret_files: None,
            input: ExecInput::Bytes {
                data: ByteChunk::from(b"x".as_slice()),
            },
            timeout_ms: None,
            folders: Vec::new(),
        }
    }

    fn field(error: &ProtocolError) -> Option<&str> {
        match &error.data {
            ErrorData::InvalidParams { field, .. } => field.as_deref(),
            _ => None,
        }
    }

    #[test]
    fn commands_are_validated_with_wire_field_paths() {
        assert!(validate_command(&spec(&["true"]), "command").is_ok());
        let error = validate_command(&spec(&[]), "command").unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::InvalidParams);
        assert_eq!(field(&error), Some("command.argv"));

        let mut collides = spec(&["true"]);
        collides.env.insert("TOKEN".to_owned(), "plain".to_owned());
        collides
            .secret_env
            .insert("TOKEN".to_owned(), SecretVariable::value("secret"));
        let error = validate_command(&collides, "command").unwrap_err();
        assert_eq!(field(&error), Some("command.secretEnv"));

        let mut bad_name = spec(&["true"]);
        bad_name.env.insert("A=B".to_owned(), "x".to_owned());
        assert_eq!(
            field(&validate_command(&bad_name, "command").unwrap_err()),
            Some("command.env")
        );

        let mut zero = spec(&["true"]);
        zero.timeout_ms = Some(0);
        assert_eq!(
            field(&validate_command(&zero, "command").unwrap_err()),
            Some("command.timeoutMs")
        );
    }
}
