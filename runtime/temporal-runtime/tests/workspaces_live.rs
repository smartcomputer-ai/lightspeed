//! Workspaces that are folders on machines: registered daemons, the workers of a
//! runtime, and processes that sync, each of which can be killed. Only the model is
//! scripted.
//!
//! ```bash
//! source scripts/dev/env.sh
//! cargo test -p temporal-runtime --test workspaces_live -- --ignored --test-threads=1
//! ```
#![cfg(unix)]

#[path = "support/scripted.rs"]
mod scripted;
mod support;

use std::{
    collections::BTreeMap,
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use api::{
    AgentApiService, DeploymentApiService as _, EnvironmentWorkspaceAccess as Access,
    EnvironmentWorkspaceSyncStatus as Status, VfsWorkspaceFileChange as Change,
    VfsWorkspaceRevisionKind as Kind,
};
use harness::{SessionId, storage::BlobStore as _};
use scripted::{
    Killable, Machine, SETTLE, Say, Script, Shown, WorkersSetup, call, registered_machine,
    start_workers,
};
use serde_json::json;
use support::live::{
    LIVE_TEST_LOCK, bounded_live_test, local_request_context_for, openai_live_model,
    remove_universe_rows, require_storage_live_env, seed_agent_default, start_text_run,
    wait_for_terminal_run_with_timeout, wait_until,
};
use temporal_runtime::{
    DeploymentStores, GatewayAuthMode, UniverseRuntime,
    environments::{gateway::EnvironmentGatewayClientConfig, run_workspace_syncs},
    gateway::{
        DEFAULT_MAX_REQUEST_BODY_BYTES, GatewayAgentApi, GatewayDeploymentApi, GatewayRoutes,
        GatewayState, gateway_router, request_context::with_request_context,
    },
};
use temporal_workflow::{AgentSessionWorkflow, TemporalConnectionConfig, connect_temporal};
use temporalio_client::Client;
use temporalio_sdk::workflow_replayer::{WorkflowReplayer, WorkflowReplayerOptions};
use uuid::Uuid;
use vfs::VfsWorkspaceStore as _;

const BUDGET: Duration = Duration::from_secs(240);
const RUN_BUDGET: Duration = Duration::from_secs(90);
const WORKSPACE: &str = "library";

/// A process of the environment-gateway role, as far as it syncs folders.
fn start_syncs(gateway: EnvironmentGatewayClientConfig) -> anyhow::Result<Killable> {
    Killable::spawn("the syncs", move || async move {
        let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
        let universes = UniverseRuntime::new(
            client,
            "nobody".to_owned(),
            None,
            DeploymentStores::from_env().await?,
        )?
        .with_environment_gateway(gateway);
        run_workspace_syncs(Arc::new(universes)).await;
        Ok(())
    })
}

/// A workspace, machines, and a session on each machine.
struct Stack {
    api: Arc<GatewayAgentApi>,
    client: Client,
    runtime: Arc<UniverseRuntime>,
    store: Arc<store_pg::PgStore>,
    universe: Uuid,
    script: Arc<Script>,
    machines: Vec<Machine>,
    gateway: EnvironmentGatewayClientConfig,
    syncs: Mutex<Vec<Killable>>,
    workers: Mutex<Option<Killable>>,
}

impl Stack {
    fn session(&self, machine: usize) -> SessionId {
        SessionId::new(format!("session_{machine}_{}", self.universe.simple()))
    }

    async fn start_session(&self, machine: usize) -> anyhow::Result<()> {
        self.api
            .start_session(api::SessionStartParams {
                session_id: Some(self.session(machine).to_string()),
                config: Some(serde_json::from_value(
                    json!({"environmentUse": {"access": "exec"}}),
                )?),
                environment: Some(serde_json::from_value(
                    json!({"environmentId": self.machines[machine].environment_id}),
                )?),
                ..Default::default()
            })
            .await?;
        Ok(())
    }

    async fn start_run(&self, machine: usize) -> anyhow::Result<String> {
        Ok(start_text_run(&self.api, &self.session(machine), "go on")
            .await?
            .id)
    }

    async fn completed(&self, machine: usize, run_id: &str) -> anyhow::Result<()> {
        let run = wait_for_terminal_run_with_timeout(
            &self.api,
            &self.session(machine),
            run_id,
            RUN_BUDGET,
        )
        .await?;
        anyhow::ensure!(run.status == api::RunStatus::Completed, "{run:#?}");
        Ok(())
    }

    /// One run with one command, and what the model was shown of it.
    async fn command(&self, machine: usize, command: &str) -> anyhow::Result<String> {
        self.tool(machine, "exec_command", json!({"cmd": command}))
            .await
    }

    async fn tool(
        &self,
        machine: usize,
        tool: &'static str,
        arguments: serde_json::Value,
    ) -> anyhow::Result<String> {
        let (result, _) = self
            .tool_in(&self.session(machine), tool, arguments)
            .await?;
        Ok(result)
    }

    /// The result of one call, and everything that the model saw before it.
    async fn tool_in(
        &self,
        session: &SessionId,
        tool: &'static str,
        arguments: serde_json::Value,
    ) -> anyhow::Result<(String, Shown)> {
        let seen = Arc::new(Mutex::new((String::new(), None)));
        let (before, after) = (seen.clone(), seen.clone());
        self.script
            .then(move |shown| {
                before.lock().unwrap().1 = Some(shown.clone());
                call(tool, arguments)
            })
            .then(move |shown| {
                after.lock().unwrap().0 = shown.last_result().to_owned();
                Say::Answer("done")
            });
        let run = start_text_run(&self.api, session, "go on").await?;
        let run =
            wait_for_terminal_run_with_timeout(&self.api, session, &run.id, RUN_BUDGET).await?;
        anyhow::ensure!(run.status == api::RunStatus::Completed, "{run:#?}");
        let (result, shown) = std::mem::take(&mut *seen.lock().unwrap());
        Ok((result, shown.expect("the first model call")))
    }

    /// Connect the workspace as the folder `library` on a machine.
    async fn connect(&self, machine: usize, access: Access) -> anyhow::Result<()> {
        self.put(machine, access, false).await?;
        wait_until("the folder to be complete", SETTLE, async || {
            Ok(self
                .connection(machine)
                .await?
                .is_some_and(|connection| connection.sync.status == Status::UpToDate))
        })
        .await
    }

    async fn put(
        &self,
        machine: usize,
        access: Access,
        force: bool,
    ) -> Result<api::EnvironmentWorkspaceView, api::AgentApiError> {
        let mut written = self
            .api
            .put_environment_workspaces(api::EnvironmentWorkspacePutParams {
                environment_id: self.machines[machine].environment_id.clone(),
                workspaces: BTreeMap::from([(
                    WORKSPACE.to_owned(),
                    api::EnvironmentWorkspaceInput {
                        access,
                        path: None,
                        description: Some("What we have learned".to_owned()),
                        patterns: Vec::new(),
                        limits: None,
                        metadata: BTreeMap::new(),
                    },
                )]),
                create_only: false,
                force,
            })
            .await?;
        Ok(written.workspaces.remove(0))
    }

    async fn connection(
        &self,
        machine: usize,
    ) -> anyhow::Result<Option<api::EnvironmentWorkspaceView>> {
        Ok(self
            .api
            .list_environment_workspaces(api::EnvironmentWorkspaceListParams {
                environment_id: self.machines[machine].environment_id.clone(),
            })
            .await?
            .workspaces
            .into_iter()
            .next())
    }

    async fn disconnect(&self, machine: usize, force: bool) -> Result<(), api::AgentApiError> {
        self.api
            .delete_environment_workspace(api::EnvironmentWorkspaceDeleteParams {
                environment_id: self.machines[machine].environment_id.clone(),
                workspace_id: WORKSPACE.to_owned(),
                force,
            })
            .await
            .map(drop)
    }

    /// A person writes a file.
    async fn write(&self, path: &str, content: &str) -> anyhow::Result<()> {
        self.write_as(path, content, None).await
    }

    async fn write_as(
        &self,
        path: &str,
        content: &str,
        executable: Option<bool>,
    ) -> anyhow::Result<()> {
        let blob_ref = self.store.put_bytes(content.as_bytes().to_vec()).await?;
        self.api
            .update_vfs_workspace_files(api::VfsWorkspaceFilesUpdateParams {
                workspace_id: WORKSPACE.to_owned(),
                changes: vec![Change::Put {
                    path: path.to_owned(),
                    blob_ref: blob_ref.to_string(),
                    executable,
                    media_type: None,
                    expected: None,
                }],
                expected_revision: None,
            })
            .await?;
        Ok(())
    }

    /// What a person sees.
    async fn read(&self, path: &str) -> anyhow::Result<Option<String>> {
        let head = self
            .store
            .read_workspace(&vfs::VfsWorkspaceId::new(WORKSPACE))
            .await?;
        let entry = vfs::lookup_tree_path(
            self.store.as_ref(),
            &head.head_snapshot_ref,
            &vfs::VfsPath::parse(path)?,
        )
        .await;
        Ok(match entry {
            Ok(vfs::TreeEntry::File(file)) => Some(self.store.read_text(&file.blob_ref).await?),
            Ok(vfs::TreeEntry::Directory) | Err(vfs::VfsError::NotFound { .. }) => None,
            Err(error) => return Err(error.into()),
        })
    }

    async fn wait_for_content(&self, path: &str, content: &str) -> anyhow::Result<()> {
        wait_until(&format!("{path} in the workspace"), SETTLE, async || {
            Ok(self.read(path).await?.as_deref() == Some(content))
        })
        .await
    }

    async fn revisions(&self) -> anyhow::Result<Vec<api::VfsWorkspaceRevisionView>> {
        Ok(self
            .api
            .list_vfs_workspace_revisions(api::VfsWorkspaceRevisionListParams {
                workspace_id: WORKSPACE.to_owned(),
                before: None,
                limit: Some(200),
            })
            .await?
            .revisions)
    }

    async fn restore(&self, revision: u64) -> anyhow::Result<()> {
        self.api
            .restore_vfs_workspace_revision(api::VfsWorkspaceRevisionRestoreParams {
                workspace_id: WORKSPACE.to_owned(),
                revision,
                expected_revision: None,
            })
            .await?;
        Ok(())
    }

    /// The versions that did not count and were kept, after restoring each of them.
    async fn kept_versions(&self, path: &str) -> anyhow::Result<Vec<String>> {
        let head = self.revisions().await?[0].revision;
        let mut versions = Vec::new();
        for revision in self.revisions().await? {
            if revision.kind == Kind::KeptVersion {
                self.restore(revision.revision).await?;
                versions.extend(self.read(path).await?);
            }
        }
        self.restore(head).await?;
        Ok(versions)
    }

    fn kill_syncs(&self) {
        self.syncs.lock().unwrap().clear();
    }

    fn start_syncs(&self) -> anyhow::Result<()> {
        let syncs = start_syncs(self.gateway.clone())?;
        self.syncs.lock().unwrap().push(syncs);
        Ok(())
    }
}

fn folder(machine: &Machine) -> PathBuf {
    machine.root.join(WORKSPACE)
}

fn on_machine(machine: &Machine, path: &str) -> Option<String> {
    std::fs::read_to_string(folder(machine).join(path)).ok()
}

fn change_on_machine(machine: &Machine, path: &str, content: &str) {
    let path = folder(machine).join(path);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("create the folder");
    std::fs::write(path, content).expect("write on the machine");
}

async fn wait_for_file(machine: &Machine, path: &str, content: &str) -> anyhow::Result<()> {
    wait_until(&format!("{path} on the machine"), SETTLE, async || {
        Ok(on_machine(machine, path).as_deref() == Some(content))
    })
    .await
}

/// Run `check` against a universe with a workspace and `machines` machines.
async fn scenario<F, Fut>(machines: usize, check: F) -> anyhow::Result<()>
where
    F: FnOnce(Arc<Stack>) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let universe = Uuid::new_v4();
    let queue = format!("workspaces-live-{}", universe.simple());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let base_url = format!("http://{address}");
    let runtime = Arc::new(UniverseRuntime::new(
        client.clone(),
        queue.clone(),
        Some(base_url.clone()),
        DeploymentStores::from_env().await?,
    )?);
    with_request_context(
        local_request_context_for(api::AccessScope::Deployment).await?,
        GatewayDeploymentApi::new(runtime.clone()).create_universe(
            api::DeploymentUniverseCreateParams {
                vaults: Vec::new(),
                handle: None,
                universe_id: universe.to_string(),
                metadata: Default::default(),
                protected: false,
                expires_at_ms: None,
            },
        ),
    )
    .await?;
    let gateway = EnvironmentGatewayClientConfig::new(
        &base_url,
        runtime.environment_gateway().deployment_token(),
    );
    let gateway_state = Arc::new(GatewayState::multi(
        GatewayAuthMode::Single {
            universe_id: universe,
        },
        runtime.clone(),
        base_url,
    ));
    let gateway_task = tokio::spawn(async move {
        axum::serve(
            listener,
            gateway_router(
                gateway_state,
                DEFAULT_MAX_REQUEST_BODY_BYTES,
                GatewayRoutes::ALL,
            ),
        )
        .await
    });

    let directory = tempfile::tempdir()?;
    let store = runtime.state_for(universe).await?.store.clone();
    let caller = local_request_context_for(api::AccessScope::Universe {
        universe_id: universe,
    })
    .await?;
    let result = with_request_context(
        caller,
        bounded_live_test(
            "workspaces_live",
            BUDGET,
            Box::pin(async {
                seed_agent_default(&store, &openai_live_model()).await?;
                let api = Arc::new(
                    GatewayAgentApi::builder(client.clone(), store.clone())
                        .with_task_queue(queue.clone())
                        .with_code_task_queue(format!("{queue}-code"))
                        .with_environment_gateway(gateway.clone())
                        .build(),
                );
                api.create_vfs_workspace(api::VfsWorkspaceCreateParams {
                    workspace_id: Some(WORKSPACE.to_owned()),
                    snapshot_ref: None,
                    display_name: Some("library".to_owned()),
                })
                .await?;
                let mut connected = Vec::new();
                for index in 0..machines {
                    let connect_url = format!(
                        "ws://{address}{}",
                        environment_protocol::routes::CONNECT_PATH
                    );
                    let directory = directory.path().join(format!("machine-{index}"));
                    connected.push(registered_machine(&api, &directory, connect_url).await?);
                }
                let script = Arc::new(Script::default());
                let workers = start_workers(WorkersSetup {
                    universe,
                    queue: queue.clone(),
                    code_queue: format!("{queue}-code"),
                    gateway: gateway.clone(),
                    script: script.clone(),
                    stop: Arc::default(),
                })
                .await?;
                let stack = Arc::new(Stack {
                    api,
                    client: client.clone(),
                    runtime: runtime.clone(),
                    store: store.clone(),
                    universe,
                    script,
                    machines: connected,
                    gateway,
                    syncs: Mutex::default(),
                    workers: Mutex::new(Some(workers)),
                });
                stack.start_syncs()?;
                stack.write("/guide.md", "first").await?;
                for machine in 0..machines {
                    stack.start_session(machine).await?;
                }
                let result = check(stack.clone()).await;
                for machine in 0..machines {
                    let _ = stack
                        .api
                        .close_session(api::SessionCloseParams {
                            session_id: stack.session(machine).to_string(),
                            force: true,
                        })
                        .await;
                }
                stack.kill_syncs();
                for machine in &stack.machines {
                    machine.crash();
                }
                drop(stack.workers.lock().unwrap().take());
                match (stack.script.finish(), result) {
                    (Err(script), Err(error)) => Err(error.context(script)),
                    (script, result) => script.and(result),
                }
            }),
        ),
    )
    .await;
    gateway_task.abort();
    runtime.evict(universe).await;
    remove_universe_rows(&store, universe).await?;
    result
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_person_sees_a_change_of_the_agent_while_its_run_continues() -> anyhow::Result<()> {
    scenario(1, |stack| async move {
        stack.connect(0, Access::Edit).await?;
        stack
            .script
            .then(|_| {
                call(
                    "exec_command",
                    json!({"cmd": "echo learned > library/new.md"}),
                )
            })
            .then(|_| call("exec_command", json!({"cmd": "sleep 6"})))
            .then(|_| Say::Answer("done"));
        let run = stack.start_run(0).await?;
        wait_until("the agent to write", SETTLE, async || {
            Ok(on_machine(&stack.machines[0], "new.md").is_some())
        })
        .await?;
        let written = Instant::now();
        stack.wait_for_content("/new.md", "learned\n").await?;
        let seen = written.elapsed();
        eprintln!("MEASURED from the machine to the workspace: {seen:?}");
        anyhow::ensure!(seen < Duration::from_secs(2), "it took {seen:?}");
        let view = support::live::read_run(&stack.api, &stack.session(0), &run).await?;
        let view = view.expect("the run");
        anyhow::ensure!(view.status != api::RunStatus::Completed, "the run goes on");
        stack.completed(0, &run).await
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn the_next_command_sees_what_a_person_changed() -> anyhow::Result<()> {
    scenario(1, |stack| async move {
        stack.connect(0, Access::Edit).await?;
        for round in 0..3 {
            let content = format!("round {round}");
            stack.write("/guide.md", &content).await?;
            let shown = stack.command(0, "cat library/guide.md").await?;
            anyhow::ensure!(shown.contains(&content), "{shown}");
        }
        // Without a command, too.
        let written = Instant::now();
        stack.write("/guide.md", "on its own").await?;
        wait_for_file(&stack.machines[0], "guide.md", "on its own").await?;
        eprintln!(
            "MEASURED from the workspace to the machine: {:?}",
            written.elapsed()
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_skill_runs_its_script_from_the_folder_and_the_agent_knows_the_folder()
-> anyhow::Result<()> {
    scenario(1, |stack| async move {
        stack
            .write("/skills/greet/SKILL.md", "Run greet.sh with a name.")
            .await?;
        stack
            .write_as(
                "/skills/greet/greet.sh",
                "#!/bin/sh\necho \"hello $1\"\n",
                Some(true),
            )
            .await?;
        stack.connect(0, Access::Read).await?;
        let told = Arc::new(Mutex::new(None::<Shown>));
        let seen = told.clone();
        stack
            .script
            .then(move |shown| {
                *seen.lock().unwrap() = Some(shown.clone());
                call(
                    "exec_command",
                    json!({"cmd": "cat library/skills/greet/SKILL.md; library/skills/greet/greet.sh Ada"}),
                )
            })
            .then(|shown| {
                let result = shown.last_result();
                assert!(result.contains("Run greet.sh"), "{result}");
                assert!(result.contains("hello Ada"), "{result}");
                Say::Answer("done")
            });
        let run = stack.start_run(0).await?;
        stack.completed(0, &run).await?;
        let told = told.lock().unwrap().take().expect("the first model call");
        let folder = folder(&stack.machines[0]);
        anyhow::ensure!(
            told.mentions(&format!(
                "\"{}\" (read-only): \"What we have learned",
                folder.display()
            )) == 1,
            "{told:#?}"
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn the_agent_can_look_up_what_stays_on_the_machine() -> anyhow::Result<()> {
    scenario(1, |stack| async move {
        stack.connect(0, Access::Edit).await?;
        stack
            .command(
                0,
                "cd library && echo '{}' > package.json && for i in 1 2 3; do mkdir -p node_modules/p$i && echo code > node_modules/p$i/index.js; done",
            )
            .await?;
        // The run has ended, so its changes are there.
        anyhow::ensure!(stack.read("/package.json").await?.as_deref() == Some("{}\n"));
        anyhow::ensure!(stack.read("/node_modules/p1/index.js").await?.is_none());
        let shown = stack.command(0, "true").await?;
        anyhow::ensure!(!shown.contains("environment_read"), "{shown}");
        let left = stack.connection(0).await?.expect("connected").sync.left_behind;
        anyhow::ensure!(left.len() == 1 && left[0].path == "node_modules", "{left:?}");

        // Something that is probably work.
        let machine = &stack.machines[0];
        std::fs::File::create(folder(machine).join("raw.bin"))?.set_len(2 << 30)?;
        wait_until("the file to be left behind", SETTLE, async || {
            let left = stack.connection(0).await?.expect("connected").sync.left_behind;
            Ok(left.iter().any(|entry| entry.path == "raw.bin"))
        })
        .await?;
        let shown = stack.command(0, "true").await?;
        eprintln!("SHOWN after a command:\n{shown}");
        anyhow::ensure!(shown.matches("environment_read says").count() == 1, "{shown}");
        let shown = stack.command(0, "true").await?;
        anyhow::ensure!(!shown.contains("environment_read"), "told twice: {shown}");

        let shown = stack
            .tool(0, "environment_read", json!({"path": "library/raw.bin"}))
            .await?;
        eprintln!("SHOWN by environment_read:\n{shown}");
        let read: serde_json::Value = serde_json::from_str(&shown)?;
        let known = &read["connected_folders"][0];
        anyhow::ensure!(known["state"] == "up to date", "{read:#}");
        let unsaved = known["only_on_this_machine"].as_array().expect("a list");
        for (entry, (name, reason)) in unsaved.iter().zip([
            ("raw.bin", "too large"),
            ("node_modules", "generated by a program"),
        ]) {
            let path = folder(machine).join(name);
            anyhow::ensure!(entry["path"] == path.display().to_string(), "{read:#}");
            anyhow::ensure!(entry["reason"] == reason, "{read:#}");
        }
        let answer = read["path"]["answer"].as_str().expect("an answer");
        anyhow::ensure!(answer.contains("too large"), "{answer}");

        let shown = stack
            .tool(0, "environment_read", json!({"path": "/somewhere/else"}))
            .await?;
        let read: serde_json::Value = serde_json::from_str(&shown)?;
        eprintln!("SHOWN for an ordinary folder:\n{:#}", read["path"]);
        anyhow::ensure!(read["path"]["connected_folder"].is_null(), "{read:#}");
        let answer = read["path"]["answer"].as_str().expect("an answer");
        anyhow::ensure!(answer.contains("only on this machine"), "{answer}");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn if_both_change_a_file_the_persons_version_counts_and_the_agents_is_kept()
-> anyhow::Result<()> {
    scenario(1, |stack| async move {
        stack.connect(0, Access::Edit).await?;
        stack.command(0, "true").await?;
        // Nobody syncs while both write.
        stack.kill_syncs();
        change_on_machine(&stack.machines[0], "guide.md", "the agent's");
        stack.write("/guide.md", "the person's").await?;
        stack.start_syncs()?;
        // The lease of the process that was killed has to run out first.
        wait_for_file(&stack.machines[0], "guide.md", "the person's").await?;
        let shown = stack.command(0, "cat library/guide.md").await?;
        anyhow::ensure!(shown.contains("the person's"), "{shown}");
        anyhow::ensure!(shown.contains("guide.md\" was replaced"), "{shown}");
        eprintln!("SHOWN after a conflict:\n{shown}");
        // The agent opens its own version again.
        let revision = shown
            .split_once("read the file with revision ")
            .and_then(|(_, rest)| rest.split_once('.'))
            .expect("the revision")
            .0
            .parse::<u64>()?;
        let arguments = json!({"path": "library/guide.md", "revision": revision});
        let shown = stack.tool(0, "read_file", arguments).await?;
        eprintln!("SHOWN by read_file:\n{shown}");
        anyhow::ensure!(shown.contains("the agent's"), "{shown}");
        let read = stack.tool(0, "environment_read", json!({})).await?;
        let read: serde_json::Value = serde_json::from_str(&read)?;
        let replaced = &read["connected_folders"][0]["replaced"];
        eprintln!("SHOWN as replaced:\n{replaced:#}");
        anyhow::ensure!(replaced[0]["revision"] == revision, "{read:#}");
        anyhow::ensure!(stack.read("/guide.md").await?.as_deref() == Some("the person's"));
        let kept = stack.kept_versions("/guide.md").await?;
        anyhow::ensure!(kept == ["the agent's"], "{kept:?}");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn an_empty_disk_is_filled_again_and_deletes_nothing() -> anyhow::Result<()> {
    scenario(1, |stack| async move {
        for index in 0..20 {
            stack
                .write(&format!("/notes/{index}.md"), &format!("note {index}"))
                .await?;
        }
        stack.connect(0, Access::Edit).await?;
        let machine = &stack.machines[0];
        machine.crash();
        std::fs::remove_dir_all(folder(machine))?;
        // Of its state, the machine only has who it is.
        for entry in std::fs::read_dir(&machine.state_dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains("key") {
                continue;
            }
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            } else {
                std::fs::remove_file(entry.path())?;
            }
        }
        machine.start()?;
        let shown = stack
            .command(0, "cat library/notes/*.md | wc -l; cat library/notes/7.md")
            .await?;
        anyhow::ensure!(shown.contains("note 7"), "{shown}");
        for index in 0..20 {
            let expected = format!("note {index}");
            anyhow::ensure!(
                stack.read(&format!("/notes/{index}.md")).await?.as_deref() == Some(&*expected)
            );
            anyhow::ensure!(on_machine(machine, &format!("notes/{index}.md")) == Some(expected));
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_wrong_rm_is_undone_in_one_step_on_the_machine_as_well() -> anyhow::Result<()> {
    scenario(1, |stack| async move {
        for name in ["a", "b", "c"] {
            stack.write(&format!("/deep/{name}.md"), name).await?;
        }
        stack.connect(0, Access::Edit).await?;
        let before = stack.revisions().await?[0].revision;
        stack.command(0, "rm -rf library/*").await?;
        anyhow::ensure!(stack.read("/deep/a.md").await?.is_none());
        stack.restore(before).await?;
        let shown = stack
            .command(0, "cat library/deep/*.md library/guide.md")
            .await?;
        anyhow::ensure!(shown.contains("abcfirst"), "{shown}");
        // The waits at the ends of both runs are found again in a replay.
        let id = temporal_workflow::compose_workflow_id(stack.universe, &stack.session(0));
        let handle = stack.client.get_workflow_handle::<AgentSessionWorkflow>(id);
        WorkflowReplayer::new(
            WorkflowReplayerOptions::new()
                .register_workflow::<AgentSessionWorkflow>()?
                .build(),
        )?
        .replay_workflow(handle.fetch_history(Default::default()))
        .await?;
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn agents_on_two_machines_improve_one_library() -> anyhow::Result<()> {
    scenario(2, |stack| async move {
        stack.connect(0, Access::Edit).await?;
        stack.connect(1, Access::Edit).await?;
        for machine in 0..2 {
            stack
                .command(
                    machine,
                    &format!("echo from {machine} > library/skill-{machine}.md"),
                )
                .await?;
        }
        for machine in &stack.machines {
            for from in 0..2 {
                wait_for_file(
                    machine,
                    &format!("skill-{from}.md"),
                    &format!("from {from}\n"),
                )
                .await?;
            }
        }

        let on = stack
            .api
            .list_vfs_workspace_environments(api::VfsWorkspaceEnvironmentListParams {
                workspace_id: WORKSPACE.to_owned(),
            })
            .await?
            .connections;
        let mut expected: Vec<_> = stack
            .machines
            .iter()
            .map(|machine| machine.environment_id.clone())
            .collect();
        expected.sort();
        let listed: Vec<_> = on
            .into_iter()
            .map(|connection| connection.environment_id)
            .collect();
        anyhow::ensure!(listed == expected, "{listed:?}");

        // Now both change the same file before they hear of each other.
        stack.kill_syncs();
        for (index, machine) in stack.machines.iter().enumerate() {
            change_on_machine(machine, "guide.md", &format!("version {index}"));
        }
        stack.start_syncs()?;
        wait_until("both to have the same version", SETTLE, async || {
            let versions: Vec<_> = stack
                .machines
                .iter()
                .map(|machine| on_machine(machine, "guide.md"))
                .collect();
            let workspace = stack.read("/guide.md").await?;
            Ok(workspace.as_deref() != Some("first")
                && versions.iter().all(|version| *version == workspace))
        })
        .await?;
        let winner = stack.read("/guide.md").await?.expect("a version");
        let kept = stack.kept_versions("/guide.md").await?;
        anyhow::ensure!(
            kept.len() == 1 && kept[0] != winner,
            "{winner} and {kept:?}"
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_read_only_folder_never_changes_the_workspace() -> anyhow::Result<()> {
    scenario(1, |stack| async move {
        stack.connect(0, Access::Read).await?;
        stack
            .command(
                0,
                "echo mine > library/guide.md; echo scratch > library/own.md",
            )
            .await?;
        let shown = stack
            .command(0, "cat library/guide.md library/own.md")
            .await?;
        anyhow::ensure!(shown.contains("first"), "{shown}");
        anyhow::ensure!(shown.contains("scratch"), "its own files stay: {shown}");
        anyhow::ensure!(shown.contains("is read-only"), "{shown}");
        anyhow::ensure!(stack.read("/guide.md").await?.as_deref() == Some("first"));
        anyhow::ensure!(stack.read("/own.md").await?.is_none());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn killed_daemons_and_syncs_damage_nothing() -> anyhow::Result<()> {
    scenario(1, |stack| async move {
        stack.connect(0, Access::Edit).await?;
        // A second process takes over whenever the first one is killed.
        stack.start_syncs()?;
        let large = "0123456789abcdef".repeat(64 * 1024);
        for round in 0..4u64 {
            for file in 0..30 {
                stack
                    .write(
                        &format!("/person/{round}-{file}.md"),
                        &format!("{round} {file}"),
                    )
                    .await?;
                change_on_machine(
                    &stack.machines[0],
                    &format!("agent/{round}-{file}.md"),
                    &format!("{file} {round}"),
                );
            }
            change_on_machine(
                &stack.machines[0],
                &format!("agent/{round}-large"),
                &format!("{round}{large}"),
            );
            tokio::time::sleep(Duration::from_millis(400 + round * 370)).await;
            if round % 2 == 0 {
                stack.machines[0].crash();
                stack.machines[0].start()?;
            } else {
                let killed = stack.syncs.lock().unwrap().remove(0);
                drop(killed);
                stack.start_syncs()?;
            }
        }
        wait_until("both sides to have everything", 3 * SETTLE, async || {
            for round in 0..4 {
                for file in 0..30 {
                    if on_machine(&stack.machines[0], &format!("person/{round}-{file}.md"))
                        != Some(format!("{round} {file}"))
                        || stack.read(&format!("/agent/{round}-{file}.md")).await?
                            != Some(format!("{file} {round}"))
                    {
                        return Ok(false);
                    }
                }
                if stack.read(&format!("/agent/{round}-large")).await?
                    != Some(format!("{round}{large}"))
                {
                    return Ok(false);
                }
            }
            Ok(true)
        })
        .await?;
        let kept = stack
            .revisions()
            .await?
            .iter()
            .filter(|revision| revision.kind == Kind::KeptVersion)
            .count();
        anyhow::ensure!(kept == 0, "no two changed the same file");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn after_a_long_absence_the_first_command_sees_the_latest_versions() -> anyhow::Result<()> {
    scenario(1, |stack| async move {
        for file in 0..10 {
            stack.write(&format!("/{file}.md"), "old").await?;
        }
        stack.connect(0, Access::Edit).await?;
        stack.machines[0].crash();
        for change in 0..40 {
            stack
                .write(
                    &format!("/{}.md", change % 10),
                    &format!("version {change}"),
                )
                .await?;
        }
        let head = stack.revisions().await?[0].revision;
        stack.machines[0].start()?;
        let shown = stack
            .command(
                0,
                "for i in 0 1 2 3 4 5 6 7 8 9; do cat library/$i.md; echo; done",
            )
            .await?;
        for file in 0..10 {
            anyhow::ensure!(shown.contains(&format!("version {}", 30 + file)), "{shown}");
        }
        anyhow::ensure!(
            !shown.contains("old") && !shown.contains("was replaced"),
            "{shown}"
        );
        anyhow::ensure!(
            stack.revisions().await?[0].revision == head,
            "nothing old reached the workspace"
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_change_that_comes_in_late_does_not_replace_newer_work() -> anyhow::Result<()> {
    scenario(1, |stack| async move {
        stack.connect(0, Access::Edit).await?;
        stack.command(0, "true").await?;
        stack.machines[0].crash();
        change_on_machine(
            &stack.machines[0],
            "guide.md",
            "written without a connection",
        );
        stack.write("/guide.md", "written meanwhile").await?;
        stack.machines[0].start()?;
        let shown = stack.command(0, "cat library/guide.md").await?;
        anyhow::ensure!(shown.contains("written meanwhile"), "{shown}");
        anyhow::ensure!(shown.contains("read the file with revision"), "{shown}");
        let kept = stack.kept_versions("/guide.md").await?;
        anyhow::ensure!(kept == ["written without a connection"], "{kept:?}");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_machine_that_was_disconnected_while_it_was_away_changes_nothing() -> anyhow::Result<()> {
    scenario(1, |stack| async move {
        stack.connect(0, Access::Edit).await?;
        let refused = stack
            .api
            .delete_vfs_workspace(api::VfsWorkspaceDeleteParams {
                workspace_id: WORKSPACE.to_owned(),
            })
            .await
            .expect_err("a connected workspace cannot be deleted");
        anyhow::ensure!(
            refused.message.contains(&stack.machines[0].environment_id),
            "{refused:?}"
        );
        stack.machines[0].crash();
        let refused = stack
            .disconnect(0, false)
            .await
            .expect_err("nothing can be synced a last time");
        anyhow::ensure!(refused.message.contains("stays connected"), "{refused:?}");
        stack.disconnect(0, true).await?;
        change_on_machine(
            &stack.machines[0],
            "guide.md",
            "from a machine that was sent away",
        );
        stack.machines[0].start()?;
        let shown = stack
            .command(0, "cat library/guide.md; echo more > library/more.md")
            .await?;
        anyhow::ensure!(shown.contains("sent away"), "an ordinary folder: {shown}");
        tokio::time::sleep(Duration::from_secs(3)).await;
        anyhow::ensure!(stack.read("/guide.md").await?.as_deref() == Some("first"));
        anyhow::ensure!(stack.read("/more.md").await?.is_none());
        stack
            .api
            .delete_vfs_workspace(api::VfsWorkspaceDeleteParams {
                workspace_id: WORKSPACE.to_owned(),
            })
            .await?;
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_machine_that_became_read_only_while_it_was_away_changes_nothing() -> anyhow::Result<()> {
    scenario(1, |stack| async move {
        stack.connect(0, Access::Edit).await?;
        stack.command(0, "true").await?;
        stack.machines[0].crash();
        change_on_machine(&stack.machines[0], "guide.md", "changed while away");
        change_on_machine(&stack.machines[0], "own.md", "new while away");
        let refused = stack
            .put(0, Access::Read, false)
            .await
            .expect_err("nothing can be synced a last time");
        anyhow::ensure!(refused.kind == api::AgentApiErrorKind::Rejected);
        let switched = stack.put(0, Access::Read, true).await?;
        anyhow::ensure!(switched.access == Access::Read && switched.awaits_earlier_changes);

        stack.machines[0].start()?;
        let shown = stack
            .command(0, "cat library/guide.md; cat library/own.md")
            .await?;
        anyhow::ensure!(shown.contains("first"), "{shown}");
        anyhow::ensure!(shown.contains("new while away"), "{shown}");
        anyhow::ensure!(shown.contains("read the file with revision"), "{shown}");
        let connection = stack.connection(0).await?.expect("a connection");
        anyhow::ensure!(!connection.awaits_earlier_changes);
        anyhow::ensure!(stack.read("/guide.md").await?.as_deref() == Some("first"));
        anyhow::ensure!(stack.read("/own.md").await?.is_none());
        let kept = stack.kept_versions("/guide.md").await?;
        anyhow::ensure!(kept == ["changed while away"], "{kept:?}");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_command_without_a_session_uses_the_latest_state_and_leaves_its_results()
-> anyhow::Result<()> {
    scenario(1, |stack| async move {
        stack.connect(0, Access::Edit).await?;
        for version in ["first version", "second version"] {
            stack
                .write("/check.sh", &format!("echo {version} > library/result.md"))
                .await?;
            let started = Instant::now();
            let command = stack
                .api
                .start_environment_command(serde_json::from_value(json!({
                    "environmentId": stack.machines[0].environment_id,
                    "commandId": version.replace(' ', "-"),
                    "argv": ["/bin/sh", "library/check.sh"],
                    "waitMs": 20_000,
                }))?)
                .await?
                .command;
            eprintln!(
                "MEASURED a command in a connected folder: {:?}",
                started.elapsed()
            );
            anyhow::ensure!(
                command.status == api::EnvironmentCommandStatusView::Exited,
                "{command:?}"
            );
            anyhow::ensure!(command.workspace_notices.is_empty(), "{command:?}");
            // Whoever has read that it ended finds its result.
            let result = stack.read("/result.md").await?;
            anyhow::ensure!(result == Some(format!("{version}\n")), "{result:?}");
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn another_process_goes_on_when_the_one_that_syncs_is_killed() -> anyhow::Result<()> {
    scenario(1, |stack| async move {
        stack.connect(0, Access::Edit).await?;
        stack.start_syncs()?;
        drop(stack.syncs.lock().unwrap().remove(0));
        let killed = Instant::now();
        change_on_machine(&stack.machines[0], "after.md", "after");
        stack.wait_for_content("/after.md", "after").await?;
        eprintln!(
            "MEASURED until another process has taken over: {:?}",
            killed.elapsed()
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn a_universe_is_deleted_completely_while_a_sync_is_running() -> anyhow::Result<()> {
    scenario(1, |stack| async move {
        stack.connect(0, Access::Edit).await?;
        // Enough to be under way for a while, and it never comes to rest.
        for file in 0..2_000 {
            change_on_machine(
                &stack.machines[0],
                &format!("many/{}/{file}.md", file % 40),
                &format!("{file} ").repeat(2_000),
            );
        }
        wait_until("the sync to be under way", SETTLE, async || {
            // The state says so only after two seconds, and a fast machine is done by then.
            Ok(sqlx::query_scalar(
                "SELECT epoch > synced_state FROM environment_workspaces WHERE universe_id = $1",
            )
            .bind(stack.universe)
            .fetch_one(stack.store.pool())
            .await?)
        })
        .await?;
        let operator = local_request_context_for(api::AccessScope::Deployment).await?;
        with_request_context(
            operator.clone(),
            GatewayDeploymentApi::new(stack.runtime.clone()).delete_universe(
                api::DeploymentUniverseDeleteParams {
                    universe: stack.universe.to_string(),
                },
            ),
        )
        .await?;
        let mut round = 0;
        wait_until("the universe to be gone", 3 * SETTLE, async || {
            round += 1;
            change_on_machine(&stack.machines[0], "guide.md", &format!("round {round}"));
            stack.runtime.delete_universes_once().await?;
            let read = with_request_context(
                operator.clone(),
                GatewayDeploymentApi::new(stack.runtime.clone()).read_universe(
                    api::DeploymentUniverseReadParams {
                        universe: stack.universe.to_string(),
                    },
                ),
            )
            .await;
            match read {
                Ok(_) => Ok(false),
                Err(error) if error.kind == api::AgentApiErrorKind::Gone => Ok(true),
                Err(error) => Err(error.into()),
            }
        })
        .await?;
        // Whatever the sync was about to write must not come back.
        change_on_machine(&stack.machines[0], "guide.md", "after the end");
        tokio::time::sleep(Duration::from_secs(5)).await;
        for table in [
            "environment_workspaces",
            "environment_sync_leases",
            "environment_workspace_notices",
            "environment_workspace_listeners",
            "vfs_workspaces",
            "vfs_workspace_revisions",
            "cas_blobs",
        ] {
            let rows: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {table} WHERE universe_id = $1"
            )))
            .bind(stack.universe)
            .fetch_one(stack.store.pool())
            .await?;
            anyhow::ensure!(rows == 0, "{rows} rows are left in {table}");
        }
        anyhow::ensure!(
            stack
                .syncs
                .lock()
                .unwrap()
                .iter()
                .all(|syncs| !syncs.has_ended()),
            "the process goes on with other machines"
        );
        anyhow::ensure!(
            on_machine(&stack.machines[0], "many/0/0.md").is_some(),
            "the files stay on the machine"
        );
        Ok(())
    })
    .await
}

/// What connected workspaces cost, printed with `--nocapture`.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn commands_and_runs_take_about_as_long_with_a_connected_workspace() -> anyhow::Result<()> {
    scenario(2, |stack| async move {
        let measure = async |machine: usize, what: &str, command: &'static str| -> anyhow::Result<Duration> {
            const COMMANDS: usize = 30;
            let calls = Arc::new(Mutex::new(Vec::new()));
            for _ in 0..COMMANDS {
                let calls = calls.clone();
                stack.script.then(move |_| {
                    calls.lock().unwrap().push(Instant::now());
                    call("exec_command", json!({"cmd": command}))
                });
            }
            let last = calls.clone();
            stack.script.then(move |_| {
                last.lock().unwrap().push(Instant::now());
                Say::Answer("done")
            });
            let run = stack.start_run(machine).await?;
            stack.completed(machine, &run).await?;
            let ended = Instant::now();
            let calls = calls.lock().unwrap().clone();
            let mut steps: Vec<_> = calls
                .windows(2)
                .map(|pair| pair[1] - pair[0])
                .collect();
            steps.sort();
            let median = steps[steps.len() / 2];
            eprintln!(
                "MEASURED {what}: a command in {median:?} (fastest {:?}, slowest {:?}), end of the run after {:?}",
                steps[0],
                steps[steps.len() - 1],
                ended - calls[calls.len() - 1],
            );
            Ok(median)
        };
        // Two sessions with the same history, one of them with a connected workspace.
        stack.connect(1, Access::Edit).await?;
        for machine in 0..2 {
            measure(machine, "to warm up", "true").await?;
        }
        let mut medians = [Duration::MAX; 2];
        for _ in 0..3 {
            for (machine, what) in ["without a connected workspace", "with one"]
                .into_iter()
                .enumerate()
            {
                let median = measure(machine, what, "true").await?;
                medians[machine] = medians[machine].min(median);
            }
        }
        measure(1, "commands that change a file", "date > library/now.md").await?;
        let [without, with] = medians;
        anyhow::ensure!(
            with < without + Duration::from_millis(15),
            "{without:?} without, {with:?} with"
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Temporal, PostgreSQL and object storage; run serially"]
async fn sessions_of_a_profile_work_in_their_directories_and_move_with_it() -> anyhow::Result<()> {
    scenario(2, |stack| async move {
        stack
            .write("/.agents/prompts/rules.md", "Rules of the library.")
            .await?;
        stack
            .write(
                "/.agents/skills/ledger/SKILL.md",
                "---\nname: ledger\ndescription: Keep the ledger.\n---\nAdd it up.",
            )
            .await?;
        stack.connect(0, Access::Read).await?;
        for (index, machine) in stack.machines.iter().enumerate() {
            for directory in ["one", "two"] {
                let prompts = machine.root.join(directory).join(".agents/prompts");
                std::fs::create_dir_all(&prompts)?;
                let place = format!("{directory} on machine {index}");
                std::fs::write(prompts.join("own.md"), format!("Instructions of {place}."))?;
                std::fs::write(
                    machine.root.join(directory).join("where.txt"),
                    format!("files of {place}"),
                )?;
            }
        }
        let profile_id = api::ProfileId::new("coder");
        let save = async |machine: usize| {
            stack
                .api
                .put_profile(api::ProfilePutParams {
                    profile: api::AgentProfileInput {
                        profile_id: profile_id.clone(),
                        display_name: None,
                        description: None,
                        document: serde_json::from_value(json!({
                            "environment": {
                                "environmentId": stack.machines[machine].environment_id
                            },
                            "environmentUse": {
                                "access": "exec", "instructions": true, "skills": true
                            },
                        }))?,
                    },
                    expected_revision: None,
                })
                .await?;
            anyhow::Ok(())
        };
        save(0).await?;
        let session = |directory: &str| {
            SessionId::new(format!("session_{directory}_{}", stack.universe.simple()))
        };
        for directory in ["one", "two"] {
            stack
                .api
                .start_session(api::SessionStartParams {
                    session_id: Some(session(directory).to_string()),
                    profile: Some(api::SessionProfile {
                        profile_id: profile_id.clone(),
                        revision: None,
                        follow: true,
                    }),
                    environment: Some(serde_json::from_value(json!({"directory": directory}))?),
                    ..Default::default()
                })
                .await?;
        }
        let look = async |directory: &str| {
            let look = json!({"cmd": "cat where.txt"});
            stack
                .tool_in(&session(directory), "exec_command", look)
                .await
        };
        for (directory, other) in [("one", "two"), ("two", "one")] {
            let (result, shown) = look(directory).await?;
            let files = format!("files of {directory} on machine 0");
            anyhow::ensure!(result.contains(&files), "{result}");
            for (text, count) in [
                (format!("Instructions of {directory} on machine 0."), 1),
                (format!("Instructions of {other}"), 0),
                ("Rules of the library.".to_owned(), 1),
                ("Keep the ledger.".to_owned(), 1),
                ("has moved here".to_owned(), 0),
            ] {
                anyhow::ensure!(shown.mentions(&text) == count, "{text}: {shown:#?}");
            }
        }

        // The profile names another machine, and the sessions take their directory along.
        save(1).await?;
        for round in 0..2 {
            let (result, shown) = look("one").await?;
            anyhow::ensure!(result.contains("files of one on machine 1"), "{result}");
            for (text, count) in [
                ("has moved here", 1),
                ("Instructions of one on machine 1.", 1),
                ("Instructions of one on machine 0.", 0),
                ("Rules of the library.", 0),
            ] {
                anyhow::ensure!(
                    shown.mentions(text) == count,
                    "round {round}, {text}: {shown:#?}"
                );
            }
        }

        // Nothing falls back to another directory.
        stack
            .api
            .put_session_environment(api::SessionEnvironmentPutParams {
                session_id: session("two").to_string(),
                environment: Some(serde_json::from_value(json!({"directory": "gone"}))?),
                expected_config_revision: None,
            })
            .await?;
        let gone = stack.machines[1].root.join("gone");
        for (tool, arguments) in [
            ("exec_command", json!({"cmd": "touch ../it-ran"})),
            ("read_file", json!({"path": "where.txt"})),
        ] {
            let (result, _) = stack.tool_in(&session("two"), tool, arguments).await?;
            anyhow::ensure!(
                result.contains(&gone.display().to_string()) && result.contains("does not exist"),
                "{tool}: {result}"
            );
        }
        anyhow::ensure!(!stack.machines[1].root.join("it-ran").exists());
        for directory in ["one", "two"] {
            stack
                .api
                .close_session(api::SessionCloseParams {
                    session_id: session(directory).to_string(),
                    force: true,
                })
                .await?;
        }
        Ok(())
    })
    .await
}
