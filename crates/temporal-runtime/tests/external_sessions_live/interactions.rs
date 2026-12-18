use super::*;
use temporalio_client::{UntypedWorkflow, WorkflowTerminateOptions};

fn detached_form_peer() -> Vec<String> {
    [
        "python3",
        "-u",
        "-c",
        include_str!("../fixtures/external_acp_detached_form.py"),
    ]
    .map(str::to_owned)
    .to_vec()
}

async fn answer_project_name(
    ctx: &TrialContext,
    question: &api::InteractionView,
    name: &str,
) -> anyhow::Result<api::InteractionResponseResult> {
    let response = ctx
        .api
        .respond_interactions(api::InteractionsRespondParams {
            session_id: ctx.id.to_string(),
            responses: vec![api::InteractionResponseInput {
                interaction_id: question.interaction_id.clone(),
                action: api::InteractionAction::Accept,
                values: [("project".into(), api::InteractionValue::Text(name.into()))].into(),
                note: None,
            }],
        })
        .await?;
    let [result] = response
        .results
        .try_into()
        .map_err(|results| anyhow::anyhow!("expected one response result, got {results:?}"))?;
    Ok(result)
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL, Temporal, and python3"]
async fn an_answer_reaches_a_restored_conversation_after_controller_restart() -> anyhow::Result<()>
{
    trial(detached_form_peer(), Trial::Normal, async |ctx| {
        let api = ctx.api.as_ref();
        let id = &ctx.id;
        let asking = start_text_run(api, id, "Ask for a project name").await?;
        let completed = wait_for_terminal_run(api, id, &asking.id).await?;
        ensure!(
            completed.status == api::RunStatus::Completed,
            "{completed:?}"
        );
        let [question] = completed.pending_interactions.as_slice() else {
            anyhow::bail!("expected one open question after the run ended: {completed:?}");
        };
        ensure!(
            !question.blocking && question.run_id == asking.id,
            "{question:?}"
        );

        ctx.client
            .get_workflow_handle::<UntypedWorkflow>(temporal_workflow::compose_workflow_id(
                live_universe_id()?,
                id,
            ))
            .terminate(
                WorkflowTerminateOptions::builder()
                    .reason("rebuild the controller from the log with an open question")
                    .build(),
            )
            .await?;
        let restarted = api
            .restart_session(api::SessionRestartParams {
                session_id: id.to_string(),
            })
            .await?;
        ensure!(restarted.restarted);
        ensure!(ctx.daemon.idle_report().await.running_server_count == 0);
        let open = read_session_view(api, id).await?.pending_interactions;
        assert_eq!(open, std::slice::from_ref(question));

        let result = answer_project_name(ctx, question, "Orchid").await?;
        ensure!(
            result.status == api::InteractionResponseStatus::Responded,
            "{result:?}"
        );
        let delivery = result
            .delivered_to
            .as_deref()
            .context("answer was not delivered")?;
        ensure!(delivery != asking.id);
        let answered = wait_for_terminal_run(api, id, delivery).await?;
        ensure!(answered.status == api::RunStatus::Completed, "{answered:?}");
        assert_eq!(
            answered.output_text.as_deref(),
            Some("Received > What should we call the project?\n\nOrchid")
        );
        ensure!(
            read_session_view(api, id)
                .await?
                .pending_interactions
                .is_empty()
        );

        let events = history(api, id).await?;
        ensure!(events.iter().any(|event| matches!(
            &event.kind,
            SessionEventKindView::InteractionResponded {
                run_id,
                interaction_id,
                action: api::InteractionAction::Accept,
                ..
            } if run_id == &asking.id && interaction_id == &question.interaction_id
        )));
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL, Temporal, and python3"]
async fn a_refused_steer_leaves_a_detached_question_open_for_retry() -> anyhow::Result<()> {
    trial(detached_form_peer(), Trial::Normal, async |ctx| {
        let api = ctx.api.as_ref();
        let id = &ctx.id;
        let asking = start_text_run(api, id, "Ask for a project name while working").await?;
        tokio::time::timeout(
            Duration::from_secs(25),
            wait_for_event(api, id, |event| matches!(
                event,
                SessionEventKindView::InteractionRequested { run_id, .. } if run_id == &asking.id
            )),
        )
        .await
        .context("the agent did not ask a question")??;
        let open = read_session_view(api, id).await?.pending_interactions;
        let [question] = open.as_slice() else {
            anyhow::bail!("expected one open question, got {open:?}");
        };
        ensure!(!question.blocking);

        // Retrying identical input is allowed after an explicit refusal, as is
        // correcting it after the agent refuses a second time.
        for _ in 0..2 {
            let refused = answer_project_name(ctx, question, "Cedar").await?;
            ensure!(
                refused.status == api::InteractionResponseStatus::Failed,
                "{refused:?}"
            );
            let failure = refused.failure.context("steering refusal was missing")?;
            ensure!(failure.kind == api::InteractionResponseFailureKind::Rejected);
            ensure!(
                failure.message.contains("scripted steering refusal"),
                "{failure:?}"
            );
            assert_eq!(read_session_view(api, id).await?.pending_interactions, open);
        }

        let accepted = answer_project_name(ctx, question, "Orchid").await?;
        ensure!(
            accepted.status == api::InteractionResponseStatus::Responded,
            "{accepted:?}"
        );
        assert_eq!(accepted.delivered_to.as_deref(), Some(asking.id.as_str()));
        let completed = wait_for_terminal_run(api, id, &asking.id).await?;
        ensure!(
            completed.status == api::RunStatus::Completed,
            "{completed:?}"
        );
        assert_eq!(
            completed.output_text.as_deref(),
            Some("Received > What should we call the project?\n\nOrchid")
        );
        ensure!(completed.pending_interactions.is_empty());
        Ok(())
    })
    .await
}
