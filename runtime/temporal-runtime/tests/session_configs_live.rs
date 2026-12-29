//! Sessions that follow a profile, stay on one revision of it or have a configuration of their
//! own, and what they do when it changes.

#[path = "support/gated.rs"]
mod gated;
mod support;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use api::{
    AgentApiErrorKind, AgentApiService, AgentConfig, ProfileDocument, ProfileId,
    SessionConfigPutParams, SessionEventKindView, SessionStartParams,
};
use harness::{
    SessionId,
    storage::{BlobStore as _, SessionStore as _},
};
use support::live::{
    LIVE_TEST_LOCK, config_with_model, fake_worker_activities, openai_live_model,
    read_session_view, require_storage_live_env, run_with_live_worker, start_text_run,
    wait_for_terminal_run,
};
use temporal_runtime::{gateway::GatewayAgentApi, pg_store_from_env};
use temporalio_client::Client;

/// The gateway of one test, and the names of everything that the test creates.
struct Fixture {
    api: GatewayAgentApi,
    store: Arc<store_pg::PgStore>,
    client: Client,
    queue: String,
    unique: String,
    profile_id: ProfileId,
    sessions: std::cell::RefCell<Vec<SessionId>>,
}

impl Fixture {
    async fn new(client: Client, queue: String) -> anyhow::Result<Self> {
        let store = pg_store_from_env().await?;
        support::live::seed_agent_default(&store, &openai_live_model()).await?;
        let unique = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
        Ok(Self {
            api: GatewayAgentApi::builder(client.clone(), store.clone())
                .with_task_queue(queue.clone())
                .build(),
            store,
            client,
            queue,
            profile_id: ProfileId::new(format!("coder-{unique}")),
            unique,
            sessions: Default::default(),
        })
    }

    /// Another gateway, whose deployment says `catalog` about models.
    fn gateway_with(&self, catalog: &str) -> GatewayAgentApi {
        GatewayAgentApi::builder(self.client.clone(), self.store.clone())
            .with_task_queue(self.queue.clone())
            .with_model_catalog(support::live::catalog_with(catalog))
            .build()
    }

    fn session(&self, name: &str) -> SessionId {
        let id = SessionId::new(format!("session_{name}_{}", self.unique));
        self.sessions.borrow_mut().push(id.clone());
        id
    }

    async fn close_sessions(&self) -> anyhow::Result<()> {
        for id in self.sessions.take() {
            self.api
                .close_session(api::SessionCloseParams {
                    session_id: id.to_string(),
                    force: true,
                })
                .await?;
        }
        Ok(())
    }

    fn following(&self) -> api::SessionProfile {
        api::SessionProfile {
            profile_id: self.profile_id.clone(),
            revision: None,
            follow: true,
        }
    }

    fn pinned(&self) -> api::SessionProfile {
        api::SessionProfile {
            follow: false,
            ..self.following()
        }
    }

    async fn start(&self, id: &SessionId, profile: api::SessionProfile) -> anyhow::Result<()> {
        self.api
            .start_session(SessionStartParams {
                session_id: Some(id.to_string()),
                profile: Some(profile),
                ..Default::default()
            })
            .await?;
        Ok(())
    }

    /// Save the profile, and answer with its revision.
    async fn save(&self, document: ProfileDocument) -> anyhow::Result<u64> {
        Ok(self
            .api
            .put_profile(api::ProfilePutParams {
                profile: api::AgentProfileInput {
                    profile_id: self.profile_id.clone(),
                    display_name: None,
                    description: None,
                    document,
                },
                expected_revision: None,
            })
            .await?
            .profile
            .revision)
    }

    async fn put(
        &self,
        id: &SessionId,
        profile: Option<api::SessionProfile>,
        config: Option<AgentConfig>,
    ) -> Result<api::SessionMutationView, api::AgentApiError> {
        self.api
            .put_session_config(SessionConfigPutParams {
                session_id: id.to_string(),
                profile,
                config,
                environment: None,
                expected_config_revision: None,
            })
            .await
            .map(|response| response.session)
    }

    async fn move_to(
        &self,
        id: &SessionId,
        environment: Option<api::SessionEnvironment>,
    ) -> Result<(), api::AgentApiError> {
        self.api
            .put_session_environment(api::SessionEnvironmentPutParams {
                session_id: id.to_string(),
                environment,
                expected_config_revision: None,
            })
            .await
            .map(|_| ())
    }

