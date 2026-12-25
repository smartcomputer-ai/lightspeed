use clap::{Parser, Subcommand};
use environment_provider_kubernetes::{
    Kubernetes, config::Config, resource::LightspeedEnvironment, server,
};
use kube::CustomResourceExt;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "lightspeed-provider-kubernetes", version = release_info::ENVIRONMENTS.version, long_version = release_info::ENVIRONMENTS.long_version)]
struct Args {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Serve {
        #[arg(long)]
        config: PathBuf,
    },
    ExportCrd,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Args::parse().command {
        Command::ExportCrd => print!("{}", serde_yaml::to_string(&LightspeedEnvironment::crd())?),
        Command::Serve { config } => {
            let config: Config = serde_json::from_slice(&tokio::fs::read(config).await?)?;
            let credential = config.credential().await?;
            let listen = config.listen;
            let backend = Kubernetes::new(
                environment_provider_kubernetes::metrics::client(kube::Config::infer().await?)?,
                config,
                credential.clone(),
            )?;
            let listener = tokio::net::TcpListener::bind(listen).await?;
            tokio::select! {
                result = server::serve_on(listener, credential, backend.clone()) => result?,
                _ = backend.run() => anyhow::bail!("reconciler exited"),
                // Kubernetes sends SIGTERM to PID 1 on a rollout. Drop the
                // relay sockets, not the targets; reconciliation resumes on startup.
                result = shutdown() => result?,
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn shutdown() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    signal(SignalKind::terminate())?.recv().await;
    Ok(())
}

#[cfg(not(unix))]
async fn shutdown() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}
