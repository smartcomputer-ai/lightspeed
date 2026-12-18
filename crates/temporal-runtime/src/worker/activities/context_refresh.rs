use harness::{ContextEntryKey, ContextEntryKind, CoreAgentCommand};
use temporal_workflow::{
    RuntimeProjectionRefreshActivityRequest, RuntimeProjectionRefreshActivityResult,
};
use temporalio_sdk::activities::ActivityError;
use tools::catalog::{
    SKILL_CATALOG_CONTEXT_KEY, SUBAGENT_CATALOG_CONTEXT_KEY, VFS_CATALOG_CONTEXT_KEY,
    clear_catalog_command,
};
use tools::subagents::{
    SubagentCatalogAgent, SubagentCatalogSnapshot, prepare_subagent_catalog_publication,
};
use tools::{
    environment::projection::{
        prepare_vfs_catalog_publication, vfs_catalog_from_workspace_attachments,
    },
    prompts::{
        PromptAssemblyLimits, configured_vfs_prompt_root_specs,
        prepare_prompt_instructions_publication_with_warnings, resolve_attached_vfs_prompt_roots,
    },
    skills::{
        configured_vfs_skill_root_specs, prepare_skill_catalog_publication_with_warnings,
        resolve_attached_vfs_skill_roots,
    },
};

use super::{common::activity_error, state::RuntimeProjectionActivityDeps};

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
    Ok(identity_update(
        &record,
        access.as_ref().map(|a| &a.audience),
        previous,
    ))
}

fn identity_update(
    record: &harness::storage::SessionRecord,
    access: Option<&api::ResourceAccessSummary>,
    previous: Option<&harness::BlobRef>,
) -> Option<String> {
    let text = crate::session_identity::render(record, access);
    (previous != Some(&harness::BlobRef::from_bytes(text.as_bytes()))).then_some(text)
}

