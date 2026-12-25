//! Exercise the public configuration path without sending a prompt to a real model.
use super::*;
use api::{ExternalSessionConfig, SessionConfigOptionsResponse};
use serde_json::Value;

async fn settings(ctx: &TrialContext) -> anyhow::Result<SessionConfigOptionsResponse> {
    let url = format!(
        "{}/config/options",
        ctx.follow_url.strip_suffix("/follow").unwrap()
    );
    Ok(reqwest::Client::new()
        .post(url)
        .json(&json!({}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn put(
    ctx: &TrialContext,
    revision: u64,
    config: ExternalSessionConfig,
) -> Result<u64, api::AgentApiError> {
    Ok(ctx
        .api
        .put_session_config(api::SessionConfigPutParams {
            session_id: ctx.id.to_string(),
            expected_config_revision: Some(revision),
            config: config.into(),
        })
        .await?
        .session
        .config_revision)
}

fn overrides(values: Value) -> ExternalSessionConfig {
    serde_json::from_value(json!({"type":"external","options":values})).unwrap()
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and python3 for the scripted ACP agent"]
async fn settings_round_trip_and_reapply_on_restore() -> anyhow::Result<()> {
    let initial = overrides(json!({"preview":true}));
    let argv = vec![
        "python3".into(),
        "-u".into(),
        "-c".into(),
        include_str!("../fixtures/external_acp_settings.py").into(),
    ];
    trial_with_config(argv, Trial::IdleRetirement, Some(initial), check_round_trip).await
}

async fn check_round_trip(ctx: &TrialContext) -> anyhow::Result<()> {
    let initial = overrides(json!({"preview":true}));
    let saved = read_session_view(&ctx.api, &ctx.id).await?;
    ensure!(saved.config == Some(initial.clone().into()) && saved.config_revision == 1);
    ensure!(ctx.daemon.idle_report().await.running_server_count == 0);
    let menu = settings(ctx).await?;
    ensure!(menu.config == initial && menu.config_revision == 1 && menu.options.len() == 3);
    ensure!(
        history(&ctx.api, &ctx.id)
            .await?
            .iter()
            .all(|e| !matches!(e.kind, SessionEventKindView::RunAccepted { .. }))
    );
    let revision = put(
        ctx,
        1,
        overrides(json!({"backend":"large","custom-effort":"deep","preview":true})),
    )
    .await?;
    ensure!(revision == 2);
    ensure!(
        put(ctx, 1, overrides(json!({}))).await.unwrap_err().kind
            == api::AgentApiErrorKind::Conflict
    );
    let saved = overrides(json!({"backend":"large", "custom-effort":"deep"}));
    let revision = put(ctx, revision, saved.clone()).await?;
    ensure!(revision == 3);
    // A retried create after edits observes the session at its current revision.
    let retry = ctx
        .api
        .start_session(api::SessionStartParams {
            session_id: Some(ctx.id.to_string()),
            engine: Some(api::SessionEngineInput::External {
                environment_id: ctx.environment.clone(),
                agent_id: "live".into(),
                cwd: None,
            }),
            config: Some(initial.clone().into()),
            ..Default::default()
        })
        .await?;
    ensure!(retry.session.config_revision == revision);
    ensure!(read_session_view(&ctx.api, &ctx.id).await?.config == Some(saved.clone().into()));
    ensure!(put(ctx, revision, saved.clone()).await? == revision);
    let menu = settings(ctx).await?;
    ensure!(menu.config == saved);
    // Releasing the override leaves this process's current choice intact.
    ensure!(menu.options.iter().any(|o| matches!(o, api::SessionConfigOption::Boolean { id, current_value:true,.. } if id == "preview")));
    let denied = put(ctx, revision, overrides(json!({"backend":"unavailable"})))
        .await
        .unwrap_err();
    ensure!(denied.kind == api::AgentApiErrorKind::Rejected, "{denied}");
    ensure!(settings(ctx).await?.config_revision == revision);
    tokio::time::timeout(
        Duration::from_secs(100),
        wait_for_event(&ctx.api, &ctx.id, |e| {
            matches!(
                e,
                SessionEventKindView::ExternalAgentDiagnostic {
                    diagnostic: api::ExternalAgentDiagnosticView::InstanceStopped,
                    ..
                }
            )
        }),
    )
    .await
    .context("idle agent did not retire")??;
    let run = start_text_run(&ctx.api, &ctx.id, "report effective configuration").await?;
    let attempted = put(ctx, revision, overrides(json!({}))).await.unwrap_err();
    ensure!(
        attempted.kind == api::AgentApiErrorKind::Rejected,
        "{attempted}"
    );
    fs::write(ctx.work.join("release"), b"ready")?;
    let run = wait_for_terminal_run(&ctx.api, &ctx.id, &run.id).await?;
    ensure!(
        run.output_text.as_deref() == Some("large/deep/False"),
        "restored run: {:?} {:?}",
        run.output_text,
        run.failure
    );

    // Switching to the small model removes the previously available deep setting.
    let invalid = overrides(json!({"backend":"small","custom-effort":"deep"}));
    ensure!(
        put(ctx, revision, invalid).await.unwrap_err().kind == api::AgentApiErrorKind::Rejected
    );
    let partial = settings(ctx).await?;
    ensure!(
        partial.requires_confirmation
            && partial.config_revision == revision
            && partial.config == saved
    );
    let recovery = put(ctx, revision, overrides(json!({}))).await?;
    let accepted = settings(ctx).await?;
    ensure!(
        !accepted.requires_confirmation
            && accepted.config_revision == recovery
            && accepted.config.options.is_empty()
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and an installed ACP agent with two available models"]
async fn settings_switch_an_installed_model_without_a_turn() -> anyhow::Result<()> {
    trial(installed_agent()?, Trial::Normal, switch_installed_model).await
}

async fn switch_installed_model(ctx: &TrialContext) -> anyhow::Result<()> {
    let menu = settings(ctx).await?;
    let (id, current, choices) = menu
        .options
        .iter()
        .find_map(|o| match o {
            api::SessionConfigOption::Select {
                id,
                category,
                current_value,
                options,
                ..
            } if category.as_deref() == Some("model") => Some((id, current_value, options)),
            _ => None,
        })
        .context("installed agent did not advertise a model selector")?;
    let alternate = choices
        .iter()
        .flat_map(|entry| match entry {
            api::SessionConfigSelectEntry::Choice(choice) => std::slice::from_ref(choice),
            api::SessionConfigSelectEntry::Group { options, .. } => options.as_slice(),
        })
        .find(|choice| choice.value != *current)
        .context("installed agent did not advertise another model")?;
    let changed = put(
        ctx,
        menu.config_revision,
        overrides(json!({id:alternate.value})),
    )
    .await?;
    let menu = settings(ctx).await?;
    ensure!(menu.options.iter().any(|o| matches!(o, api::SessionConfigOption::Select { id: key, current_value,.. } if key == id && *current_value == alternate.value)));
    let restored = put(ctx, changed, overrides(json!({id:current}))).await?;
    put(ctx, restored, overrides(json!({}))).await?;
    ensure!(read_session_view(&ctx.api, &ctx.id).await?.runs.is_empty());
    Ok(())
}
