use harness::{ContextEntryKey, ContextEntryKind, CoreAgentCommand};
use temporal_workflow::{
    RuntimeProjectionRefreshActivityRequest, RuntimeProjectionRefreshActivityResult,
};
use temporalio_sdk::activities::ActivityError;
use tools::agents::{
    SubagentCatalogAgent, SubagentCatalogSnapshot, prepare_subagent_catalog_publication,
};
use tools::catalog::{
    SKILL_CATALOG_CONTEXT_KEY, SUBAGENT_CATALOG_CONTEXT_KEY, VFS_CATALOG_CONTEXT_KEY,
    clear_catalog_command,
};
use tools::environment::attachments::{EnvironmentCatalogRecord, EnvironmentCatalogSnapshot};
use tools::{
    environment::projection::{
        prepare_vfs_catalog_publication, vfs_catalog_from_workspace_attachments,
    },
    prompts::{
        PromptAssemblyLimits, prepare_prompt_instructions_publication_with_warnings,
        resolve_attached_vfs_prompt_roots, workspace_prompt_root_specs,
    },
    skills::{
        prepare_skill_catalog_publication_with_warnings, resolve_attached_vfs_skill_roots,
        workspace_skill_root_specs,
    },
};

use super::{common::activity_error, state::RuntimeProjectionActivityDeps};
use crate::environments::sources::ObservationError;

use super::{common::session_store_failure, state::ActivityState};
use harness::storage::SessionStoreError;

/// Both engines compare the published bytes before writing another blob.
pub(super) async fn changed_identity(
    state: &ActivityState,
    session_id: &harness::SessionId,
    previous: Option<&harness::BlobRef>,
) -> Result<Option<String>, ActivityError> {
    let record = state
        .storage()
        .sessions
        .load_session(session_id)
        .await
        .map_err(session_store_failure)?
        .ok_or_else(|| {
            session_store_failure(SessionStoreError::SessionNotFound {
                session_id: session_id.clone(),
            })
        })?;
    // Use the gateway's root-aware lookup even for a delegated session.
    let access = match &state.preparation_store {
        Some(store) => store_pg::PgAccessStore::new(store.pool().clone())
            .session_access(store.config().universe_id, session_id.as_str())
            .await
            .map_err(activity_error)?,
        None => None,
    };
    let handles = if let Some(store) = &state.preparation_store {
        let mut ids = vec![session_id.to_string()];
        if let Some(origin) = &record.origin {
            ids.push(origin.parent_session_id.to_string());
        }
        store
            .resource_handles(store_pg::HandleKind::Session, &ids)
            .await
            .map_err(activity_error)?
    } else {
        Default::default()
    };
    let text = crate::session_identity::render_with_handles(
        &handles,
        &record,
        access.as_ref().map(|a| &a.audience),
    );
    Ok((previous != Some(&harness::BlobRef::from_bytes(text.as_bytes()))).then_some(text))
}

pub(super) async fn session_identity(
    state: &ActivityState,
    session_id: &harness::SessionId,
    current: Option<&harness::ContextEntryInput>,
) -> Result<Option<CoreAgentCommand>, ActivityError> {
    let previous = current.map(|entry| &entry.content.content_ref);
    let Some(text) = changed_identity(state, session_id, previous).await? else {
        return Ok(None);
    };
    // Identity is already a complete projection. Don't persist raw session metadata
    // or caller attribution as a separate provenance snapshot.
    let snapshot = harness::BlobRef::from_bytes(text.as_bytes());
    let entry = tools::catalog::catalog_context_input(
        state.storage().blobs.as_ref(),
        "Session identity",
        text,
        snapshot,
    )
    .await
    .map_err(activity_error)?;
    Ok(tools::catalog::catalog_publication_command(
        current,
        harness::SESSION_IDENTITY_CONTEXT_KEY,
        entry,
    ))
}

