//! Cut the gateway-to-envd transport while the original process runs a tool.
use super::*;
use std::path::{Path, PathBuf};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::{Notify, watch},
    task::{JoinHandle, JoinSet},
};

/// Relay real sockets to envd, with a switch to drop active and future connections.
pub(super) struct Link {
    online: watch::Sender<bool>,
    refused: Arc<Notify>,
    task: JoinHandle<()>,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) fn proxy(path: &Path, upstream: PathBuf) -> anyhow::Result<Link> {
    let listener = UnixListener::bind(path)?;
    let (online, mut state) = watch::channel(true);
    let refused = Arc::new(Notify::new());
    let signal = refused.clone();
    let task = tokio::spawn(async move {
        let mut relays = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                Ok(()) = state.changed() => {
                    if !*state.borrow_and_update() {
                        relays.shutdown().await;
                    }
                }
                accept = listener.accept() => {
                    let (mut incoming, _) = accept.expect("test proxy listener");
                    if *state.borrow() {
                        let upstream = upstream.clone();
                        relays.spawn(async move {
                            if let Ok(mut outgoing) = UnixStream::connect(upstream).await {
                                let _ = tokio::io::copy_bidirectional(&mut incoming, &mut outgoing).await;
                            }
                        });
                    } else {
                        drop(incoming);
                        signal.notify_one();
                    }
                }
                _ = relays.join_next(), if !relays.is_empty() => {}
            }
        }
    });
    Ok(Link {
        online,
        refused,
        task,
    })
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires PostgreSQL, Temporal and python3 for the local ACP peer"]
async fn reconnect_imports_the_original_tool_result_after_envd_link_loss() -> anyhow::Result<()> {
    trial(
        recovery_peer("gated-tool"),
        Trial::Disconnect,
        async |ctx: &TrialContext| {
            let api = &ctx.api;
            let id = &ctx.id;
            let link = ctx.link.as_ref().expect("disconnect trial enables proxy");
            let run = start_text_run(api, id, "append one line").await?;
            tokio::time::timeout(
                Duration::from_secs(30),
                wait_for_event(api, id, |event| {
                    matches!(event, SessionEventKindView::ExternalEntriesCommitted { entries }
                        if entries.iter().any(|entry| matches!(entry.kind, api::ContextEntryKindView::ToolCall { .. })))
                }),
            )
            .await
            .context("tool call did not start")??;

            link.online.send(false)?;
            let offline_result = async {
                // Stay down across multiple Temporal retries, including a fourth dial
                // after the three attempts used for bounded command admission.
                tokio::time::timeout(Duration::from_secs(45), async {
                    for _ in 0..4 {
                        link.refused.notified().await;
                    }
                })
                .await
                .context("journal polling did not keep retrying the disconnected environment")?;
                fs::write(ctx.work.join("release-tool"), b"")?;
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !ctx.work.join("reported-result").exists() {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await
                .context("original agent did not finish its tool while disconnected")?;
                ensure!(
                    read_run(api, id, &run.id)
                        .await?
                        .context("missing active run")?
                        .status
                        == api::RunStatus::Running
                );
                ensure!(ctx.daemon.idle_report().await.running_server_count == 1);

                anyhow::Ok(())
            }
            .await;
            link.online.send(true)?;
            offline_result?;
            let done = wait_for_terminal_run(api, id, &run.id).await?;
            ensure!(
                done.status == api::RunStatus::Completed,
                "reconnected run: {:?}",
                done.failure
            );
            ensure!(done.output_text.as_deref() == Some("Recorded once."));
            ensure!(fs::read_to_string(ctx.work.join("effects"))? == "one line\n");

            let events = history(api, id).await?;
            let instances = events
                .iter()
                .filter(|e| {
                    matches!(
                        e.kind,
                        SessionEventKindView::ExternalAgentDiagnostic {
                            diagnostic: api::ExternalAgentDiagnosticView::InstanceStarted,
                            ..
                        }
                    )
                })
                .count();
            ensure!(instances == 1, "reconnect launched another instance");
            ensure!(!events.iter().any(|e| matches!(
                e.kind,
                SessionEventKindView::ExternalAgentDiagnostic {
                    diagnostic: api::ExternalAgentDiagnosticView::InstanceLost { .. }
                        | api::ExternalAgentDiagnosticView::JournalGap { .. },
                    ..
                }
            )));
            let results: Vec<_> = events
                .iter()
                .flat_map(agent_entries)
                .filter(|entry| entry_kind(entry) == "toolResult")
                .collect();
            ensure!(
                results.len() == 1
                    && results[0].provider_item_id.as_deref() == Some("append")
                    && results[0].text.as_deref() == Some("applied"),
                "expected one committed tool result"
            );
            Ok(())
        },
    )
    .await
}
