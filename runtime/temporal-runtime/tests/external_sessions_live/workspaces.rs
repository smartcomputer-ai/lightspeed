//! An installed agent works in the folders of the workspaces that are connected to its
//! machine.
use super::*;

use std::collections::BTreeMap;

use harness::storage::BlobStore as _;
use temporal_runtime::{DeploymentStores, UniverseRuntime, environments::run_workspace_syncs};
use temporal_workflow::{TemporalConnectionConfig, connect_temporal};
use temporalio_sdk::workflow_replayer::{WorkflowReplayer, WorkflowReplayerOptions};
use vfs::VfsWorkspaceStore as _;

const SETTLE: Duration = Duration::from_secs(30);
/// Longer than somebody who is gone keeps others from syncing.
const LEASE: Duration = Duration::from_secs(20);

/// The part of the environment gateway that syncs. Dropping it stops it.
struct Syncs(tokio::task::JoinHandle<()>);

impl Drop for Syncs {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn create_workspace(ctx: &TrialContext) -> anyhow::Result<String> {
    let workspace_id = format!("library-{}", uuid::Uuid::new_v4().simple());
    ctx.api
        .create_vfs_workspace(api::VfsWorkspaceCreateParams {
            workspace_id: Some(workspace_id.clone()),
            snapshot_ref: None,
            display_name: None,
        })
        .await?;
    Ok(workspace_id)
}

async fn connect(ctx: &TrialContext, workspace_id: &str, path: &str) -> anyhow::Result<()> {
    ctx.api
        .put_environment_workspaces(api::EnvironmentWorkspacePutParams {
            environment_id: ctx.environment.clone(),
            workspaces: BTreeMap::from([(
                workspace_id.to_owned(),
                api::EnvironmentWorkspaceInput {
                    access: api::EnvironmentWorkspaceAccess::Edit,
                    path: Some(path.to_owned()),
                    description: None,
                    patterns: Vec::new(),
                    limits: None,
                    metadata: BTreeMap::new(),
                },
            )]),
            create_only: true,
            force: false,
        })
        .await?;
    Ok(())
}

async fn remove_workspace(ctx: &TrialContext, workspace_id: String) -> anyhow::Result<()> {
    ctx.api
        .delete_environment_workspace(api::EnvironmentWorkspaceDeleteParams {
            environment_id: ctx.environment.clone(),
            workspace_id: workspace_id.clone(),
            force: true,
        })
        .await?;
    ctx.api
        .delete_vfs_workspace(api::VfsWorkspaceDeleteParams { workspace_id })
        .await?;
    Ok(())
}

struct Library<'a> {
    ctx: &'a TrialContext,
    store: Arc<store_pg::PgStore>,
    workspace_id: String,
}