pub(super) async fn refresh_context(
    deps: Option<&RuntimeProjectionActivityDeps>,
    request: RuntimeProjectionRefreshActivityRequest,
) -> Result<RuntimeProjectionRefreshActivityResult, ActivityError> {
    let Some(deps) = deps else {
        return Ok(RuntimeProjectionRefreshActivityResult {
            commands: Vec::new(),
        });
    };

    let config = &request.config;
    let machine = config.machine();
    let workspaces = config.workspaces.as_ref();
    let attachments = vfs::resolve_workspace_attachments(
        deps.blobs.clone(),
        deps.workspace_store.clone(),
        workspaces.map_or(&[], |workspaces| workspaces.attached.as_slice()),
    )
    .await
    .map_err(activity_error)?;
    let current_vfs = request
        .active_catalogs
        .get(&ContextEntryKey::new(VFS_CATALOG_CONTEXT_KEY));
    let current_skills = request
        .active_catalogs
        .get(&ContextEntryKey::new(SKILL_CATALOG_CONTEXT_KEY));
    let current_subagents = request
        .active_catalogs
        .get(&ContextEntryKey::new(SUBAGENT_CATALOG_CONTEXT_KEY));
    let current_environments = request.active_catalogs.get(&ContextEntryKey::new(
        tools::catalog::ENVIRONMENT_CATALOG_CONTEXT_KEY,
    ));
    let agents = config.agents.as_ref();
    let mut commands = Vec::new();
    let former = tools::environment::attachments::published_environment_catalog(
        deps.blobs.as_ref(),
        current_environments,
    )
    .await
    .map_err(activity_error)?;
    let environment_handles =
        if let (Some(store), Some((environment, _))) = (&deps.handles, machine) {
            let mut ids = vec![environment.environment_id.clone()];
            if let Some(previous) = &former {
                if previous.environment.environment_id != environment.environment_id {
                    ids.push(previous.environment.environment_id.clone());
                } else if let Some(old) = &previous.moved_from {
                    ids.push(old.environment_id.clone());
                }
            }
            store
                .resource_handles(store_pg::HandleKind::Environment, &ids)
                .await
                .map_err(activity_error)?
        } else {
            Default::default()
        };
    let mut discovery = crate::environments::sources::Discovery::new(
        deps.environment_resolver.as_ref(),
        deps.environment_gateway.as_ref(),
        deps.environment_workspaces.as_deref(),
        machine,
        agents.is_some_and(|agents| !agents.installed.is_none()),
    );
    discovery.environment_handle = machine
        .and_then(|(env, _)| environment_handles.get(&env.environment_id))
        .cloned();
    let environment_sources = discovery
        .refresh(
            deps.blobs.as_ref(),
            &request.session_id,
            request.active_catalogs.get(&ContextEntryKey::new(
                tools::skills::environment::ENVIRONMENT_SKILL_CATALOG_CONTEXT_KEY,
            )),
        )
        .await
        .map_err(activity_error)?;
    if let Some(command) = environment_sources.skill_command {
        commands.push(command);
    }

    if workspaces.is_some() {
        let catalog =
            vfs_catalog_from_workspace_attachments(&attachments).map_err(activity_error)?;
        if let Some(command) =
            prepare_vfs_catalog_publication(deps.blobs.as_ref(), current_vfs, catalog)
                .await
                .map_err(activity_error)?
                .command
        {
            commands.push(command);
        }
    } else if current_vfs.is_some() {
        commands.push(CoreAgentCommand::RemoveContext {
            expected_revision: None,
            key: ContextEntryKey::new(VFS_CATALOG_CONTEXT_KEY),
        });
    }

    // Sub-agent catalog: follows the grant, refreshed like the
    // skill catalog so profile description edits land at the next run.
    let is_child = request
        .session_id
        .as_str()
        .starts_with(temporal_workflow::SUBAGENT_SESSION_ID_PREFIX);
    let snapshot = if agents.is_some() || is_child {
        let mut environment_agents = match (machine, environment_sources.agent_ids) {
            (None, _) => Vec::new(),
            (Some(_), Ok(agents)) => agents,
            (Some(_), Err(ObservationError::Invalid(_))) => Vec::new(),
            // A machine that is away keeps the agents that it had.
            (Some((machine, _)), Err(ObservationError::Unavailable(_)))
                if former.as_ref().is_some_and(|former| {
                    former.environment.environment_id == machine.environment_id
                }) =>
            {
                published_environment_agents(deps.blobs.as_ref(), current_subagents)
                    .await
                    .map_err(activity_error)?
            }
            (Some(_), Err(ObservationError::Unavailable(_))) => Vec::new(),
        };
        environment_agents
            .retain(|name| agents.is_some_and(|agents| agents.installed.contains(name)));
        subagent_catalog_snapshot(
            deps.profiles.as_deref(),
            deps.sessions.as_ref(),
            &request.session_id,
            agents,
            environment_agents,
        )
        .await
        .map_err(activity_error)?
    } else {
        None
    };
    let command = match snapshot {
        Some(mut snapshot) => {
            if let Some(agents) = agents
                && config
                    .universe
                    .as_ref()
                    .is_some_and(|u| !u.environments.is_none())
            {
                snapshot.installed_elsewhere = agents.installed.clone();
                if let harness::Selection::Listed(names) = &mut snapshot.installed_elsewhere {
                    names.sort();
                }
            }
            if let Some(store) = &deps.handles {
                let mut fields = crate::model_handles::Fields::default();
                for entry in &mut snapshot.sessions {
                    fields.agent(entry);
                }
                fields.present(store).await.map_err(activity_error)?;
            }
            prepare_subagent_catalog_publication(deps.blobs.as_ref(), current_subagents, &snapshot)
                .await
                .map_err(activity_error)?
        }
        None => clear_catalog_command(current_subagents, SUBAGENT_CATALOG_CONTEXT_KEY),
    };
    if let Some(command) = command {
        commands.push(command);
    }

    // Environment catalog: the session's machine with the access there, joined with its
    // registry name, variables and folders. It never connects to or wakes a machine.
    match machine {
        Some((environment, granted)) => {
            let mut snapshot = environment_catalog_snapshot(
                deps.environment_resolver.as_ref(),
                deps.environment_variables.as_deref(),
                deps.environment_workspaces.as_deref(),
                environment,
                granted.access,
                former.as_ref(),
            )
            .await;
            snapshot.environment.handle = environment_handles
                .get(&snapshot.environment.environment_id)
                .cloned();
            if let Some(old) = &mut snapshot.moved_from {
                old.handle = environment_handles.get(&old.environment_id).cloned();
            }
            if let Some(command) =
                tools::environment::attachments::prepare_environment_catalog_publication(
                    deps.blobs.as_ref(),
                    current_environments,
                    &snapshot,
                )
                .await
                .map_err(activity_error)?
            {
                commands.push(command);
            }
        }
        None => {
            if let Some(command) = clear_catalog_command(
                current_environments,
                tools::catalog::ENVIRONMENT_CATALOG_CONTEXT_KEY,
            ) {
                commands.push(command);
            }
        }
    }

    let prompt_entries = if workspaces.is_some_and(|workspaces| workspaces.instructions) {
        let specs = workspace_prompt_root_specs(&attachments);
        let resolved = resolve_attached_vfs_prompt_roots(
            deps.blobs.clone(),
            deps.workspace_store.clone(),
            attachments.clone(),
            specs,
        )
        .await
        .map_err(activity_error)?;
        let inputs = resolved
            .existing_directory_inputs()
            .await
            .map_err(activity_error)?;
        prepare_prompt_instructions_publication_with_warnings(
            deps.blobs.as_ref(),
            deps.blob_graph.as_deref(),
            &inputs,
            PromptAssemblyLimits::default(),
            resolved.warnings().to_vec(),
        )
        .await
        .map_err(activity_error)?
        .desired
    } else {
        Default::default()
    };
    let mut active_instructions = request.active_instruction_inputs.clone();
    active_instructions.remove(&ContextEntryKey::new(
        tools::prompts::environment::ENVIRONMENT_PROMPT_CONTEXT_KEY,
    ));
    active_instructions.extend(environment_sources.prompt_entries);
    let desired_instructions =
        replace_prompt_instruction_source(active_instructions, prompt_entries, deps.blobs.as_ref())
            .await
            .map_err(activity_error)?;
    if desired_instructions != request.active_instruction_inputs {
        commands.push(CoreAgentCommand::ReplaceContextPrefix {
            expected_revision: None,
            key_prefix: ContextEntryKey::new("instructions"),
            entries: desired_instructions,
        });
    }

    if current_skills.is_some_and(|entry| entry.origin.as_deref() != Some("runtime.vfs.skills")) {
        return Ok(RuntimeProjectionRefreshActivityResult { commands });
    }
    let specs = match workspaces {
        Some(workspaces) if workspaces.skills => workspace_skill_root_specs(&attachments),
        _ => Vec::new(),
    };
    if specs.is_empty() {
        return Ok(RuntimeProjectionRefreshActivityResult {
            commands: append_optional(
                commands,
                clear_catalog_command(current_skills, SKILL_CATALOG_CONTEXT_KEY),
            ),
        });
    }

    let resolved = resolve_attached_vfs_skill_roots(
        deps.blobs.clone(),
        deps.workspace_store.clone(),
        attachments,
        specs,
    )
    .await
    .map_err(activity_error)?;
    let inputs = resolved
        .existing_directory_inputs()
        .await
        .map_err(activity_error)?;
    if inputs.is_empty() && resolved.warnings().is_empty() {
        return Ok(RuntimeProjectionRefreshActivityResult {
            commands: append_optional(
                commands,
                clear_catalog_command(current_skills, SKILL_CATALOG_CONTEXT_KEY),
            ),
        });
    }

    let publication = prepare_skill_catalog_publication_with_warnings(
        deps.blobs.as_ref(),
        deps.blob_graph.as_deref(),
        current_skills,
        &inputs,
        resolved.warnings().to_vec(),
    )
    .await
    .map_err(activity_error)?;
    if let Some(command) = publication.command {
        commands.push(command);
    }
    Ok(RuntimeProjectionRefreshActivityResult { commands })
}

