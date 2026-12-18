use super::*;
use api::{AgentApiErrorKind, RunStatus, RunSteerParams};
use harness::external::kind;

async fn queue_behind_prompt(ctx: &TrialContext, text: &str) -> anyhow::Result<RunSteerParams> {
    let target = start_text_run(&ctx.api, &ctx.id, "wait for my instruction").await?;
    wait_until("active ACP prompt", Duration::from_secs(25), async || {
        Ok(ctx.work.join("awaiting-steer").exists())
    })
    .await?;
    let source = start_text_run(&ctx.api, &ctx.id, text).await?;
    assert_eq!(source.status, RunStatus::Queued);
    Ok(RunSteerParams {
        session_id: ctx.id.to_string(),
        run_id: target.id,
        queued_run_id: Some(source.id),
        items: vec![],
        submission_id: None,
        enqueue_if_finished: false,
    })
}

async fn assert_still_queued(ctx: &TrialContext, request: &RunSteerParams) -> anyhow::Result<()> {
    let source = read_run(&ctx.api, &ctx.id, request.queued_run_id.as_deref().unwrap())
        .await?
        .context("queued source missing")?;
    assert_eq!(source.status, RunStatus::Queued);
    assert_eq!(source.started_at_ms, None);
    assert_no_injection(ctx).await
}

