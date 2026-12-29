//! A configured executable may run only after the daemon can recover its group.
//! The forked child waits before exec. Losing the parent closes the gate.

use std::{
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::Path,
    process::Stdio,
};

use environment_protocol::{
    data::server::SERVER_KEY_ENV,
    error::ProtocolError,
    ids::{ServerInstanceId, ServerKey},
};
use tokio::{io::AsyncWriteExt, process::Command};

use crate::{
    config::ServerLaunch,
    exec::spawn_record::SpawnRecord,
    process_group::{self, Group},
};

use super::{
    super::{ServerConfig, store::ServerStore, variables::ServerVariables},
    Child,
};

/// `key` is the key of a keyed start. The process finds it in its
/// environment and nowhere else: its command line and working directory are
/// the same for every key.
pub(in crate::servers) async fn spawn(
    definition: &ServerLaunch,
    cwd: &Path,
    config: &ServerConfig,
    key: Option<&ServerKey>,
    variables: &ServerVariables,
    instance: &ServerInstanceId,
    store: &ServerStore,
) -> Result<(Child, Group), ProtocolError> {
    let (parent, mut child_gate) = UnixStream::pair().map_err(launch_error)?;
    parent.set_nonblocking(true).map_err(launch_error)?;
    let gate = tokio::net::UnixStream::from_std(parent).map_err(launch_error)?;
    let parent_fd = gate.as_raw_fd();
    let (read_half, mut write_half) = gate.into_split();
    let mut command = Command::new(&definition.argv[0]);
    command
        .args(&definition.argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for name in config.scrubbed_env.iter().chain(&variables.unset) {
        command.env_remove(name);
    }
    command.envs(&variables.plain);
    command.envs(
        variables
            .secret
            .iter()
            .map(|(name, value)| (name, value.expose())),
    );
    // Set last, and removed when there is no key, so the value is envd's
    // own and never one the daemon happened to inherit.
    match key {
        Some(key) => command.env(SERVER_KEY_ENV, key.as_str()),
        None => command.env_remove(SERVER_KEY_ENV),
    };
    process_group::spawn_in_own_group(&mut command);
    // SAFETY: runs in the child after fork with only close/getpid and socket
    // I/O on stack buffers. Close the child's inherited parent endpoint so
    // parent death releases a child whose identity hasn't been recorded yet.
    unsafe {
        command.pre_exec(move || {
            rustix::io::close(parent_fd);
            let pid = rustix::process::getpid()
                .as_raw_nonzero()
                .get()
                .to_ne_bytes();
            child_gate.write_all(&pid)?;
            let mut permission = [0];
            if child_gate.read(&mut permission)? == 1 && permission == [1] {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(
                    rustix::io::Errno::CANCELED.raw_os_error(),
                ))
            }
        });
    }
    // Command::spawn waits for exec or the child's setup error. Concurrently
    // receive its pid, persist ownership, and only then release it to exec.
    // Recording the group needs the database's Tokio blocking worker. Spawn
    // from a separate short-lived thread so even a one-thread blocking pool
    // cannot deadlock against the pre-exec gate.
    let handle = tokio::runtime::Handle::current();
    let (send_child, mut spawning) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("envd-server-launch".into())
        .spawn(move || {
            let _runtime = handle.enter();
            // Pins parent_fd until fork has happened even if the caller drops
            // its write half, which shuts down the gate's write direction.
            let result = command.spawn();
            drop(read_half);
            let _ = send_child.send(result);
        })
        .map_err(launch_error)?;
    let gate = write_half.as_ref();
    let mut bytes = [0; 4];
    tokio::select! {
        result = &mut spawning => {
            let child = result.map_err(|e| ProtocolError::internal(e.to_string()))?;
            return Err(match child {
                Err(error) => launch_error(error),
                Ok(_) => ProtocolError::internal("server exec completed before the ownership gate"),
            });
        }
        read = async {
            let mut received = 0;
            while received < bytes.len() {
                gate.readable().await?;
                match gate.try_read(&mut bytes[received..]) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(n) => received += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        } => {
            read.map_err(launch_error)?;
        }
    }
    let pid = u32::from_ne_bytes(bytes);
    let group = Group::capture(pid);
    let record = SpawnRecord::new(group.clone(), &config.instance_id);
    if record.boot_id.is_none() || record.leader_start_time.is_none() {
        return Err(ProtocolError::process_failed(
            "cannot establish the server process-group identity",
        ));
    }
    store.record_group(instance, record).await?;
    write_half.write_all(&[1]).await.map_err(launch_error)?;
    let mut process = spawning
        .await
        .map_err(|e| ProtocolError::internal(e.to_string()))?
        .map_err(launch_error)?;
    Ok((
        Child {
            stdin: process.stdin.take(),
            stdout: process.stdout.take().expect("server stdout is piped"),
            stderr: process.stderr.take().expect("server stderr is piped"),
            process,
        },
        group,
    ))
}

fn launch_error(error: io::Error) -> ProtocolError {
    ProtocolError::process_failed(format!("launch configured server: {error}"))
}