async fn replace_prompt_instruction_source(
    mut active: std::collections::BTreeMap<ContextEntryKey, harness::ContextEntryInput>,
    prompts: std::collections::BTreeMap<ContextEntryKey, harness::ContextEntryInput>,
    blobs: &dyn harness::storage::BlobStore,
) -> Result<
    std::collections::BTreeMap<ContextEntryKey, harness::ContextEntryInput>,
    harness::storage::BlobStoreError,
> {
    active.retain(|key, _| {
        !(key.as_str() == tools::prompts::PROMPT_INSTRUCTIONS_CONTEXT_KEY_PREFIX
            || key.as_str().starts_with(&format!(
                "{}.",
                tools::prompts::PROMPT_INSTRUCTIONS_CONTEXT_KEY_PREFIX
            )))
    });
    active.extend(prompts);
    let default_key = ContextEntryKey::new("instructions.000.default");
    active.remove(&default_key);
    if active.is_empty() {
        let content_ref = blobs
            .put_bytes(
                temporal_workflow::default_instructions()
                    .as_bytes()
                    .to_vec(),
            )
            .await?;
        active.insert(
            default_key,
            harness::ContextEntryInput {
                kind: ContextEntryKind::Instructions,
                content: harness::ContentRef::text(content_ref),
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            },
        );
    }
    Ok(active)
}

