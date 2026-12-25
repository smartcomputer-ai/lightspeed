#[cfg(not(windows))]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(not(windows))]
pub(super) use tokio::process::{
    Child as Process, ChildStderr as Stderr, ChildStdin as Stdin, ChildStdout as Stdout,
};
#[cfg(not(windows))]
pub(super) use unix::spawn;
#[cfg(windows)]
pub(super) use windows::{Process, Stdin, spawn};

#[cfg(windows)]
type Pipe = tokio::net::windows::named_pipe::NamedPipeServer;
#[cfg(windows)]
pub(super) type Stdout = Pipe;
#[cfg(windows)]
pub(super) type Stderr = Pipe;

pub(super) struct Child {
    pub(super) process: Process,
    pub(super) stdin: Option<Stdin>,
    pub(super) stdout: Stdout,
    pub(super) stderr: Stderr,
}

pub(super) async fn write_line(stdin: &mut Stdin, body: &[u8]) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        stdin.write_line(body).await
    }
    #[cfg(not(windows))]
    {
        use tokio::io::AsyncWriteExt as _;
        stdin.write_all(body).await?;
        stdin.write_all(b"\n").await
    }
}

pub(super) async fn kill(process: &mut Process, group: &crate::process_group::Group) {
    #[cfg(windows)]
    {
        let _ = process;
        group.clone().terminate(std::time::Duration::ZERO).await;
    }
    #[cfg(not(windows))]
    {
        group.signal(crate::process_group::GroupSignal::Kill);
        let _ = process.kill().await;
    }
}
