//! Exercise the public configuration path without sending a prompt to a real model.
use super::*;
use api::{AgentApiErrorKind, ExternalOptionValue, ExternalSessionReadResponse};
use serde_json::Value;

type Options = BTreeMap<String, ExternalOptionValue>;

async fn settings(ctx: &TrialContext) -> anyhow::Result<ExternalSessionReadResponse> {
    let url = format!(
        "{}/external",
        ctx.follow_url.strip_suffix("/follow").unwrap()
    );
    Ok(reqwest::Client::new()
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn put(
    ctx: &TrialContext,
    revision: u64,
    options: Options,
) -> Result<u64, api::AgentApiError> {
    Ok(ctx
        .api
        .put_external_session(api::ExternalSessionPutParams {
            session_id: ctx.id.to_string(),
            expected_revision: Some(revision),
            options,
        })
        .await?
        .session
        .config_revision)
}

fn options(values: Value) -> Options {
    serde_json::from_value(values).unwrap()
}

/// What somebody set, as reading the session shows it.
async fn shown(ctx: &TrialContext) -> anyhow::Result<Options> {
    let view = read_session_view(&ctx.api, &ctx.id).await?;
    Ok(view.external.context("an external session")?.options)
}

fn scripted_agent() -> Vec<String> {
    vec![
        "python3".into(),
        "-u".into(),
        "-c".into(),
        include_str!("../fixtures/external_acp_settings.py").into(),
    ]
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and python3 for the scripted ACP agent"]
async fn each_kind_of_session_has_its_own_methods() -> anyhow::Result<()> {
    trial(scripted_agent(), Trial::Normal, check_own_methods).await
}

async fn check_own_methods(ctx: &TrialContext) -> anyhow::Result<()> {
    let api = &ctx.api;
    // A relative directory is below the root directory of the machine.
    let nested = ctx.work.join("shop");
    fs::create_dir(&nested)?;
    let id = SessionId::new(format!("{}-nested", ctx.id));
    let start = |directory: &str| api::ExternalSessionStartParams {
        directory: Some(directory.to_owned()),
        ..start_params(ctx, &id)
    };
    api.start_external_session(start("shop")).await?;
    let view = read_session_view(api, &id).await?;
    ensure!(
        view.external
            .as_ref()
            .and_then(|external| external.directory.as_deref())
            == nested.to_str(),
        "{view:?}"
    );
    ensure!(
        history(api, &id).await?.iter().any(|event| matches!(
            &event.kind,
            SessionEventKindView::ExternalSessionOpened { directory, .. }
                if directory.as_deref() == nested.to_str()
        )),
        "the opening event names another directory"
    );
    ensure!(view.config.is_none() && view.active_config.is_none() && view.profile.is_none());
    api.start_external_session(start("shop")).await?;
    api.start_external_session(start(nested.to_str().unwrap()))
        .await?;
    let other = api
        .start_external_session(start("other"))
        .await
        .unwrap_err();
    ensure!(other.kind == AgentApiErrorKind::Conflict, "{other}");
    let empty = api.start_external_session(start(" ")).await.unwrap_err();
    ensure!(empty.kind == AgentApiErrorKind::InvalidRequest, "{empty}");

    let ours = |id: &SessionId| api::SessionStartParams {
        session_id: Some(id.to_string()),
        config: Some(support::live::config_with_model(
            &support::live::openai_live_model(),
        )),
        ..Default::default()
    };
    let taken = api.start_session(ours(&id)).await.unwrap_err();
    ensure!(taken.kind == AgentApiErrorKind::Conflict, "{taken}");
    for refused in [
        api.put_session_config(api::SessionConfigPutParams {
            session_id: id.to_string(),
            profile: None,
            config: Some(Default::default()),
            environment: None,
            expected_config_revision: None,
        })
        .await
        .unwrap_err(),
        api.put_session_environment(api::SessionEnvironmentPutParams {
            session_id: id.to_string(),
            environment: None,
            expected_config_revision: None,
        })
        .await
        .unwrap_err(),
    ] {
        ensure!(
            refused.kind == AgentApiErrorKind::SessionCapabilityUnavailable
                && refused.message.contains("session/external/put"),
            "{refused}"
        );
    }
    api.close_session(api::SessionCloseParams {
        session_id: id.to_string(),
        force: true,
    })
    .await?;

    let own = SessionId::new(format!("{}-ours", ctx.id));
    api.start_session(ours(&own)).await?;
    let taken = api
        .start_external_session(start_params(ctx, &own))
        .await
        .unwrap_err();
    ensure!(taken.kind == AgentApiErrorKind::Conflict, "{taken}");
    let read = api::ExternalSessionReadParams {
        session_id: own.to_string(),
    };
    let put = api::ExternalSessionPutParams {
        session_id: own.to_string(),
        options: Default::default(),
        expected_revision: None,
    };
    for refused in [
        api.read_external_session(read).await.unwrap_err(),
        api.put_external_session(put).await.unwrap_err(),
    ] {
        ensure!(
            refused.kind == AgentApiErrorKind::SessionCapabilityUnavailable
                && refused.message.contains("session/config/put"),
            "{refused}"
        );
    }
    api.close_session(api::SessionCloseParams {
        session_id: own.to_string(),
        force: true,
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal and python3 for the scripted ACP agent"]
async fn settings_round_trip_and_reapply_on_restore() -> anyhow::Result<()> {
    let initial = options(json!({"preview":true}));
    trial_with_options(
        scripted_agent(),
        Trial::IdleRetirement,
        initial,
        check_round_trip,
    )
    .await
}

async fn check_round_trip(ctx: &TrialContext) -> anyhow::Result<()> {
    let initial = options(json!({"preview":true}));
    let saved = read_session_view(&ctx.api, &ctx.id).await?;
    ensure!(saved.config_revision == 1 && shown(ctx).await? == initial);
    ensure!(ctx.daemon.idle_report().await.running_server_count == 0);
    let menu = settings(ctx).await?;
    ensure!(menu.options == initial && menu.revision == 1 && menu.available.len() == 3);
    ensure!(
        history(&ctx.api, &ctx.id)
            .await?
            .iter()
            .all(|e| !matches!(e.kind, SessionEventKindView::RunAccepted { .. }))
    );
    let revision = put(
        ctx,
        1,
        options(json!({"backend":"large","custom-effort":"deep","preview":true})),
    )
    .await?;
    ensure!(revision == 2);
    ensure!(
        put(ctx, 1, options(json!({}))).await.unwrap_err().kind == api::AgentApiErrorKind::Conflict
    );
    let saved = options(json!({"backend":"large", "custom-effort":"deep"}));
    let revision = put(ctx, revision, saved.clone()).await?;
    ensure!(revision == 3);
    // A retried create after edits observes the session at its current revision.
    let retry = ctx
        .api
        .start_external_session(api::ExternalSessionStartParams {
            options: initial,
            ..start_params(ctx, &ctx.id)
        })
        .await?;
    ensure!(retry.session.config_revision == revision);
    ensure!(shown(ctx).await? == saved);
    ensure!(put(ctx, revision, saved.clone()).await? == revision);
    let menu = settings(ctx).await?;
    ensure!(menu.options == saved);
    // Releasing the override leaves this process's current choice intact.
    ensure!(menu.available.iter().any(|o| matches!(o, api::ExternalOption::Boolean { id, current_value:true,.. } if id == "preview")));
    let denied = put(ctx, revision, options(json!({"backend":"unavailable"})))
        .await
        .unwrap_err();
    ensure!(denied.kind == api::AgentApiErrorKind::Rejected, "{denied}");
    ensure!(settings(ctx).await?.revision == revision);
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
    let attempted = put(ctx, revision, options(json!({}))).await.unwrap_err();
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
    let invalid = options(json!({"backend":"small","custom-effort":"deep"}));
    ensure!(
        put(ctx, revision, invalid).await.unwrap_err().kind == api::AgentApiErrorKind::Rejected
    );
    let partial = settings(ctx).await?;
    ensure!(
        partial.requires_confirmation && partial.revision == revision && partial.options == saved
    );
    let recovery = put(ctx, revision, options(json!({}))).await?;
    let accepted = settings(ctx).await?;
    ensure!(
        !accepted.requires_confirmation
            && accepted.revision == recovery
            && accepted.options.is_empty()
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
        .available
        .iter()
        .find_map(|o| match o {
            api::ExternalOption::Select {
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
            api::ExternalOptionEntry::Choice(choice) => std::slice::from_ref(choice),
            api::ExternalOptionEntry::Group { options, .. } => options.as_slice(),
        })
        .find(|choice| choice.value != *current)
        .context("installed agent did not advertise another model")?;
    let changed = put(ctx, menu.revision, options(json!({id:alternate.value}))).await?;
    let menu = settings(ctx).await?;
    ensure!(menu.available.iter().any(|o| matches!(o, api::ExternalOption::Select { id: key, current_value,.. } if key == id && *current_value == alternate.value)));
    let restored = put(ctx, changed, options(json!({id:current}))).await?;
    put(ctx, restored, options(json!({}))).await?;
    ensure!(read_session_view(&ctx.api, &ctx.id).await?.runs.is_empty());
    Ok(())
}