fn append_optional(
    mut commands: Vec<CoreAgentCommand>,
    command: Option<CoreAgentCommand>,
) -> Vec<CoreAgentCommand> {
    if let Some(command) = command {
        commands.push(command);
    }
    commands
}

/// The machine with its registry name, variables and the folders of workspaces, without its
/// live status. What cannot be read right now stays as `former` had it, if that is about the
/// same machine.
pub(crate) async fn environment_catalog_snapshot(
    resolver: Option<&crate::environments::resolver::EnvironmentResolver>,
    variables: Option<&dyn environments::EnvironmentVariableStore>,
    workspaces: Option<&dyn environments::EnvironmentWorkspaceStore>,
    environment: &harness::SessionEnvironment,
    access: harness::EnvironmentAccess,
    former: Option<&EnvironmentCatalogSnapshot>,
) -> EnvironmentCatalogSnapshot {
    use crate::environments::resolver::EnvironmentResolveError;
    use environments::EnvironmentRegistryError;

    let id = environment.id();
    let known = former
        .map(|former| &former.environment)
        .filter(|known| known.environment_id == environment.environment_id);
    let name = async {
        match resolver?.read(&id).await {
            Ok(record) => Some(record.display_name),
            Err(EnvironmentResolveError::Store(EnvironmentRegistryError::NotFound { .. })) => {
                Some(None)
            }
            Err(_) => None,
        }
    };
    let listed = async {
        // Without commands nothing gets them, so nobody has to know.
        if !access.allows_exec() {
            return Some(Vec::new());
        }
        let variables = variables?.list_variables(&id).await.ok()?;
        Some(variables.iter().map(catalog_variable).collect())
    };
    let folders = async {
        let connected = workspaces?.list_connected_workspaces(&id).await.ok()?;
        Some(connected.iter().map(catalog_workspace).collect())
    };
    let (name, listed, folders) = tokio::join!(name, listed, folders);
    let record = EnvironmentCatalogRecord {
        display_name: name.unwrap_or_else(|| known?.display_name.clone()),
        variables: listed.unwrap_or_else(|| known.map_or(Vec::new(), |it| it.variables.clone())),
        workspaces: folders.unwrap_or_else(|| known.map_or(Vec::new(), |it| it.workspaces.clone())),
    };
    EnvironmentCatalogSnapshot::new(environment, access, record, former)
}

/// Where the folder of a workspace is, and what may be done there. Whether it is up to
/// date changes all the time, so the results of commands say it.
fn catalog_workspace(
    record: &environments::EnvironmentWorkspaceRecord,
) -> tools::environment::attachments::EnvironmentCatalogWorkspace {
    tools::environment::attachments::EnvironmentCatalogWorkspace {
        path: record
            .sync
            .folder_path
            .clone()
            .unwrap_or_else(|| environments::folder_path_str(&record.path).to_owned()),
        description: record.description.clone(),
        editable: record.access == environment_protocol::data::folder::FolderAccess::Edit,
    }
}