    async fn run(&self, id: &SessionId, text: &str) -> anyhow::Result<()> {
        let run = start_text_run(&self.api, id, text).await?;
        let run = wait_for_terminal_run(&self.api, id, &run.id).await?;
        anyhow::ensure!(run.status == api::RunStatus::Completed, "{run:?}");
        Ok(())
    }

    async fn view(&self, id: &SessionId) -> anyhow::Result<api::SessionView> {
        read_session_view(&self.api, id).await
    }

    async fn config(&self, id: &SessionId) -> anyhow::Result<api::ActiveConfig> {
        let view = self.view(id).await?;
        Ok(view.active_config.expect("an active configuration"))
    }

    async fn status(&self, id: &SessionId) -> anyhow::Result<api::SessionConfigStatus> {
        let view = self.view(id).await?;
        Ok(view.config_status.expect("the status of the configuration"))
    }

    /// The revision of the profile that the session was configured with last.
    async fn applied(&self, id: &SessionId) -> anyhow::Result<Option<u64>> {
        let applied = self.status(id).await?.applied;
        Ok(applied.and_then(|origin| origin.profile_revision))
    }

    async fn head(&self, id: &SessionId) -> anyhow::Result<Option<u64>> {
        let head = self.store.head(id).await?;
        Ok(head.map(|head| head.seq.as_u64()))
    }

    async fn events(&self, id: &SessionId) -> anyhow::Result<Vec<SessionEventKindView>> {
        let page = self
            .api
            .read_session_events(api::SessionEventsReadParams {
                session_id: id.to_string(),
                direction: Default::default(),
                before: None,
                after: None,
                limit: Some(500),
                wait_ms: None,
            })
            .await?;
        anyhow::ensure!(page.complete, "more events than expected");
        Ok(page.events.into_iter().map(|event| event.kind).collect())
    }

    async fn put_server(&self, execution: api::RemoteMcpExecution) -> anyhow::Result<String> {
        let server_id = format!("crm-{}", self.unique);
        self.api
            .put_mcp_server(api::McpServerPutParams {
                server: api::McpServerInput {
                    server_id: server_id.clone(),
                    display_name: None,
                    server_url: format!("https://{}.example.test/mcp", self.unique),
                    default_server_label: "crm".to_owned(),
                    description: None,
                    allowed_tools: None,
                    execution,
                    exposure: api::RemoteMcpExposure::Inject,
                    approval: api::RemoteMcpApprovalPolicy::Never,
                    defer_loading: None,
                    allow_private_network: false,
                    auth_policy: api::McpServerAuthPolicy::None,
                    credential: None,
                    headers: Default::default(),
                    status: api::McpServerStatus::Active,
                },
                expected_revision: None,
            })
            .await?;
        Ok(server_id)
    }

    /// Machines that are declared and have no daemon yet. A session can be on one.
    async fn machines<const N: usize>(&self) -> anyhow::Result<[String; N]> {
        let key = format!("key-{}", self.unique);
        self.api
            .create_environment_registration_key(api::EnvironmentRegistrationKeyCreateParams {
                registration_key_id: Some(key.clone()),
                display_name: "session configs live".to_owned(),
                identity_mode: api::EnvironmentIdentityModeView::Persistent,
                max_active_environments: None,
                ephemeral_disconnect_grace_ms: None,
                offline_close_after_ms: None,
                declared_only: true,
                expires_at_ms: None,
            })
            .await?;
        let machines = std::array::from_fn(|index| format!("machine-{index}-{}", self.unique));
        for environment_id in &machines {
            self.api
                .put_registered_environment(api::EnvironmentRegisteredPutParams {
                    environment_id: environment_id.clone(),
                    registration_key_id: key.clone(),
                    name: environment_id.clone(),
                    display_name: None,
                    metadata: Default::default(),
                })
                .await?;
        }
        Ok(machines)
    }
}

fn document(config: AgentConfig) -> ProfileDocument {
    ProfileDocument {
        config,
        ..Default::default()
    }
}

fn plain() -> AgentConfig {
    config_with_model(&openai_live_model())
}

fn on_a_machine(access: api::EnvironmentAccess) -> AgentConfig {
    AgentConfig {
        environment_use: Some(api::EnvironmentUse {
            access,
            instructions: false,
            skills: false,
            mcp_servers: false,
            agents: false,
        }),
        ..plain()
    }
}