impl Library<'_> {
    /// A workspace with `guide.md`, connected as the folder `library`.
    async fn connect(ctx: &TrialContext) -> anyhow::Result<(Library<'_>, Syncs)> {
        let library = Library {
            ctx,
            store: pg_store_from_env().await?,
            workspace_id: create_workspace(ctx).await?,
        };
        library.write("/guide.md", "first").await?;
        let syncs = library.start_syncs().await?;
        connect(ctx, &library.workspace_id, "library").await?;
        wait_until("the folder to be complete", SETTLE, async || {
            Ok(ctx.work.join("library/guide.md").exists())
        })
        .await?;
        Ok((library, syncs))
    }

    async fn start_syncs(&self) -> anyhow::Result<Syncs> {
        let universes = UniverseRuntime::new(
            connect_temporal(&TemporalConnectionConfig::from_env()?).await?,
            "nobody".to_owned(),
            None,
            DeploymentStores::from_env().await?,
        )?
        .with_environment_gateway(self.ctx.gateway.clone());
        Ok(Syncs(tokio::spawn(run_workspace_syncs(Arc::new(
            universes,
        )))))
    }

    /// A person writes a file.
    async fn write(&self, path: &str, content: &str) -> anyhow::Result<()> {
        let blob_ref = self.store.put_bytes(content.as_bytes().to_vec()).await?;
        self.ctx
            .api
            .update_vfs_workspace_files(api::VfsWorkspaceFilesUpdateParams {
                workspace_id: self.workspace_id.clone(),
                changes: vec![api::VfsWorkspaceFileChange::Put {
                    path: path.to_owned(),
                    blob_ref: blob_ref.to_string(),
                    executable: None,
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
            .read_workspace(&vfs::VfsWorkspaceId::new(&self.workspace_id))
            .await?;
        let path = vfs::VfsPath::parse(path)?;
        match vfs::lookup_tree_path(self.store.as_ref(), &head.head_snapshot_ref, &path).await {
            Ok(vfs::TreeEntry::File(file)) => Ok(Some(self.store.read_text(&file.blob_ref).await?)),
            Ok(vfs::TreeEntry::Directory) | Err(vfs::VfsError::NotFound { .. }) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn run(&self, prompt: &str) -> anyhow::Result<api::RunView> {
        let run = start_text_run(&self.ctx.api, &self.ctx.id, prompt).await?;
        let budget = Duration::from_secs(60);
        wait_for_terminal_run_with_timeout(&self.ctx.api, &self.ctx.id, &run.id, budget).await
    }

    async fn remove(self) -> anyhow::Result<()> {
        remove_workspace(self.ctx, self.workspace_id).await
    }
}

fn folder_peer() -> Vec<String> {
    vec![
        "python3".into(),
        "-u".into(),
        "-c".into(),
        include_str!("../fixtures/external_acp_folder.py").into(),
    ]
}

/// The recorded history of the session still fits its workflow.
async fn replay(ctx: &TrialContext) -> anyhow::Result<()> {
    let id = temporal_workflow::compose_workflow_id(live_universe_id()?, &ctx.id);
    let handle = ctx
        .client
        .get_workflow_handle::<temporal_workflow::ExternalSessionWorkflow>(id);
    WorkflowReplayer::new(
        WorkflowReplayerOptions::new()
            .register_workflow::<temporal_workflow::ExternalSessionWorkflow>()?
            .build(),
    )?
    .replay_workflow(handle.fetch_history(Default::default()))
    .await?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal, object storage and python3 for the scripted ACP agent"]
async fn what_an_installed_agent_wrote_is_in_the_workspace_when_its_run_ends() -> anyhow::Result<()>
{
    trial(folder_peer(), Trial::Normal, async |ctx| {
        let (library, _syncs) = Library::connect(ctx).await?;
        for (prompt, status) in [
            ("write one.md", api::RunStatus::Completed),
            ("fail two.md", api::RunStatus::Failed),
            ("write three.md", api::RunStatus::Completed),
        ] {
            let run = library.run(prompt).await?;
            ensure!(run.status == status, "{run:?}");
            let (content, name) = prompt.split_once(' ').unwrap();
            let seen = library.read(&format!("/{name}")).await?;
            ensure!(seen.as_deref() == Some(content), "{prompt}: {seen:?}");
        }
        let run = start_text_run(&ctx.api, &ctx.id, "hold four.md").await?;
        wait_until("the agent to write", SETTLE, async || {
            Ok(ctx.work.join("holding").exists())
        })
        .await?;
        ctx.api
            .cancel_run(api::RunCancelParams {
                session_id: ctx.id.to_string(),
                run_id: run.id.clone(),
            })
            .await?;
        let run = wait_for_terminal_run(&ctx.api, &ctx.id, &run.id).await?;
        ensure!(run.status == api::RunStatus::Cancelled, "{run:?}");
        ensure!(library.read("/four.md").await?.as_deref() == Some("hold"));
        replay(ctx).await?;
        library.remove().await
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal, object storage and python3 for the scripted ACP agent"]
async fn a_turn_of_a_running_agent_starts_with_the_latest_files() -> anyhow::Result<()> {
    trial(folder_peer(), Trial::Normal, async |ctx| {
        let (library, syncs) = Library::connect(ctx).await?;
        let first = library.run("read guide.md").await?;
        ensure!(first.output_text.as_deref() == Some("first"), "{first:?}");

        // A person changes the file, and it takes a moment until it is on the machine:
        // nobody syncs at first. A lease that nobody renews has to end before that.
        drop(syncs);
        tokio::time::sleep(LEASE).await;
        library.write("/guide.md", "second").await?;
        let (second, syncs) = tokio::join!(library.run("read guide.md"), async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            library.start_syncs().await
        });
        let second = second?;
        ensure!(
            second.output_text.as_deref() == Some("second"),
            "{second:?}"
        );

        // Nobody syncs any more, and the agent works with what it has.
        drop(syncs?);
        library.write("/guide.md", "third").await?;
        let third = library.run("read guide.md").await?;
        ensure!(third.status == api::RunStatus::Completed, "{third:?}");
        ensure!(third.output_text.as_deref() == Some("second"), "{third:?}");
        ensure!(
            ctx.daemon.idle_report().await.running_server_count == 1,
            "the agent goes on"
        );
        replay(ctx).await?;
        library.remove().await
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local Postgres, Temporal, object storage and python3 for the scripted ACP agent"]
async fn a_folder_that_was_never_complete_fails_the_run_and_not_the_agent() -> anyhow::Result<()> {
    trial(folder_peer(), Trial::Normal, async |ctx| {
        let (library, _syncs) = Library::connect(ctx).await?;
        let first = library.run("read guide.md").await?;
        ensure!(first.output_text.as_deref() == Some("first"), "{first:?}");
        let running = async || ctx.daemon.idle_report().await.running_server_count;
        ensure!(running().await == 1);

        fs::create_dir(ctx.work.join("occupied"))?;
        fs::write(ctx.work.join("occupied/own.md"), "own")?;
        let other = create_workspace(ctx).await?;
        connect(ctx, &other, "occupied").await?;
        let held = library.run("read guide.md").await?;
        ensure!(held.status == api::RunStatus::Failed, "{held:?}");
        let failure = format!("{:?}", held.failure);
        ensure!(failure.contains("the turn did not start"), "{failure}");
        ensure!(running().await == 1, "the agent keeps its conversation");

        remove_workspace(ctx, other).await?;
        let next = library.run("read guide.md").await?;
        ensure!(next.output_text.as_deref() == Some("first"), "{next:?}");
        ensure!(running().await == 1);
        replay(ctx).await?;
        library.remove().await
    })
    .await
}