/// What the model learns about a variable: never its value, also not a plain
/// one.
fn catalog_variable(
    record: &environments::EnvironmentVariableRecord,
) -> tools::environment::attachments::EnvironmentCatalogVariable {
    tools::environment::attachments::EnvironmentCatalogVariable {
        name: record.name.clone(),
        description: record.description.clone(),
        secret: record.source.is_secret(),
        file: record.delivery == environments::EnvironmentVariableDelivery::File,
    }
}

/// The agents of the machine that the published catalog names.
async fn published_environment_agents(
    blobs: &dyn harness::storage::BlobStore,
    current: Option<&harness::ContextEntryInput>,
) -> Result<Vec<String>, harness::storage::BlobStoreError> {
    let Some(reference) = current.and_then(|entry| entry.provenance_ref.as_ref()) else {
        return Ok(Vec::new());
    };
    let bytes = blobs.read_bytes(reference).await?;
    Ok(serde_json::from_slice::<SubagentCatalogSnapshot>(&bytes)
        .ok()
        .filter(|previous| {
            previous.schema_version == tools::agents::SUBAGENT_CATALOG_SCHEMA_VERSION
        })
        .map(|previous| previous.environment_agents)
        .unwrap_or_default())
}

/// The menu names what the session can start and the agents that it works with.
pub async fn subagent_catalog_snapshot(
    profiles: Option<&dyn ::profiles::ProfileStore>,
    sessions: &dyn harness::storage::SessionStore,
    caller: &harness::SessionId,
    grant: Option<&harness::AgentsConfig>,
    environment_agents: Vec<String>,
) -> anyhow::Result<Option<SubagentCatalogSnapshot>> {
    let (related, more) = crate::worker::agent_directory::related(sessions, caller).await?;
    if grant.is_none() && related.is_empty() {
        return Ok(None);
    }
    let grant = grant.cloned().unwrap_or_default();
    let listed = grant.profiles.listed().unwrap_or_default();
    let mut agents = Vec::with_capacity(listed.len());
    for agent in listed {
        let id = api::ProfileId::try_new(agent.clone());
        let missing = id.is_err();
        let record = match (profiles, id) {
            (Some(profiles), Ok(id)) => Some(profiles.read_agent_profile(&id).await),
            _ => None,
        };
        agents.push(catalog_profile(agent.clone(), record, missing)?);
    }
    let mut catalog = SubagentCatalogSnapshot::new(agents, environment_agents, grant.limits);
    catalog.can_start = grant.can_start();
    catalog.all_profiles = grant.profiles == harness::Selection::ALL;
    catalog.own_config = grant.configure;
    catalog.configure_self = grant.configure_self;
    catalog.shared_sessions = grant.reach.is_some();
    catalog.sessions = related;
    catalog.more_sessions = more;
    Ok(Some(catalog))
}