fn machine(environment_id: &str, directory: Option<&str>) -> api::SessionEnvironment {
    api::SessionEnvironment {
        environment_id: Some(environment_id.to_owned()),
        directory: directory.map(str::to_owned),
    }
}

async fn with_fixture(
    test: impl AsyncFnOnce(&Fixture) -> anyhow::Result<()> + 'static,
) -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, |client, queue, _| async move {
        let fixture = Fixture::new(client, queue).await?;
        test(&fixture).await?;
        fixture.close_sessions().await
    })
    .await
}

/// Counts the statements that look at what was chosen for a session.
#[derive(Clone, Default)]
struct ConfigQueries {
    configs: Arc<AtomicUsize>,
    documents: Arc<AtomicUsize>,
}

impl ConfigQueries {
    fn take(&self) -> (usize, usize) {
        (
            self.configs.swap(0, Ordering::SeqCst),
            self.documents.swap(0, Ordering::SeqCst),
        )
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ConfigQueries {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Statement(String);
        impl tracing::field::Visit for Statement {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{value:?}"));
            }
        }
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let mut statement = Statement(String::new());
        event.record(&mut statement);
        if statement.0.contains("session_configs") {
            self.configs.fetch_add(1, Ordering::SeqCst);
        }
        if statement.0.contains("agent_profile_revisions") {
            self.documents.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_an_edit_of_a_profile_writes_no_session_and_reaches_each_with_its_next_run()
-> anyhow::Result<()> {
    with_fixture(async |f| {
        let server_id = f.put_server(api::RemoteMcpExecution::Provider).await?;
        let first = f.save(document(plain())).await?;
        let followers = ["one", "two", "three"].map(|name| f.session(name));
        for id in &followers {
            f.start(id, f.following()).await?;
        }
        let pinned = f.session("pinned");
        f.start(&pinned, f.pinned()).await?;
        let mut heads = Vec::new();
        for id in &followers {
            heads.push(f.head(id).await?);
        }

        // Only the profile is written.
        let with_server = AgentConfig {
            mcp_servers: vec![server_id.clone()],
            ..plain()
        };
        let second = f.save(document(with_server.clone())).await?;
        assert_eq!(second, first + 1);
        for (id, head) in followers.iter().zip(heads) {
            assert_eq!(f.head(id).await?, head);
            let view = f.view(id).await?;
            let status = view.config_status.as_ref().expect("a status");
            assert!(status.pending && view.config_revision == 1, "{view:?}");
        }

        for id in &followers {
            f.run(id, "after the edit").await?;
            assert_eq!(
                f.config(id).await?.mcp_servers,
                std::slice::from_ref(&server_id)
            );
            assert_eq!(f.applied(id).await?, Some(second));
            assert!(!f.status(id).await?.pending);
        }
        let changed = f
            .events(&followers[0])
            .await?
            .into_iter()
            .filter_map(|event| match event {
                SessionEventKindView::SessionConfigChanged { origin, .. } => origin,
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].profile_revision, Some(second));

        // The same content has the same number, and nobody does anything.
        assert_eq!(f.save(document(with_server)).await?, second);
        assert!(!f.status(&followers[0]).await?.pending);

        // Saving the revision before it again undoes the edit.
        let third = f.save(document(plain())).await?;
        assert_eq!(third, second + 1);
        f.run(&followers[0], "after going back").await?;
        assert!(f.config(&followers[0]).await?.mcp_servers.is_empty());
        assert_eq!(f.applied(&followers[0]).await?, Some(third));

        // The list says who uses the profile, and with which revision.
        let listed = f
            .api
            .list_sessions(api::SessionListParams {
                profile_id: Some(f.profile_id.clone()),
                ..Default::default()
            })
            .await?
            .sessions;
        assert_eq!(listed.len(), 4);
        for (id, revision, follow) in [
            (&followers[0], third, true),
            (&followers[1], second, true),
            (&pinned, first, false),
        ] {
            let row = listed.iter().find(|row| row.id == id.as_str()).unwrap();
            let profile = row.details.profile.as_ref().unwrap();
            assert_eq!((profile.revision, profile.follow), (Some(revision), follow));
        }

        // A session that does not follow stays as it is, also without the profile. It can go
        // to another revision of it, but nobody can start to use it.
        f.run(&pinned, "still the first revision").await?;
        f.api
            .delete_profile(api::ProfileDeleteParams {
                profile_id: f.profile_id.clone(),
            })
            .await?;
        f.run(&pinned, "without the profile").await?;
        assert_eq!(f.applied(&pinned).await?, Some(first));
        assert!(f.config(&pinned).await?.mcp_servers.is_empty());
        let at = |revision| api::SessionProfile {
            revision: Some(revision),
            ..f.pinned()
        };
        f.put(&pinned, Some(at(second)), None).await?;
        f.run(&pinned, "another revision").await?;
        assert_eq!(f.applied(&pinned).await?, Some(second));
        let follow = f.put(&pinned, Some(f.following()), None).await;
        assert_eq!(follow.unwrap_err().kind, AgentApiErrorKind::NotFound);
        let late = f.session("late");
        let start = f
            .api
            .start_session(SessionStartParams {
                session_id: Some(late.to_string()),
                profile: Some(at(second)),
                ..Default::default()
            })
            .await;
        assert_eq!(start.unwrap_err().kind, AgentApiErrorKind::NotFound);
        f.sessions.borrow_mut().retain(|id| *id != late);
        // One that follows keeps the last revision.
        f.run(&followers[1], "the last revision").await?;
        assert_eq!(f.applied(&followers[1]).await?, Some(third));
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_a_run_without_a_change_makes_one_query() -> anyhow::Result<()> {
    use tracing_subscriber::layer::SubscriberExt as _;
    let queries = ConfigQueries::default();
    let _subscriber = tracing::subscriber::set_default(
        tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new("sqlx::query=debug"))
            .with(queries.clone()),
    );
    with_fixture(async move |f| {
        f.save(document(plain())).await?;
        let id = f.session("quiet");
        f.start(&id, f.following()).await?;
        let run = async |text: &str| -> anyhow::Result<(usize, usize)> {
            // Submitting reads the session, so only count until the run has ended.
            queries.take();
            let run = start_text_run(&f.api, &id, text).await?;
            support::live::wait_until(
                "the run to end",
                std::time::Duration::from_secs(30),
                async || {
                    Ok(support::live::read_run(&f.api, &id, &run.id)
                        .await?
                        .is_some_and(|run| run.status == api::RunStatus::Completed))
                },
            )
            .await?;
            Ok(queries.take())
        };
        assert_eq!(run("without a change").await?, (1, 0));
        let mut changed = plain();
        support::live::limit_output(&mut changed, 9);
        f.save(document(changed)).await?;
        let (configs, documents) = run("with a change").await?;
        assert!(configs == 2 && documents == 1, "{configs} {documents}");
        assert_eq!(run("without a change again").await?, (1, 0));
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_a_session_stays_on_the_machine_it_chose_even_when_that_is_gone()
-> anyhow::Result<()> {
    with_fixture(async |f| {
        let [of_profile, chosen] = f.machines().await?;
        let profile = |access| ProfileDocument {
            environment: Some(machine(&of_profile, Some("app"))),
            ..document(on_a_machine(access))
        };
        f.save(profile(api::EnvironmentAccess::Exec)).await?;
        let id = f.session("chosen");
        f.api
            .start_session(SessionStartParams {
                session_id: Some(id.to_string()),
                profile: Some(f.following()),
                environment: Some(machine(&chosen, None)),
                ..Default::default()
            })
            .await?;
        let has_tool = async |tool: &str| -> anyhow::Result<bool> {
            let view = read_session_view(&f.api, &id).await?;
            Ok(view
                .active_tools
                .tools
                .iter()
                .any(|active| active.tool_id == tool))
        };
        // The directory of the profile is one on the machine of the profile.
        assert_eq!(
            f.config(&id).await?.environment,
            Some(machine(&chosen, None))
        );
        assert!(has_tool("env.run_process").await?);

        // A lower access applies on the session's own machine, too.
        f.save(profile(api::EnvironmentAccess::Read)).await?;
        f.run(&id, "only reading").await?;
        let config = f.config(&id).await?;
        assert_eq!(config.environment, Some(machine(&chosen, None)));
        assert_eq!(
            config.environment_use.unwrap().access,
            api::EnvironmentAccess::Read
        );
        assert!(!has_tool("env.run_process").await?);

        f.api
            .close_environment(api::EnvironmentCloseParams {
                environment_id: chosen.clone(),
            })
            .await?;
        support::live::wait_for_environment_state(
            &f.api,
            &chosen,
            api::EnvironmentStateView::Closed,
        )
        .await?;
        f.run(&id, "on a machine that is gone").await?;
        assert_eq!(
            f.config(&id).await?.environment,
            Some(machine(&chosen, None))
        );
        let text = read_session_view(&f.api, &id)
            .await?
            .active_context
            .entries
            .into_iter()
            .rfind(|entry| {
                entry.key.as_deref() == Some(tools::catalog::ENVIRONMENT_CATALOG_CONTEXT_KEY)
            })
            .and_then(|entry| entry.text)
            .expect("the model is told about its machine");
        // Its tools say that it is closed, and the text never names another machine.
        assert!(text.contains(&chosen), "{text}");
        assert!(!text.contains(&of_profile), "{text}");

        // An edit that says nothing about the machine still arrives.
        let mut edited = profile(api::EnvironmentAccess::Read);
        support::live::limit_output(&mut edited.config, 7);
        f.save(edited).await?;
        f.run(&id, "with an edit").await?;
        assert_eq!(
            f.config(&id).await?.model.options.max_output_tokens,
            Some(7)
        );

        // Without a choice of its own, it is where its profile is.
        f.move_to(&id, None).await?;
        f.run(&id, "with the profile").await?;
        assert_eq!(
            f.config(&id).await?.environment,
            Some(machine(&of_profile, Some("app")))
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_a_session_leaves_its_profile_and_follows_it_again() -> anyhow::Result<()> {
    with_fixture(async |f| {
        let [only] = f.machines().await?;
        let profile = |max_output: u32| {
            let mut config = on_a_machine(api::EnvironmentAccess::Edit);
            config.instructions = Some("Work carefully.".to_owned());
            support::live::limit_output(&mut config, max_output);
            ProfileDocument {
                environment: Some(machine(&only, Some("app"))),
                ..document(config)
            }
        };
        f.save(profile(10)).await?;
        let id = f.session("copy");
        f.start(&id, f.following()).await?;
        f.run(&id, "with the profile").await?;
        let before = f.config(&id).await?;

        // A copy with one change, and the machine that the session had.
        let mut own = profile(10).config;
        own.tools.timers = true;
        let saved = f
            .api
            .put_session_config(SessionConfigPutParams {
                session_id: id.to_string(),
                profile: None,
                config: Some(own.clone()),
                environment: Some(before.environment.clone()),
                expected_config_revision: Some(1),
            })
            .await?;
        assert_eq!(saved.session.config_revision, 2);
        f.run(&id, "with its own config").await?;
        let mut expected = before.clone();
        expected.tools.timers = true;
        assert_eq!(f.config(&id).await?, expected);
        let view = f.view(&id).await?;
        assert_eq!((view.config, view.profile), (Some(own), None));

        f.save(profile(20)).await?;
        assert!(!f.status(&id).await?.pending);
        f.run(&id, "still its own config").await?;
        assert_eq!(f.config(&id).await?, expected);

        f.put(&id, Some(f.following()), None).await?;
        f.run(&id, "with the profile again").await?;
        let mut expected = before;
        expected.model.options.max_output_tokens = Some(20);
        assert_eq!(f.config(&id).await?, expected);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_a_change_waits_for_the_next_run_that_starts() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    gated::with_gated_model(async |client, queue, id, generations| {
        let f = Fixture::new(client, queue).await?;
        let [old, new] = f.machines().await?;
        let profile = |max_output: u32| {
            let mut config = on_a_machine(api::EnvironmentAccess::Read);
            support::live::limit_output(&mut config, max_output);
            ProfileDocument {
                environment: Some(machine(&old, None)),
                ..document(config)
            }
        };
        f.save(profile(5)).await?;
        f.start(id, f.following()).await?;
        let now = async || -> anyhow::Result<(Option<String>, Option<u32>)> {
            let config = f.config(id).await?;
            Ok((
                config
                    .environment
                    .and_then(|machine| machine.environment_id),
                config.model.options.max_output_tokens,
            ))
        };

        let first = start_text_run(&f.api, id, "first").await?;
        let finish = generations.next(&first.id).await?;
        let second = start_text_run(&f.api, id, "second").await?;
        let third = start_text_run(&f.api, id, "third").await?;

        // The active run ends as it began. The run that was queued before the change has it.
        f.move_to(id, Some(machine(&new, None))).await?;
        assert_eq!(now().await?, (Some(old.clone()), Some(5)));
        assert!(f.status(id).await?.pending);
        finish.send(()).unwrap();
        let finish = generations.next(&second.id).await?;
        assert_eq!(now().await?, (Some(new.clone()), Some(5)));

        // A new revision arrives the same way.
        f.save(profile(6)).await?;
        assert_eq!(now().await?, (Some(new.clone()), Some(5)));
        finish.send(()).unwrap();
        let finish = generations.next(&third.id).await?;
        assert_eq!(now().await?, (Some(new.clone()), Some(6)));
        finish.send(()).unwrap();
        for run in [&first, &second, &third] {
            let run = wait_for_terminal_run(&f.api, id, &run.id).await?;
            assert_eq!(run.status, api::RunStatus::Completed);
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_a_revision_that_does_not_fit_is_refused_once_and_the_session_continues()
-> anyhow::Result<()> {
    with_fixture(async |f| {
        let completions = support::live::chat_completions_live_model();
        let server_id = f.put_server(api::RemoteMcpExecution::Provider).await?;
        let good = f.save(document(plain())).await?;
        let id = f.session("refusing");
        f.start(&id, f.following()).await?;
        let before = f.config(&id).await?;
        let refusals = async || -> anyhow::Result<usize> {
            Ok(f.events(&id)
                .await?
                .iter()
                .filter(|event| matches!(event, SessionEventKindView::SessionConfigRefused { .. }))
                .count())
        };

        let bad = f.save(document(config_with_model(&completions))).await?;
        f.run(&id, "with a bad revision").await?;
        f.run(&id, "and once more").await?;
        let status = f.status(&id).await?;
        let refused = status.refused.as_ref().expect("the reason is shown");
        assert_eq!(refused.origin.profile_revision, Some(bad));
        assert!(refused.message.contains("fixed"), "{}", refused.message);
        assert!(status.pending, "the next run tries it again");
        assert_eq!(status.applied.unwrap().profile_revision, Some(good));
        assert_eq!(f.config(&id).await?, before);
        assert_eq!(refusals().await?, 1);

        // On another machine, this revision wouldn't fit either. A configuration chosen together
        // with the machine does, and both are one change.
        let [box_id] = f.machines().await?;
        let alone = f
            .move_to(&id, Some(machine(&box_id, None)))
            .await
            .expect_err("the revision is in the way");
        assert_eq!(alone.kind, AgentApiErrorKind::Rejected);
        let named = format!("revision {bad} of profile {}", f.profile_id);
        assert!(
            alone.message.contains(&named) && alone.message.contains("together"),
            "{}",
            alone.message
        );
        assert_eq!(f.view(&id).await?.config_revision, 1);
        let repaired = SessionConfigPutParams {
            session_id: id.to_string(),
            profile: None,
            config: Some(on_a_machine(api::EnvironmentAccess::Read)),
            environment: Some(Some(machine(&box_id, None))),
            expected_config_revision: Some(1),
        };
        let saved = f.api.put_session_config(repaired).await?.session;
        assert_eq!(saved.config_revision, 2);
        f.run(&id, "repaired").await?;
        assert_eq!(
            f.config(&id).await?.environment,
            Some(machine(&box_id, None))
        );

        // A corrected revision is taken up again.
        f.api
            .put_session_config(SessionConfigPutParams {
                session_id: id.to_string(),
                profile: Some(f.pinned()),
                config: None,
                environment: Some(None),
                expected_config_revision: Some(2),
            })
            .await
            .expect_err("the bad revision is refused at once");
        f.save(document(plain())).await?;
        f.api
            .put_session_config(SessionConfigPutParams {
                session_id: id.to_string(),
                profile: Some(f.following()),
                config: None,
                environment: Some(None),
                expected_config_revision: Some(2),
            })
            .await?;
        f.run(&id, "following again").await?;
        assert_eq!(f.config(&id).await?, before);
        f.save(document(config_with_model(&completions))).await?;
        f.run(&id, "bad once more").await?;
        assert!(f.status(&id).await?.refused.is_some());

        let mut corrected = plain();
        support::live::limit_output(&mut corrected, 3);
        let corrected = f.save(document(corrected)).await?;
        f.run(&id, "with the corrected one").await?;
        let status = f.status(&id).await?;
        assert!(status.refused.is_none(), "{status:?}");
        assert_eq!(status.applied.unwrap().profile_revision, Some(corrected));

        // Whoever changes the session itself is told at once, and nothing is saved.
        let another_provider = f
            .put(&id, None, Some(config_with_model(&completions)))
            .await
            .expect_err("the provider is fixed");
        let missing_workspace = f
            .put(
                &id,
                None,
                Some(AgentConfig {
                    workspaces: Some(api::Workspaces {
                        attached: vec![api::WorkspaceAttachment {
                            path: "/notes".to_owned(),
                            workspace_id: format!("missing-{}", f.unique),
                            access: api::WorkspaceAccess::Read,
                        }],
                        instructions: false,
                        skills: false,
                    }),
                    ..plain()
                }),
            )
            .await
            .expect_err("the workspace does not exist");
        assert_eq!(another_provider.kind, AgentApiErrorKind::InvalidRequest);
        assert!(
            matches!(
                missing_workspace.kind,
                AgentApiErrorKind::InvalidRequest | AgentApiErrorKind::NotFound
            ),
            "{missing_workspace:?}"
        );
        assert_eq!(f.view(&id).await?.config_revision, 3);

        // What only shows when the tools are prepared stops no run either.
        let other = f.session("tools");
        let profile = |servers: Vec<String>| {
            document(AgentConfig {
                mcp_servers: servers,
                ..config_with_model(&completions)
            })
        };
        let good = f.save(profile(Vec::new())).await?;
        f.start(&other, f.following()).await?;
        f.save(profile(vec![server_id.clone()])).await?;
        f.run(&other, "with a server that its model can't use")
            .await?;
        let status = f.status(&other).await?;
        assert_eq!(status.applied.unwrap().profile_revision, Some(good));
        let message = status.refused.expect("the reason is shown").message;
        assert!(message.contains("provider-executed MCP tool"), "{message}");
        let refused = f
            .put(&other, None, Some(profile(vec![server_id]).config))
            .await
            .expect_err("the same is refused at once");
        assert_eq!(refused.kind, AgentApiErrorKind::InvalidRequest);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_a_refused_revision_is_used_once_nothing_is_in_its_way() -> anyhow::Result<()>
{
    with_fixture(async |f| {
        f.save(document(plain())).await?;
        let id = f.session("waiting");
        f.start(&id, f.following()).await?;
        let reviewer = ProfileId::new(format!("reviewer-{}", f.unique));
        let delegating = f
            .save(document(AgentConfig {
                subagents: Some(api::Subagents {
                    agents: vec![reviewer.clone()],
                    max_depth: None,
                    max_concurrent: None,
                    run_timeout_ms: None,
                }),
                ..plain()
            }))
            .await?;
        for text in ["without the reviewer", "and once more"] {
            f.run(&id, text).await?;
            let status = f.status(&id).await?;
            let refused = status.refused.expect("the reviewer is missing").message;
            assert!(refused.contains(reviewer.as_str()), "{refused}");
        }

        // Nobody touches the session or its profile.
        f.api
            .put_profile(api::ProfilePutParams {
                profile: api::AgentProfileInput {
                    profile_id: reviewer,
                    display_name: None,
                    description: None,
                    document: document(plain()),
                },
                expected_revision: None,
            })
            .await?;
        f.run(&id, "with the reviewer").await?;
        let status = f.status(&id).await?;
        assert!(status.refused.is_none() && !status.pending, "{status:?}");
        assert_eq!(status.applied.unwrap().profile_revision, Some(delegating));
        let refusals = f.events(&id).await?;
        let refusals = refusals
            .iter()
            .filter(|event| matches!(event, SessionEventKindView::SessionConfigRefused { .. }));
        assert_eq!(refusals.count(), 1);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_a_run_is_not_refused_for_a_config_that_it_will_not_use() -> anyhow::Result<()>
{
    with_fixture(async |f| {
        let old = openai_live_model().model;
        let new = "gpt-6.1-terra";
        let small = || {
            let mut config = plain();
            config.model.as_mut().unwrap().options.input_limit_tokens = Some(1_000);
            config
        };
        f.save(document(small())).await?;
        let id = f.session("judged");
        f.start(&id, f.following()).await?;
        // The deployment has given up the model since.
        let gateway = f.gateway_with(&format!(
            "version: 1\nproviders:\n  openai:\n    deny: [\"{old}\"]\n"
        ));
        let long = "word ".repeat(2_000);
        let refused = async |text: &str| {
            let run = start_text_run(&gateway, &id, text).await;
            let error = run.expect_err("nothing newer is there");
            error.downcast::<api::AgentApiError>().unwrap().kind
        };
        assert_eq!(refused("hello").await, AgentApiErrorKind::ModelNotAllowed);
        let run = start_text_run(&f.api, &id, &long).await;
        assert!(run.is_err(), "the text is too long for this model");

        let mut corrected = plain();
        corrected.model.as_mut().unwrap().model = new.to_owned();
        f.save(document(corrected)).await?;
        // Whoever names the model gains nothing from another configuration.
        let named = gateway
            .start_run(api::RunStartParams {
                session_id: id.to_string(),
                source: api::RunStartSource::Input {
                    items: vec![api::InputItem::Text {
                        text: "hello".to_owned(),
                        origin: None,
                        provenance_ref: None,
                    }],
                },
                submission_id: None,
                config: Some(api::RunStartConfig {
                    model: plain().model.map(|model| model.route()),
                    ..Default::default()
                }),
                notify_on_terminal: None,
            })
            .await;
        assert_eq!(named.unwrap_err().kind, AgentApiErrorKind::ModelNotAllowed);
        let run = start_text_run(&gateway, &id, &long).await?;
        let run = wait_for_terminal_run(&gateway, &id, &run.id).await?;
        assert_eq!(run.status, api::RunStatus::Completed);
        assert_eq!(f.config(&id).await?.model.model, new);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_a_run_is_steered_and_cancelled_while_it_is_prepared() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    gated::with_gated_model(async |client, queue, id, generations| {
        let f = Fixture::new(client, queue).await?;
        let server_id = f.put_server(api::RemoteMcpExecution::Provider).await?;
        f.save(document(AgentConfig {
            mcp_servers: vec![server_id],
            ..plain()
        }))
        .await?;
        f.start(id, f.following()).await?;

        // The preparation waits for this table.
        let mut hold = f.store.pool().begin().await?;
        sqlx::query("LOCK TABLE mcp_servers IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *hold)
            .await?;
        let first = start_text_run(&f.api, id, "first").await?;
        support::live::wait_until(
            "the run to start",
            std::time::Duration::from_secs(20),
            async || {
                Ok(support::live::read_run(&f.api, id, &first.id)
                    .await?
                    .is_some_and(|run| run.status == api::RunStatus::Running))
            },
        )
        .await?;

        let image = f.store.put_bytes(b"not read here".to_vec()).await?;
        let text_only = f.gateway_with(&format!(
            "version: 1\nproviders:\n  openai:\n    models:\n      \"{}\": {{ input: [text] }}\n",
            openai_live_model().model
        ));
        let steered = text_only
            .steer_run(api::RunSteerParams {
                session_id: id.to_string(),
                run_id: first.id.clone(),
                items: vec![api::InputItem::Media {
                    blob_ref: image.to_string(),
                    mime: "image/png".to_owned(),
                    kind: api::MediaKind::Image,
                    name: None,
                    origin: None,
                }],
                submission_id: None,
                queued_run_id: None,
                enqueue_if_finished: false,
            })
            .await;
        assert_eq!(
            steered.unwrap_err().kind,
            AgentApiErrorKind::InputTypeUnsupported
        );

        f.api
            .cancel_run(api::RunCancelParams {
                session_id: id.to_string(),
                run_id: first.id.clone(),
            })
            .await?;
        let cancelled = wait_for_terminal_run(&f.api, id, &first.id).await?;
        assert_eq!(cancelled.status, api::RunStatus::Cancelled);
        hold.rollback().await?;

        let second = start_text_run(&f.api, id, "second").await?;
        let (request, finish) = generations.next_request(&second.id).await?;
        let mut asked = Vec::new();
        for entry in &request.request.context.entries {
            if matches!(entry.source, harness::ContextEntrySource::RunInput { .. }) {
                asked.push(f.store.read_text(&entry.content.content_ref).await?);
            }
        }
        assert_eq!(asked, ["first", "second"]);
        finish.send(()).unwrap();
        wait_for_terminal_run(&f.api, id, &second.id).await?;
        Ok(())
    })
    .await
}
