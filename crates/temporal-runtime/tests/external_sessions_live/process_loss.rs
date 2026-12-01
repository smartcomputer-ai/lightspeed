//! Only a subsequent user turn may prompt the restored conversation after the
//! first process dies between a tool side effect and its result notification.
//! An agent that cannot load its conversation takes it with the process: the
//! run fails as a conversation loss and later runs are refused.
use super::*;

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL, Temporal, and python3"]
async fn restores_conversation_for_new_turn_after_tool_process_loss() -> anyhow::Result<()> {
    process_loss(true).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL, Temporal, and python3"]
async fn preserves_interrupted_history_when_conversation_cannot_be_loaded() -> anyhow::Result<()> {
    process_loss(false).await
}

async fn process_loss(resumable: bool) -> anyhow::Result<()> {
    let argv = recovery_peer(if resumable { "resumable" } else { "ephemeral" });
    trial(argv, Trial::Normal, async |ctx: &TrialContext| {
        let api = ctx.api.as_ref();
        let id = &ctx.id;
        let write = start_text_run(api, id, "append one line").await?;
        let failed = wait_for_terminal_run(api, id, &write.id).await?;
        ensure!(failed.status == api::RunStatus::Failed);
        let expected = if resumable {
            api::RunFailureKindView::AgentInterrupted
        } else {
            api::RunFailureKindView::ConversationLost
        };
        ensure!(
            failed.failure.as_ref().map(|f| f.kind) == Some(expected),
            "{:?}",
            failed.failure
        );
        let effects = ctx.work.join("effects");
        ensure!(fs::read_to_string(&effects)? == "one line\n");

        let read = start_text_run(api, id, "read the file").await;
        if resumable {
            let next = wait_for_terminal_run(api, id, &read?.id).await?;
            ensure!(next.status == api::RunStatus::Completed);
            ensure!(next.output_text.as_deref() == Some("one line\n"));
        } else {
            let refused = read
                .expect_err("a lost conversation refuses later runs")
                .downcast::<api::AgentApiError>()?;
            ensure!(
                refused.kind == api::AgentApiErrorKind::ConversationLost,
                "{refused:?}"
            );
        }
        ensure!(fs::read_to_string(effects)? == "one line\n");
        let events = history(api, id).await?;
        let mut generations = Vec::new();
        let mut lost = Vec::new();
        let mut conversations = Vec::new();
        let mut tools = Vec::new();
        let mut reasoning = Vec::new();
        for event in &events {
            use api::ExternalAgentDiagnosticView as Diagnostic;
            match &event.kind {
                SessionEventKindView::ExternalAgentDiagnostic {
                    instance_id,
                    diagnostic: Diagnostic::InstanceStarted,
                } => generations.push(instance_id),
                SessionEventKindView::ExternalAgentDiagnostic {
                    instance_id,
                    diagnostic: Diagnostic::InstanceLost { .. },
                } => lost.push(instance_id),
                SessionEventKindView::ExternalAgentDiagnostic {
                    diagnostic:
                        Diagnostic::ConversationBound {
                            conversation_id,
                            restored,
                        },
                    ..
                } => conversations.push((conversation_id.as_str(), *restored)),
                _ => {}
            }
            for entry in agent_entries(event) {
                if entry.provider_item_id.as_deref() == Some("append") {
                    ensure!(event.joins.run_id.as_ref() == Some(&write.id));
                    let status = entry.display.as_ref().map(|step| step.status);
                    tools.push((entry_kind(entry), status, entry.text.as_deref()));
                } else if entry_kind(entry) == "reasoning" {
                    ensure!(event.joins.run_id.as_ref() == Some(&write.id));
                    reasoning.push(entry.text.as_deref());
                }
            }
        }
        ensure!(generations.len() == if resumable { 2 } else { 1 });
        ensure!(lost == [generations[0]]);
        let losses = events
            .iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    SessionEventKindView::ExternalConversationLost { .. }
                )
            })
            .count();
        ensure!(
            losses == usize::from(!resumable),
            "{losses} recorded losses"
        );
        let conversation_id = fs::read_to_string(ctx.work.join("conversation-id"))?;
        let mut expected = vec![(conversation_id.as_str(), false)];
        if resumable {
            ensure!(generations[0] != generations[1]);
            expected.push((conversation_id.as_str(), true));
            ensure!(reasoning.is_empty());
        } else {
            let burst: String = (0..80).map(|n| format!("{n},")).collect();
            ensure!(reasoning == [Some(burst.as_str())]);
        }
        ensure!(conversations == expected);
        use api::ToolItemStatus::{Cancelled, Running, Succeeded};
        let result = if resumable {
            ("toolResult", Some(Cancelled), None)
        } else {
            ("toolResult", Some(Succeeded), Some("applied"))
        };
        ensure!(tools == [("toolCall", Some(Running), None), result]);
        Ok(())
    })
    .await
}