fn catalog_profile(
    profile_id: String,
    result: Option<Result<api::AgentProfile, profiles::ProfileError>>,
    invalid_id: bool,
) -> Result<SubagentCatalogAgent, profiles::ProfileError> {
    let (record, missing) = match result {
        Some(Ok(record)) => (Some(record), false),
        Some(Err(profiles::ProfileError::NotFound { .. })) => (None, true),
        // One bad profile must not stop every session that lists it.
        Some(Err(error @ profiles::ProfileError::Unreadable { .. })) => {
            tracing::warn!(%error, "the profile of a sub-agent counts as missing");
            (None, true)
        }
        Some(Err(error)) => return Err(error),
        None => (None, invalid_id),
    };
    Ok(SubagentCatalogAgent {
        profile_id,
        display_name: record
            .as_ref()
            .and_then(|profile| profile.display_name.clone()),
        description: record.and_then(|profile| profile.description),
        missing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::storage::{BlobStore as _, InMemoryBlobStore};

    fn place(id: &str) -> harness::SessionEnvironment {
        harness::SessionEnvironment {
            environment_id: id.to_owned(),
            directory: None,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_catalog_tracks_permissions_and_membership_without_following_renames() {
        use crate::worker::agent_directory::tests::open;
        use harness::storage::{
            DisplayNameSource, InMemorySessionStore, SessionStore, SubagentOriginAgent,
        };

        let sessions = InMemorySessionStore::new();
        let blobs = InMemoryBlobStore::new();
        let root = harness::SessionId::new("root");
        open(&sessions, "root", None, 1).await;
        let snapshot = async |grant: &harness::AgentsConfig| {
            subagent_catalog_snapshot(None, &sessions, &root, Some(grant), vec![])
                .await
                .unwrap()
                .unwrap()
        };
        let mut grant = harness::AgentsConfig {
            configure: true,
            ..Default::default()
        };
        let first = snapshot(&grant).await;
        assert!(first.own_config && !first.configure_self && !first.shared_sessions);
        grant.configure_self = true;
        grant.reach = Some(harness::SelectAll::All);
        let expanded = snapshot(&grant).await;
        assert!(expanded.configure_self && expanded.shared_sessions);
        let child = SubagentOriginAgent::Config { config_revision: 1 };
        open(&sessions, "agent_child", Some(("root", child)), 2).await;
        let family = snapshot(&grant).await;
        assert_eq!(family.sessions.len(), 1);
        let mut current = None;
        for next in [first, expanded, family] {
            let Some(CoreAgentCommand::UpsertContext { entry, .. }) =
                prepare_subagent_catalog_publication(&blobs, current.as_ref(), &next)
                    .await
                    .unwrap()
            else {
                panic!("expected the changed catalog to be published");
            };
            current = Some(entry);
        }
        sessions
            .set_session_display_name(
                &harness::SessionId::new("agent_child"),
                Some("A new name".into()),
                Some(DisplayNameSource::Agent),
            )
            .await
            .unwrap();
        assert!(
            prepare_subagent_catalog_publication(&blobs, current.as_ref(), &snapshot(&grant).await)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_agents_of_a_machine_are_read_from_the_published_catalog() {
        let blobs = InMemoryBlobStore::new();
        let prior =
            SubagentCatalogSnapshot::new(Vec::new(), vec!["codex".into()], Default::default());
        let Some(CoreAgentCommand::UpsertContext { entry, .. }) =
            prepare_subagent_catalog_publication(&blobs, None, &prior)
                .await
                .unwrap()
        else {
            panic!("expected an initial catalog");
        };
        let published = published_environment_agents(&blobs, Some(&entry)).await;
        assert_eq!(published.unwrap(), ["codex"]);
        let none = published_environment_agents(&blobs, None).await;
        assert!(none.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_catalog_keeps_what_cannot_be_read_but_not_from_a_former_machine() {
        use harness::EnvironmentAccess::{Exec, Read};
        use tools::environment::attachments::{
            EnvironmentCatalogVariable, EnvironmentCatalogWorkspace,
            prepare_environment_catalog_publication,
        };
        let blobs = InMemoryBlobStore::new();
        let record = EnvironmentCatalogRecord {
            display_name: Some("Build machine".into()),
            variables: vec![EnvironmentCatalogVariable {
                name: "TOKEN".into(),
                description: None,
                secret: true,
                file: false,
            }],
            workspaces: vec![EnvironmentCatalogWorkspace {
                path: "/srv/library".into(),
                description: None,
                editable: true,
            }],
        };
        let first = EnvironmentCatalogSnapshot::new(&place("first"), Exec, record, None);
        let Some(CoreAgentCommand::UpsertContext { entry, .. }) =
            prepare_environment_catalog_publication(&blobs, None, &first)
                .await
                .unwrap()
        else {
            panic!("missing initial catalog")
        };
        let outage =
            environment_catalog_snapshot(None, None, None, &place("first"), Exec, Some(&first))
                .await;
        assert!(
            prepare_environment_catalog_publication(&blobs, Some(&entry), &outage)
                .await
                .unwrap()
                .is_none()
        );
        // Only a session that may run commands knows the variables.
        let limited =
            environment_catalog_snapshot(None, None, None, &place("first"), Read, Some(&first))
                .await;
        assert!(limited.environment.variables.is_empty());
        assert_eq!(limited.environment.workspaces.len(), 1);
        // A missing record is an answer.
        let resolver = crate::environments::resolver::EnvironmentResolver::new(
            std::sync::Arc::new(environments::InMemoryEnvironmentRegistryStore::new()),
        );
        let gone = environment_catalog_snapshot(
            Some(&resolver),
            None,
            None,
            &place("first"),
            Exec,
            Some(&first),
        )
        .await;
        assert_eq!(gone.environment.display_name, None);

        let moved =
            environment_catalog_snapshot(None, None, None, &place("second"), Exec, Some(&first))
                .await;
        assert!(moved.environment.variables.is_empty() && moved.environment.workspaces.is_empty());
        let Some(CoreAgentCommand::UpsertContext { entry, .. }) =
            prepare_environment_catalog_publication(&blobs, Some(&entry), &moved)
                .await
                .unwrap()
        else {
            panic!("a move is published")
        };
        let text = blobs.read_text(&entry.content.content_ref).await.unwrap();
        assert!(
            text.contains("first") && text.contains("second") && text.contains("moved"),
            "{text}"
        );
        // It is told once.
        let later =
            environment_catalog_snapshot(None, None, None, &place("second"), Exec, Some(&moved))
                .await;
        assert_eq!(later, moved);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_catalog_names_the_folders_of_connected_workspaces() {
        use environments::{
            CreateExternalEnvironment, EnvironmentEndpoint, EnvironmentId,
            EnvironmentProvisionRequestId, EnvironmentStore as _, EnvironmentWorkspaceDraft,
            EnvironmentWorkspaceStore as _, InMemoryEnvironmentRegistryStore,
            PutEnvironmentWorkspaces, VfsWorkspaceId, parse_folder_path,
        };
        use vfs::VfsWorkspaceStore as _;

        let workspaces = std::sync::Arc::new(vfs::InMemoryWorkspaceStore::new());
        for id in ["library", "rules"] {
            workspaces
                .create_workspace(vfs::CreateVfsWorkspaceRecord {
                    workspace_id: VfsWorkspaceId::new(id),
                    display_name: None,
                    base_snapshot_ref: None,
                    head_snapshot_ref: harness::BlobRef::from_bytes(b"tree"),
                    head_totals: vfs::VfsTotals { files: 0, bytes: 0 },
                    author: vfs::RevisionAuthor::System,
                    created_at_ms: 1,
                })
                .await
                .unwrap();
        }
        let store = InMemoryEnvironmentRegistryStore::new().with_workspaces(workspaces);
        let machine = EnvironmentId::new("machine");
        store
            .create_external_environment(CreateExternalEnvironment {
                request_id: EnvironmentProvisionRequestId::new("request"),
                environment_id: machine.clone(),
                endpoint: EnvironmentEndpoint::parse("ws://127.0.0.1:1").unwrap(),
                display_name: None,
                metadata: Default::default(),
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let draft = |path: &str, access, description: Option<&str>| EnvironmentWorkspaceDraft {
            path: Some(parse_folder_path(path).unwrap()),
            access,
            description: description.map(str::to_owned),
            patterns: Vec::new(),
            limits: Default::default(),
            metadata: std::collections::BTreeMap::from([("owner".into(), "metadata-7".into())]),
        };
        use environment_protocol::data::folder::FolderAccess;
        store
            .put_connected_workspaces(PutEnvironmentWorkspaces {
                environment_id: machine,
                workspaces: std::collections::BTreeMap::from([
                    (
                        VfsWorkspaceId::new("library"),
                        draft("skills", FolderAccess::Edit, Some("What we learned")),
                    ),
                    (
                        VfsWorkspaceId::new("rules"),
                        draft("/srv/rules", FolderAccess::Read, None),
                    ),
                ]),
                create_only: true,
                force: false,
                at_ms: 2,
            })
            .await
            .unwrap();
        let snapshot = environment_catalog_snapshot(
            None,
            None,
            Some(&store),
            &place("machine"),
            harness::EnvironmentAccess::Read,
            None,
        )
        .await;
        let folders: Vec<_> = snapshot
            .environment
            .workspaces
            .iter()
            .map(|folder| (folder.path.as_str(), folder.editable))
            .collect();
        assert_eq!(folders, [("/srv/rules", false), ("skills", true)]);
        let stored = serde_json::to_string(&snapshot).unwrap();
        assert!(stored.contains("What we learned") && !stored.contains("metadata-7"));
    }

    /// Lists what it holds, or fails.
    struct Variables(Option<Vec<environments::EnvironmentVariableRecord>>);

    #[async_trait::async_trait]
    impl environments::EnvironmentVariableStore for Variables {
        async fn put_variables(
            &self,
            _request: environments::PutEnvironmentVariables,
        ) -> Result<
            Vec<environments::EnvironmentVariableRecord>,
            environments::EnvironmentRegistryError,
        > {
            panic!("the catalog only reads")
        }

        async fn list_variables(
            &self,
            _environment_id: &environments::EnvironmentId,
        ) -> Result<
            Vec<environments::EnvironmentVariableRecord>,
            environments::EnvironmentRegistryError,
        > {
            self.0
                .clone()
                .ok_or_else(|| environments::EnvironmentRegistryError::Store {
                    message: "temporarily offline".to_owned(),
                })
        }

        async fn delete_variable(
            &self,
            _environment_id: &environments::EnvironmentId,
            _name: &str,
        ) -> Result<environments::EnvironmentVariableRecord, environments::EnvironmentRegistryError>
        {
            panic!("the catalog only reads")
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_catalog_names_variables_without_values_and_keeps_them_through_an_outage() {
        use environments::{
            EnvironmentVariableDelivery, EnvironmentVariableRecord, EnvironmentVariableSource,
        };
        use tools::environment::attachments::{
            prepare_environment_catalog_publication, published_environment_catalog,
        };

        let variable = |name: &str, source, delivery| EnvironmentVariableRecord {
            environment_id: environments::EnvironmentId::new("machine"),
            name: name.to_owned(),
            source,
            delivery,
            description: Some(format!("About {name}")),
            metadata: std::collections::BTreeMap::from([("owner".into(), "metadata-7".into())]),
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        let records = vec![
            variable(
                "AWS_REGION",
                EnvironmentVariableSource::Value {
                    value: "value-of-the-region".into(),
                },
                EnvironmentVariableDelivery::Value,
            ),
            variable(
                "SSH_KEY",
                EnvironmentVariableSource::Credential {
                    credential_id: credentials::CredentialId::new("deploy-key"),
                    vault_id: uuid::Uuid::from_u128(1),
                },
                EnvironmentVariableDelivery::File,
            ),
        ];
        let blobs = InMemoryBlobStore::new();
        let publish = async |store: Option<Vec<EnvironmentVariableRecord>>, current| {
            let former = published_environment_catalog(&blobs, current)
                .await
                .unwrap();
            let snapshot = environment_catalog_snapshot(
                None,
                Some(&Variables(store)),
                None,
                &place("machine"),
                harness::EnvironmentAccess::Exec,
                former.as_ref(),
            )
            .await;
            prepare_environment_catalog_publication(&blobs, current, &snapshot)
                .await
                .unwrap()
        };
        let Some(CoreAgentCommand::UpsertContext { entry, .. }) =
            publish(Some(records.clone()), None).await
        else {
            panic!("missing initial catalog")
        };
        let text = blobs.read_text(&entry.content.content_ref).await.unwrap();
        assert!(text.contains("AWS_REGION: About AWS_REGION"), "{text}");
        assert!(
            text.contains("SSH_KEY (path of a file with the secret): About SSH_KEY"),
            "{text}"
        );
        let stored = blobs
            .read_text(entry.provenance_ref.as_ref().unwrap())
            .await
            .unwrap();
        for hidden in ["value-of-the-region", "deploy-key", "metadata-7"] {
            assert!(!text.contains(hidden) && !stored.contains(hidden));
        }

        // What was known stays through a failed read, without a new prompt.
        assert!(publish(None, Some(&entry)).await.is_none());
        // An empty list is an answer.
        let Some(CoreAgentCommand::UpsertContext { entry, .. }) =
            publish(Some(Vec::new()), Some(&entry)).await
        else {
            panic!("the variables are gone")
        };
        let text = blobs.read_text(&entry.content.content_ref).await.unwrap();
        assert!(!text.contains("AWS_REGION"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn equivalent_profile_revisions_and_permuted_grants_publish_no_catalog_update() {
        let profile = |id: &str, revision| {
            let record = api::AgentProfile {
                profile_id: api::ProfileId::try_new(id).unwrap(),
                display_name: Some(id.into()),
                description: Some("Reviews work.".into()),
                revision,
                document: Default::default(),
                created_at_ms: 1,
                updated_at_ms: revision as i64,
            };
            catalog_profile(id.into(), Some(Ok(record)), false).unwrap()
        };
        let blobs = InMemoryBlobStore::new();
        let first = SubagentCatalogSnapshot::new(
            vec![profile("b", 1), profile("a", 3)],
            vec!["y".into(), "x".into()],
            Default::default(),
        );
        let Some(CoreAgentCommand::UpsertContext { entry, .. }) =
            prepare_subagent_catalog_publication(&blobs, None, &first)
                .await
                .unwrap()
        else {
            panic!("expected initial publication");
        };
        let mut next = SubagentCatalogSnapshot::new(
            vec![profile("a", 4), profile("b", 2)],
            vec!["x".into(), "y".into()],
            Default::default(),
        );
        assert!(
            prepare_subagent_catalog_publication(&blobs, Some(&entry), &next)
                .await
                .unwrap()
                .is_none()
        );
        next.agents[0] = catalog_profile(
            "a".into(),
            Some(Err(profiles::ProfileError::NotFound {
                profile_id: api::ProfileId::try_new("a").unwrap(),
            })),
            false,
        )
        .unwrap();
        assert!(
            prepare_subagent_catalog_publication(&blobs, Some(&entry), &next)
                .await
                .unwrap()
                .is_some()
        );
        let unreadable = profiles::ProfileError::Unreadable {
            profile_id: api::ProfileId::try_new("a").unwrap(),
            revision: 4,
            message: "unknown field `features`".into(),
        };
        assert_eq!(
            catalog_profile("a".into(), Some(Err(unreadable)), false).unwrap(),
            next.agents[0]
        );
        let outage = profiles::ProfileError::Store {
            message: "temporarily offline".into(),
        };
        assert_eq!(
            catalog_profile("a".into(), Some(Err(outage.clone())), false).unwrap_err(),
            outage
        );
    }
}