pub(super) async fn session_identity(
    state: &ActivityState,
    request: temporal_workflow::RefreshSessionIdentityRequest,
) -> Result<Option<CoreAgentCommand>, ActivityError> {
    let previous = request
        .current
        .as_ref()
        .map(|entry| &entry.content.content_ref);
    let Some(text) = changed_identity(state, &request.session_id, previous).await? else {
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
        request.current.as_ref(),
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

    let attachments = vfs::resolve_workspace_attachments(
        deps.blobs.clone(),
        deps.workspace_store.clone(),
        &request.workspace_attachments,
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
    let subagents = request.subagents.as_ref();
    let discover_agents = subagents.is_some_and(|grant| grant.allow_environment_agents);
    let mut commands = Vec::new();
    let environment_sources = crate::environments::sources::Discovery::new(
        deps.environment_resolver.as_ref(),
        deps.environment_gateway.as_ref(),
        request.environments.as_ref(),
        request.active_environment_id.as_ref(),
    )
    .refresh(
        deps.blobs.as_ref(),
        &request.session_id,
        request.active_catalogs.get(&ContextEntryKey::new(
            tools::skills::environment::ENVIRONMENT_SKILL_CATALOG_CONTEXT_KEY,
        )),
        discover_agents,
    )
    .await
    .map_err(activity_error)?;
    if let Some(command) = environment_sources.skill_command {
        commands.push(command);
    }

    if request.vfs_catalog_enabled {
        let catalog =
            vfs_catalog_from_workspace_attachments(&attachments).map_err(activity_error)?;
        if let Some(command) = prepare_vfs_catalog_publication(
            deps.blobs.as_ref(),
            deps.blob_graph.as_deref(),
            current_vfs,
            catalog,
        )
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
    let snapshot = if subagents.is_some() || is_child {
        let environments = request.environments.as_ref();
        let external_agents = if let Some(attachments) = environments.filter(|_| discover_agents) {
            let observations = crate::environments::sources::attached_agent_ids(
                deps.environment_resolver.as_ref(),
                deps.environment_gateway.as_ref(),
                attachments,
                request.active_environment_id.as_ref(),
                environment_sources.agent_ids,
            )
            .await;
            external_catalog_agents(deps.blobs.as_ref(), current_subagents, observations)
                .await
                .map_err(activity_error)?
        } else {
            Vec::new()
        };
        subagent_catalog_snapshot(
            deps.profiles.as_deref(),
            deps.sessions.as_ref(),
            deps.blobs.as_ref(),
            &request.session_id,
            subagents,
            environments,
            external_agents,
        )
        .await
        .map_err(activity_error)?
    } else {
        None
    };
    let command = match snapshot {
        Some(snapshot) => {
            prepare_subagent_catalog_publication(deps.blobs.as_ref(), current_subagents, &snapshot)
                .await
                .map_err(activity_error)?
        }
        None => clear_catalog_command(current_subagents, SUBAGENT_CATALOG_CONTEXT_KEY),
    };
    if let Some(command) = command {
        commands.push(command);
    }

    // Environment catalog: the attachment list with this session's access on
    // each machine, joined with registry names. Built from the
    // grant and records only; it never connects to or wakes a machine.
    match request.environments.as_ref() {
        Some(environments) => {
            let snapshot = environment_catalog_snapshot(
                deps.environment_resolver.as_ref(),
                environments,
                deps.blobs.as_ref(),
                current_environments,
            )
            .await
            .map_err(activity_error)?;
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

    let prompt_entries = if request.vfs_prompts_enabled {
        let specs =
            configured_vfs_prompt_root_specs(&attachments, request.vfs_prompt_roots.as_deref())
                .map_err(activity_error)?;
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
    let Some(skills_config) = request.vfs_skills.as_ref() else {
        return Ok(RuntimeProjectionRefreshActivityResult {
            commands: append_optional(
                commands,
                clear_catalog_command(current_skills, SKILL_CATALOG_CONTEXT_KEY),
            ),
        });
    };
    let specs = configured_vfs_skill_root_specs(&attachments, skills_config.roots.as_deref())
        .map_err(activity_error)?;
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

/// Join stable attachment details with registry display names, without live status.
pub async fn environment_catalog_snapshot(
    resolver: Option<&crate::environments::resolver::EnvironmentResolver>,
    environments: &harness::EnvironmentsFeature,
    blobs: &dyn harness::storage::BlobStore,
    current: Option<&harness::ContextEntryInput>,
) -> Result<
    tools::environment::attachments::EnvironmentCatalogSnapshot,
    harness::storage::BlobStoreError,
> {
    use crate::environments::resolver::EnvironmentResolveError;
    use environments::EnvironmentRegistryError;
    use tools::environment::attachments::{EnvironmentCatalogRecord, EnvironmentCatalogSnapshot};

    let mut names = std::collections::BTreeMap::new();
    if let Some(resolver) = resolver {
        for attachment in &environments.environments {
            let name = match environments::EnvironmentId::try_new(attachment.environment_id.clone())
            {
                Ok(id) => match resolver.read(&id).await {
                    Ok(record) => record.display_name,
                    Err(EnvironmentResolveError::Store(EnvironmentRegistryError::NotFound {
                        ..
                    })) => None,
                    Err(_) => continue,
                },
                Err(_) => None,
            };
            names.insert(attachment.environment_id.clone(), name);
        }
    }
    // A failed registry read leaves a name unobserved. A successful read without a name
    // or a missing record is authoritative and must clear any previous name.
    if names.len() < environments.environments.len()
        && let Some(reference) = current.and_then(|entry| entry.provenance_ref.as_ref())
    {
        let bytes = blobs.read_bytes(reference).await?;
        if let Ok(previous) = serde_json::from_slice::<EnvironmentCatalogSnapshot>(&bytes) {
            for entry in previous.environments {
                names
                    .entry(entry.environment_id)
                    .or_insert(entry.display_name);
            }
        }
    }
    Ok(EnvironmentCatalogSnapshot::new(environments, |id| {
        EnvironmentCatalogRecord {
            display_name: names.get(id).cloned().flatten(),
        }
    }))
}

/// Only an unobserved, still-executable attachment can carry a previous
/// advertisement forward. A successful empty handshake withdraws its agents.
async fn external_catalog_agents(
    blobs: &dyn harness::storage::BlobStore,
    current: Option<&harness::ContextEntryInput>,
    observations: std::collections::BTreeMap<String, Option<Vec<String>>>,
) -> Result<Vec<harness::SubagentExternalConfig>, harness::storage::BlobStoreError> {
    let mut agents = Vec::new();
    if observations.values().any(Option::is_none)
        && let Some(reference) = current.and_then(|entry| entry.provenance_ref.as_ref())
    {
        let bytes = blobs.read_bytes(reference).await?;
        if let Ok(previous) = serde_json::from_slice::<SubagentCatalogSnapshot>(&bytes)
            && previous.schema_version == tools::subagents::SUBAGENT_CATALOG_SCHEMA_VERSION
        {
            agents.extend(previous.external_agents.into_iter().filter(|a| {
                observations
                    .get(&a.environment_id)
                    .is_some_and(Option::is_none)
            }));
        }
    }
    for (environment_id, observed) in observations {
        for agent_id in observed.into_iter().flatten() {
            agents.push(harness::SubagentExternalConfig {
                environment_id: environment_id.clone(),
                agent_id,
            });
        }
    }
    Ok(agents)
}

/// The menu includes each delegate binding and the relationships visible to this session.
pub async fn subagent_catalog_snapshot(
    profiles: Option<&dyn ::profiles::ProfileStore>,
    sessions: &dyn harness::storage::SessionStore,
    blobs: &dyn harness::storage::BlobStore,
    caller: &harness::SessionId,
    grant: Option<&harness::SubagentsFeature>,
    environments: Option<&harness::EnvironmentsFeature>,
    external_agents: Vec<harness::SubagentExternalConfig>,
) -> anyhow::Result<Option<SubagentCatalogSnapshot>> {
    let directory = crate::worker::agent_directory::list(
        sessions,
        blobs,
        caller,
        crate::worker::agent_directory::OwnGrant::Prepared(grant, environments),
        None,
    )
    .await?;
    if grant.is_none() && directory.agents.is_empty() {
        return Ok(None);
    }
    let empty = harness::SubagentsFeature::default();
    let subagents = grant.unwrap_or(&empty);
    let mut agents = Vec::with_capacity(subagents.agents.len());
    for agent in &subagents.agents {
        let id = api::ProfileId::try_new(agent.profile_id.clone());
        let missing = id.is_err();
        let record = match (profiles, id) {
            (Some(profiles), Ok(id)) => Some(profiles.read_agent_profile(&id).await),
            _ => None,
        };
        agents.push(catalog_profile(agent.profile_id.clone(), record, missing)?);
    }
    let mut catalog = SubagentCatalogSnapshot::new(agents, external_agents, subagents.limits);
    catalog.sessions = directory
        .agents
        .into_iter()
        .map(|entry| entry.session)
        .collect();
    catalog.more_sessions = directory.next_after.is_some();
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
    use harness::storage::InMemoryBlobStore;

    #[tokio::test(flavor = "current_thread")]
    async fn only_unobserved_executable_attachments_keep_their_previous_agents() {
        let blobs = InMemoryBlobStore::new();
        let target = |env: &str, id: &str| harness::SubagentExternalConfig {
            environment_id: env.into(),
            agent_id: id.into(),
        };
        let prior = SubagentCatalogSnapshot::new(
            Vec::new(),
            vec![
                target("offline", "codex"),
                target("withdrawn", "codex"),
                target("detached", "claude"),
                target("available", "old"),
            ],
            Default::default(),
        );
        let Some(CoreAgentCommand::UpsertContext { entry, .. }) =
            prepare_subagent_catalog_publication(&blobs, None, &prior)
                .await
                .unwrap()
        else {
            panic!("expected an initial catalog");
        };
        let observed = [
            ("offline".into(), None),
            ("new-offline".into(), None),
            ("withdrawn".into(), Some(Vec::new())),
            ("available".into(), Some(vec!["codex".into()])),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            external_catalog_agents(&blobs, Some(&entry), observed)
                .await
                .unwrap(),
            vec![target("offline", "codex"), target("available", "codex")]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn attachment_directory_retains_unobserved_names_and_applies_current_grants() {
        use tools::environment::attachments::{
            EnvironmentCatalogRecord, EnvironmentCatalogSnapshot,
            prepare_environment_catalog_publication,
        };
        let blobs = InMemoryBlobStore::new();
        let mut feature = harness::EnvironmentsFeature {
            environments: ["first", "second"]
                .map(|id| harness::EnvironmentAttachment {
                    environment_id: id.into(),
                    default: false,
                    access: harness::EnvironmentAccess::Exec,
                    working_directory: None,
                })
                .to_vec(),
            ..Default::default()
        };
        let previous = EnvironmentCatalogSnapshot::new(&feature, |id| EnvironmentCatalogRecord {
            display_name: Some(format!("Machine {id}")),
        });
        let Some(CoreAgentCommand::UpsertContext { entry, .. }) =
            prepare_environment_catalog_publication(&blobs, None, &previous)
                .await
                .unwrap()
        else {
            panic!("missing initial directory")
        };
        let outage = environment_catalog_snapshot(None, &feature, &blobs, Some(&entry))
            .await
            .unwrap();
        assert!(
            prepare_environment_catalog_publication(&blobs, Some(&entry), &outage)
                .await
                .unwrap()
                .is_none()
        );
        feature.environments.pop();
        feature.environments[0].access = harness::EnvironmentAccess::Read;
        let limited = environment_catalog_snapshot(None, &feature, &blobs, Some(&entry))
            .await
            .unwrap();
        assert_eq!(limited.environments.len(), 1);
        assert_eq!(
            limited.environments[0].display_name.as_deref(),
            Some("Machine first")
        );
        assert_eq!(
            limited.environments[0].access,
            harness::EnvironmentAccess::Read
        );
        let resolver = crate::environments::resolver::EnvironmentResolver::new(
            std::sync::Arc::new(environments::InMemoryEnvironmentRegistryStore::new()),
        );
        let missing = environment_catalog_snapshot(Some(&resolver), &feature, &blobs, Some(&entry))
            .await
            .unwrap();
        assert_eq!(missing.environments[0].display_name, None);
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
        let external = |name: &str| harness::SubagentExternalConfig {
            environment_id: "dev".into(),
            agent_id: name.into(),
        };
        let blobs = InMemoryBlobStore::new();
        let first = SubagentCatalogSnapshot::new(
            vec![profile("b", 1), profile("a", 3)],
            vec![external("y"), external("x")],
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
            vec![external("x"), external("y")],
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
        let outage = profiles::ProfileError::Store {
            message: "temporarily offline".into(),
        };
        assert_eq!(
            catalog_profile("a".into(), Some(Err(outage.clone())), false).unwrap_err(),
            outage
        );
    }
}
