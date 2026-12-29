//! Windows server output uses overlapped reads in envd and regular synchronous
//! handles in the child. Dedicated stdin and exit workers keep blocking calls
//! off the pool that serves the journal and other daemon services.

use std::{
    fs::{File, OpenOptions},
    io::{self, Write as _},
    os::windows::fs::OpenOptionsExt as _,
    path::Path,
    process::ExitStatus,
};

use environment_protocol::{
    data::{exec::ExecInput, server::SERVER_KEY_ENV},
    error::ProtocolError,
    ids::ServerKey,
};
use tokio::{
    net::windows::named_pipe::ServerOptions,
    sync::{mpsc, oneshot},
};
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

use crate::{
    config::ServerLaunch,
    exec::{
        PreparedCommand,
        windows::{pipe, spawn_pipe_child},
    },
    process_group::Group,
    windows_security::with_private_security_attributes,
};

use super::{super::variables::ServerVariables, Child, Pipe};

pub(in crate::servers) struct Process(oneshot::Receiver<io::Result<ExitStatus>>);

impl Process {
    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        (&mut self.0).await.map_err(io::Error::other)?
    }
}

struct Line {
    body: Vec<u8>,
    completed: oneshot::Sender<io::Result<()>>,
}

pub(in crate::servers) struct Stdin(mpsc::Sender<Line>);

impl Stdin {
    fn new(mut pipe: File) -> io::Result<Self> {
        let (send, mut receive) = mpsc::channel::<Line>(1);
        std::thread::Builder::new()
            .name("envd-server-stdin".into())
            .spawn(move || {
                while let Some(line) = receive.blocking_recv() {
                    // Report completion only after both writes reach the pipe.
                    let result = pipe
                        .write_all(&line.body)
                        .and_then(|()| pipe.write_all(b"\n"));
                    let failed = result.is_err();
                    let _ = line.completed.send(result);
                    if failed {
                        break;
                    }
                }
            })?;
        Ok(Self(send))
    }

    pub(super) async fn write_line(&self, body: &[u8]) -> io::Result<()> {
        let (completed, result) = oneshot::channel();
        self.0
            .send(Line {
                body: body.to_vec(),
                completed,
            })
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        result.await.map_err(io::Error::other)?
    }
}

pub(in crate::servers) async fn spawn(
    definition: &ServerLaunch,
    cwd: &Path,
    scrubbed_env: &[String],
    key: Option<&ServerKey>,
    variables: ServerVariables,
) -> Result<(Child, Group), ProtocolError> {
    spawn_inner(definition, cwd, scrubbed_env, key, variables)
        .await
        .map_err(|error| {
            ProtocolError::process_failed(format!("launch configured server: {error}"))
        })
}

async fn spawn_inner(
    definition: &ServerLaunch,
    cwd: &Path,
    scrubbed_env: &[String],
    key: Option<&ServerKey>,
    variables: ServerVariables,
) -> io::Result<(Child, Group)> {
    let (child_stdin, stdin) = pipe()?;
    let stdin = Stdin::new(stdin)?;
    let (stdout, child_stdout) = output_pipe().await?;
    let (stderr, child_stderr) = output_pipe().await?;
    let mut command = PreparedCommand {
        argv: definition.argv.clone(),
        cwd: cwd.to_owned(),
        env: variables.plain,
        secret_env: variables.secret,
        // The supervisor masks the output of servers itself.
        redactions: Vec::new(),
        scrubbed_env: scrubbed_env.to_vec(),
        input: ExecInput::Pipe {},
        pty: None,
    };
    command.scrubbed_env.extend(variables.unset);
    command.scrubbed_env.push(SERVER_KEY_ENV.to_owned());
    if let Some(key) = key {
        command
            .env
            .insert(SERVER_KEY_ENV.to_owned(), key.as_str().to_owned());
    }
    // The launcher attaches a non-breakaway, kill-on-close Job Object before
    // the child runs. Its handle is sufficient even if envd exits mid-launch.
    let (child, group) = spawn_pipe_child(&command, [&child_stdin, &child_stdout, &child_stderr])?;
    let (send, receive) = oneshot::channel();
    std::thread::Builder::new()
        .name("envd-server-wait".into())
        .spawn(move || {
            let _ = send.send(child.wait());
        })?;
    Ok((
        Child {
            process: Process(receive),
            stdin: Some(stdin),
            stdout,
            stderr,
        },
        group,
    ))
}

async fn output_pipe() -> io::Result<(Pipe, File)> {
    let name = format!(
        r"\\.\pipe\lightspeed-envd-server-{:032x}",
        rand::random::<u128>()
    );
    let parent = with_private_security_attributes(|attributes| {
        // SAFETY: the live SECURITY_ATTRIBUTES and descriptor are used only
        // for the synchronous CreateNamedPipe call.
        unsafe {
            ServerOptions::new()
                .access_outbound(false)
                .first_pipe_instance(true)
                .max_instances(1)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(&name, std::ptr::from_mut(attributes).cast())
        }
    })?;
    let child = OpenOptions::new()
        .write(true)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(name)?;
    parent.connect().await?;
    Ok((parent, child))
}
