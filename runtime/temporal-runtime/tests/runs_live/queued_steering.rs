use harness::event_kind;

use super::*;
use gated::Generations;

pub(super) async fn with_gated_model(
    test: impl AsyncFnOnce(&GatewayAgentApi, &SessionId, &mut Generations) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    gated::with_gated_model(async |client, queue, session_id, generations| {
        let api = run_control_api(&client, queue, session_id, false).await?;
        test(&api, session_id, generations).await
    })
    .await
}

fn convert(session: &SessionId, target: &str, source: &str) -> RunSteerParams {
    RunSteerParams {
        session_id: session.as_str().to_owned(),
        run_id: target.to_owned(),
        queued_run_id: Some(source.to_owned()),
        items: vec![],
        submission_id: None,
        enqueue_if_finished: false,
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_queued_steering_is_atomic_and_idempotent() -> anyhow::Result<()> {
    with_gated_model(async |api, session, generations| {
        let target = start_text_run(api, session, "target").await?;
        let finish = generations.next(&target.id).await?;
        let sibling = start_text_run(api, session, "keep queued").await?;
        let source = start_text_run(api, session, "include the moon").await?;
        assert_eq!(source.status, api::RunStatus::Queued);

        let request = convert(session, &target.id, &source.id);
        let (first, retry) = tokio::try_join!(
            api.steer_run(request.clone()),
            api.steer_run(request.clone()),
        )?;
        let id = first
            .steering_id
            .expect("conversion must return a steering ID");
        assert_eq!(first.run.id, target.id);
        assert_eq!(retry.run.id, target.id);
        assert_eq!(retry.steering_id.as_ref(), Some(&id));
        let cancelled = read_run(api, session, &source.id).await?.unwrap();
        assert_eq!(cancelled.status, api::RunStatus::Cancelled);
        assert_eq!(cancelled.started_at_ms, None);
        assert_eq!(
            read_run(api, session, &sibling.id).await?.unwrap().status,
            api::RunStatus::Queued
        );

        finish.send(()).unwrap();
        generations.next(&target.id).await?.send(()).unwrap();
        let next = generations.next(&sibling.id).await?;
        let terminal = wait_for_terminal_run(api, session, &target.id).await?;
        assert_eq!(terminal.status, api::RunStatus::Completed);
        let steering = terminal
            .entries
            .iter()
            .filter_map(|entry| match &entry.source {
                Some(api::ContextEntrySourceView::Steering { steering_id, .. }) => {
                    Some(steering_id)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(steering, vec![&id]);
        assert!(
            final_assistant_text(&terminal)
                .unwrap()
                .contains("Steering received: include the moon")
        );

        // The original receipt must survive the change of active run.
        let late = api.steer_run(request).await?;
        assert_eq!(late.run.id, target.id);
        assert_eq!(late.steering_id, Some(id));
        let retargeted = api
            .steer_run(convert(session, &sibling.id, &source.id))
            .await
            .unwrap_err();
        assert_eq!(retargeted.kind, AgentApiErrorKind::Rejected);
        next.send(()).unwrap();
        let sibling = wait_for_terminal_run(api, session, &sibling.id).await?;
        assert_eq!(sibling.status, api::RunStatus::Completed);

        // xmin identifies the inserting transaction for these append-only rows.
        let store = pg_store_from_env().await?;
        let events: Vec<(String, String)> = sqlx::query_as(
            "SELECT event_kind, xmin::text FROM session_events
             WHERE universe_id = $1 AND session_id = $2 AND event_kind IN ($3, $4)
             ORDER BY seq",
        )
        .bind(store.config().universe_id)
        .bind(session.as_str())
        .bind(event_kind::RUN_QUEUED_CANCELLED)
        .bind(event_kind::RUN_STEERING_ACCEPTED)
        .fetch_all(store.pool())
        .await?;
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, event_kind::RUN_QUEUED_CANCELLED);
        assert_eq!(events[1].0, event_kind::RUN_STEERING_ACCEPTED);
        assert_eq!(events[0].1, events[1].1);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_queued_steering_rejects_stale_target_and_started_source()
-> anyhow::Result<()> {
    with_gated_model(async |api, session, generations| {
        let first = start_text_run(api, session, "first").await?;
        let finish = generations.next(&first.id).await?;
        let second = start_text_run(api, session, "second").await?;
        let third = start_text_run(api, session, "third").await?;
        let fourth = start_text_run(api, session, "fourth").await?;
        let stale = convert(session, &first.id, &third.id);
        let promoted = convert(session, &first.id, &second.id);
        finish.send(()).unwrap();
        let finish = generations.next(&second.id).await?;
        for request in [stale, promoted] {
            let err = api.steer_run(request).await.unwrap_err();
            assert_eq!(err.kind, AgentApiErrorKind::Rejected);
        }
        let queued = read_run(api, session, &third.id).await?.unwrap();
        assert_eq!(queued.status, api::RunStatus::Queued);
        assert!(matches!(&queued.source, api::RunViewSource::Input { items }
            if matches!(items.as_slice(), [InputItem::Text { text, .. }] if text == "third")));

        finish.send(()).unwrap();
        let finish = generations.next(&third.id).await?;
        // Even with a valid active target, a source that already ran is ineligible.
        let err = api
            .steer_run(convert(session, &third.id, &second.id))
            .await
            .unwrap_err();
        assert_eq!(err.kind, AgentApiErrorKind::Rejected);
        finish.send(()).unwrap();
        generations.next(&fourth.id).await?.send(()).unwrap();
        for run in [&first, &second, &third, &fourth] {
            let terminal = wait_for_terminal_run(api, session, &run.id).await?;
            assert_eq!(terminal.status, api::RunStatus::Completed);
        }
        let events = api
            .read_session_events(SessionEventsReadParams {
                session_id: session.as_str().to_owned(),
                direction: Default::default(),
                before: None,
                after: None,
                limit: Some(500),
                wait_ms: None,
            })
            .await?;
        assert!(events.complete);
        assert!(!events.events.iter().any(|event| matches!(
            event.kind,
            api::SessionEventKindView::RunSteeringAccepted { .. }
        )));
        Ok(())
    })
    .await
}