async fn assert_no_injection(ctx: &TrialContext) -> anyhow::Result<()> {
    for event in history(&ctx.api, &ctx.id).await? {
        ensure!(!matches!(
            event.kind,
            SessionEventKindView::RunSteeringAccepted { .. }
        ));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and python3 for the scripted ACP agent"]
async fn external_queued_steering_commits_once_on_ack_and_replays_the_receipt() -> anyhow::Result<()>
{
    trial(
        recovery_peer("queued-steering"),
        Trial::Normal,
        async |ctx| {
            let api = ctx.api.as_ref();
            let request = queue_behind_prompt(ctx, "inject once").await?;
            let source = request.queued_run_id.as_deref().unwrap();
            let first = api.steer_run(request.clone());
            let retry = api.steer_run(request.clone());
            tokio::pin!(first, retry);
            // Keep both calls live while the peer has the input but has not replied.
            tokio::select! {
                result = &mut first => anyhow::bail!("conversion returned before ACK: {result:?}"),
                result = &mut retry => anyhow::bail!("retry returned before ACK: {result:?}"),
                result = async {
                    wait_until("pending ACP steering", Duration::from_secs(25), async || {
                        Ok(ctx.work.join("before-ack").exists())
                    }).await?;
                    let err = api.cancel_run(api::RunCancelParams {
                        session_id: ctx.id.to_string(),
                        run_id: source.to_owned(),
                    }).await.unwrap_err();
                    assert_eq!(err.kind, AgentApiErrorKind::Conflict, "{err:?}");
                    assert_still_queued(ctx, &request).await
                } => result?,
            }
            fs::write(ctx.work.join("release"), "")?;
            let (receipt, concurrent) = tokio::try_join!(first, retry)?;
            let steering_id = receipt.steering_id.context("missing steering receipt")?;
            assert_eq!(receipt.run.id, request.run_id);
            assert_eq!(concurrent.run.id, request.run_id);
            assert_eq!(concurrent.steering_id.as_ref(), Some(&steering_id));
            let cancelled = read_run(api, &ctx.id, source)
                .await?
                .context("source missing")?;
            assert_eq!(cancelled.status, RunStatus::Cancelled);
            assert_eq!(cancelled.started_at_ms, None);

            let target = wait_for_terminal_run(api, &ctx.id, &request.run_id).await?;
            assert_eq!(target.status, RunStatus::Completed);
            assert_eq!(target.output_text.as_deref(), Some("Received inject once"));
            let committed: Vec<_> = target
                .entries
                .iter()
                .filter_map(|entry| match &entry.source {
                    Some(api::ContextEntrySourceView::Steering { steering_id, .. }) => {
                        Some(steering_id)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(committed, [&steering_id]);
            let late = api.steer_run(request).await?;
            assert_eq!(late.run.id, target.id);
            assert_eq!(late.steering_id, Some(steering_id));
            assert_eq!(
                fs::read_to_string(ctx.work.join("effects"))?,
                "inject once\n"
            );
            ensure!(!ctx.work.join("ordinary-prompts").exists());

            // xmin identifies the inserting transaction for these append-only rows.
            let store = pg_store_from_env().await?;
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT event_kind, xmin::text FROM session_events
                 WHERE universe_id = $1 AND session_id = $2 AND event_kind IN ($3, $4, $5, $6)
                 ORDER BY seq",
            )
            .bind(store.config().universe_id)
            .bind(ctx.id.as_str())
            .bind(kind::CANCELLATION_REQUESTED)
            .bind(kind::RUN_CANCELLED)
            .bind(kind::STEERING_ACCEPTED)
            .bind(kind::INPUT_COMMITTED)
            .fetch_all(store.pool())
            .await?;
            assert_eq!(
                rows.iter()
                    .map(|(kind, _)| kind.as_str())
                    .collect::<Vec<_>>(),
                [
                    kind::INPUT_COMMITTED, // original prompt
                    kind::CANCELLATION_REQUESTED,
                    kind::RUN_CANCELLED,
                    kind::STEERING_ACCEPTED,
                    kind::INPUT_COMMITTED,
                ]
            );
            ensure!(rows[1..].iter().all(|(_, tx)| tx == &rows[1].1), "{rows:?}");
            Ok(())
        },
    )
    .await
}

async fn assert_ordinary_prompt(
    ctx: &TrialContext,
    request: &RunSteerParams,
    text: &str,
) -> anyhow::Result<()> {
    let source =
        wait_for_terminal_run(&ctx.api, &ctx.id, request.queued_run_id.as_deref().unwrap()).await?;
    assert_eq!(source.status, RunStatus::Completed, "{source:?}");
    assert!(source.started_at_ms.is_some());
    assert_eq!(source.output_text, Some(format!("Prompted {text}")));
    assert_eq!(
        fs::read_to_string(ctx.work.join("ordinary-prompts"))?,
        format!("{text}\n")
    );
    assert_no_injection(ctx).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and python3 for the scripted ACP agent"]
async fn external_queued_steering_refusal_preserves_the_original_prompt() -> anyhow::Result<()> {
    trial(
        recovery_peer("queued-steering"),
        Trial::Normal,
        async |ctx| {
            let text = "reject this injection";
            let request = queue_behind_prompt(ctx, text).await?;
            let err = ctx.api.steer_run(request.clone()).await.unwrap_err();
            assert_eq!(err.kind, AgentApiErrorKind::Rejected, "{err:?}");
            assert_still_queued(ctx, &request).await?;
            fs::write(ctx.work.join("release"), "")?;
            assert_ordinary_prompt(ctx, &request, text).await?;
            assert_eq!(
                fs::read_to_string(ctx.work.join("effects"))?,
                format!("{text}\n")
            );
            Ok(())
        },
    )
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and python3 for the scripted ACP agent"]
async fn external_queued_steering_requires_an_advertised_capability() -> anyhow::Result<()> {
    trial(
        recovery_peer("unsupported-steering"),
        Trial::Normal,
        async |ctx| {
            let text = "ordinary only";
            let request = queue_behind_prompt(ctx, text).await?;
            let err = ctx.api.steer_run(request.clone()).await.unwrap_err();
            assert_eq!(
                err.kind,
                AgentApiErrorKind::SessionCapabilityUnavailable,
                "{err:?}"
            );
            assert_still_queued(ctx, &request).await?;
            fs::write(ctx.work.join("release"), "")?;
            assert_ordinary_prompt(ctx, &request, text).await?;
            ensure!(!ctx.work.join("effects").exists());
            Ok(())
        },
    )
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and python3 for the scripted ACP agent"]
async fn external_queued_steering_lost_ack_keeps_the_prompt_without_redispatch()
-> anyhow::Result<()> {
    trial(
        recovery_peer("queued-steering"),
        Trial::Normal,
        async |ctx| {
            let text = "lose the acknowledgement";
            let request = queue_behind_prompt(ctx, text).await?;
            let err = ctx.api.steer_run(request.clone()).await.unwrap_err();
            assert_eq!(err.kind, AgentApiErrorKind::Conflict, "{err:?}");
            // The peer saw a steering attempt but never confirmed injection. The
            // original queued run can still prompt the restored conversation.
            assert_ordinary_prompt(ctx, &request, text).await?;
            let retry = ctx.api.steer_run(request).await.unwrap_err();
            assert_eq!(retry.kind, AgentApiErrorKind::Conflict, "{retry:?}");
            assert_eq!(
                fs::read_to_string(ctx.work.join("effects"))?,
                format!("{text}\n")
            );
            Ok(())
        },
    )
    .await
}
