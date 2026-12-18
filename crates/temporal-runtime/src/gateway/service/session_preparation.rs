//! Shared materialization service used by workflow activities and API preflight.
use super::*;
use ::profiles::ProfileStore;
use temporal_workflow::{
    SessionProfileInstructions, SessionToolsetPreparation, SessionToolsetSource,
};

#[derive(Clone)]
pub(crate) struct SessionPreparationService {
    pub(crate) store: Arc<PgStore>,
    pub(crate) task_queue: String,
    pub(crate) code_task_queue: String,
}

impl SessionPreparationService {
    pub(crate) fn session_toolset_config(
        session_config: &SessionConfig,
        include_environment_tools: bool,
        include_job_read_tool: bool,
    ) -> ToolsetConfig {
        let features = &session_config.features;
        let mut config = ToolsetConfig::empty();
        config.agent_message = features
            .subagents
            .as_ref()
            .is_some_and(harness::SubagentsFeature::can_delegate);
        config.agent_close = config.agent_message;
        config.environment_read = features.environments.is_some();
        config.environment_selection = features
            .environments
            .as_ref()
            .is_some_and(|environments| environments.selection);
        // Tool surfaces are the union of attachment grants: any attachment
        // installs the read tools, any editing attachment the write tools.
        config.builtin = match features.vfs.as_ref().and_then(|vfs| vfs.tool_access()) {
            None => tools::toolset::BuiltinToolsetConfig::disabled(),
            Some(harness::WorkspaceAccess::Read) => tools::toolset::BuiltinToolsetConfig {
                vfs: tools::toolset::FilesystemToolsetConfig::read_only(),
                ..tools::toolset::BuiltinToolsetConfig::disabled()
            },
            Some(harness::WorkspaceAccess::Edit) => {
                tools::toolset::BuiltinToolsetConfig::workspace()
            }
        };
        if let Some(web) = features.web.as_ref() {
            if let Some(search) = &web.search {
                config.web.search = Some(WebSearchToolConfig::new(
                    search.allowed_domains.clone().unwrap_or_default(),
                    search.blocked_domains.clone(),
                ));
            }
            if web.fetch.is_some() {
                config.web.fetch = true;
            }
        }
        if features.timers.is_some() {
            config.concurrency = tools::concurrency::ConcurrencyToolsetConfig::timer();
        } else if features.subagents.is_some() {
            // An existing assignment's promise remains controllable after the
            // last delegate is disabled. Sleep stays behind the timers grant.
            config.concurrency = tools::concurrency::ConcurrencyToolsetConfig::enabled();
        }
        if include_environment_tools && let Some(environment) = &features.environments {
            let access = environment.tool_access();
            config.builtin.environment.filesystem = match access {
                None => tools::toolset::FilesystemToolsetConfig::disabled(),
                Some(access) if access.allows_edit() => {
                    tools::toolset::FilesystemToolsetConfig::workspace_edit()
                }
                Some(_) => tools::toolset::FilesystemToolsetConfig::read_only(),
            };
            let exec = access.is_some_and(|access| access.allows_exec());
            config.builtin.environment.run_process = exec;
            config.builtin.environment.continue_process = exec;
        }
        if include_job_read_tool {
            config.builtin.environment.job_read = true;
        }
        config
    }

    pub(crate) async fn core_environment_job_workflow_tool_declarations(
        &self,
    ) -> Result<Vec<WorkflowToolDeclaration>, AgentApiError> {
        let recipe_bytes = serde_json::to_vec(&temporal_workflow::WorkflowToolRecipeV1 {
            workflow_type: "EnvironmentJobWorkflow".to_owned(),
            task_queue: self.task_queue.clone(),
        })
        .map_err(|error| {
            AgentApiError::internal(format!(
                "encode core environment-job workflow recipe: {error}"
            ))
        })?;
        let recipe_fingerprint = temporal_workflow::workflow_tool_recipe_fingerprint(&recipe_bytes);
        let recipe_ref = self
            .store
            .put_bytes(recipe_bytes)
            .await
            .map_err(map_blob_store_error)?;

        let reply_schema_ref = self
            .store
            .put_bytes(
                serde_json::to_vec(&tools::definitions::output_schema_for::<
                    tools::environment::jobs::ModelJobResult,
                >())
                .map_err(|error| AgentApiError::internal(error.to_string()))?,
            )
            .await
            .map_err(map_blob_store_error)?;
        let definitions = [
            (
                BuiltinToolOperation::JobSubmit,
                JOB_SUBMIT_WORKFLOW_TOOL_ID,
                JOB_SUBMIT_WORKFLOW_SEMANTIC_TYPE,
                WorkflowToolCompletion::Promises {
                    reply_schema_ref: Some(reply_schema_ref.clone()),
                    deadline_after_ms: None,
                    max_promises: harness::MAX_COMPLETION_PROMISES,
                    key_source: WorkflowToolCompletionKeySource::ArrayItemField {
                        pointer: "/jobs".to_owned(),
                        field: "job_id".to_owned(),
                    },
                },
            ),
            (
                BuiltinToolOperation::JobRun,
                JOB_RUN_WORKFLOW_TOOL_ID,
                JOB_RUN_WORKFLOW_SEMANTIC_TYPE,
                WorkflowToolCompletion::Joined {
                    reply_schema_ref: Some(reply_schema_ref.clone()),
                    deadline_after_ms: Some(JOB_RUN_DEADLINE_AFTER_MS),
                },
            ),
        ];
        let mut declarations = Vec::with_capacity(definitions.len());
        for (operation, tool_id, semantic_type, completion) in definitions {
            let builtin = BuiltinTool::environment_canonical(operation);
            let tool = tools::definitions::register(
                builtin.logical_id(),
                tools::definitions::BuiltinSettings {
                    presentation: tools::toolset::BuiltinToolPresentation::Canonical,
                    unscoped_paths: true,
                    ..Default::default()
                },
                builtin.parallelism(),
                builtin.execution_spec(),
            );
            declarations.push(WorkflowToolDeclaration::new(
                WorkflowToolDefinition {
                    workflow_tool_id: WorkflowToolId::new(tool_id),
                    schema_revision: 1,
                    semantic_type: semantic_type.to_owned(),
                    tool,
                },
                WorkflowToolTarget::Start {
                    start: WorkflowStartRef {
                        recipe_format: temporal_workflow::WORKFLOW_TOOL_RECIPE_FORMAT_V1,
                        recipe_revision: 1,
                        recipe_ref: recipe_ref.clone(),
                        recipe_fingerprint: recipe_fingerprint.clone(),
                    },
                },
                completion,
            ));
        }
        Ok(declarations)
    }

    async fn core_subagent_workflow_tool_declarations(
        &self,
    ) -> Result<Vec<WorkflowToolDeclaration>, AgentApiError> {
        let recipe_bytes = serde_json::to_vec(&temporal_workflow::WorkflowToolRecipeV1 {
            workflow_type: tools::subagents::SUBAGENT_WORKFLOW_TYPE.to_owned(),
            task_queue: self.task_queue.clone(),
        })
        .map_err(|error| {
            AgentApiError::internal(format!("encode core subagent workflow recipe: {error}"))
        })?;
        let recipe_fingerprint = temporal_workflow::workflow_tool_recipe_fingerprint(&recipe_bytes);
        let recipe_ref = self
            .store
            .put_bytes(recipe_bytes)
            .await
            .map_err(map_blob_store_error)?;
        let reply_schema_ref = self
            .store
            .put_bytes(
                serde_json::to_vec(&tools::definitions::output_schema_for::<
                    tools::subagents::SubagentResultEnvelope,
                >())
                .map_err(|error| AgentApiError::internal(error.to_string()))?,
            )
            .await
            .map_err(map_blob_store_error)?;
        // No hard promise deadline: the grant's optional `runTimeoutMs` is pinned
        // per call and enforced inside the execution, so the immutable binding
        // never has to change with the grant. A dead execution is found by the
        // holder's recovery poll, and a dead child by the execution.
        let definitions = [
            (
                tools::subagents::SubagentToolKind::Run,
                WorkflowToolCompletion::Joined {
                    reply_schema_ref: Some(reply_schema_ref.clone()),
                    deadline_after_ms: None,
                },
            ),
            (
                tools::subagents::SubagentToolKind::Delegate,
                WorkflowToolCompletion::Promises {
                    reply_schema_ref: Some(reply_schema_ref.clone()),
                    deadline_after_ms: None,
                    max_promises: 1,
                    key_source: WorkflowToolCompletionKeySource::Reply,
                },
            ),
        ];
        let mut declarations = Vec::with_capacity(definitions.len());
        for (kind, completion) in definitions {
            let tool = tools::definitions::register(
                kind.builtin_tool_id(),
                Default::default(),
                harness::ToolParallelism::ParallelSafe,
                Default::default(),
            );
            declarations.push(WorkflowToolDeclaration::new(
                WorkflowToolDefinition {
                    workflow_tool_id: WorkflowToolId::new(kind.workflow_tool_id()),
                    schema_revision: 1,
                    semantic_type: kind.semantic_type().to_owned(),
                    tool,
                },
                WorkflowToolTarget::Start {
                    start: WorkflowStartRef {
                        recipe_format: temporal_workflow::WORKFLOW_TOOL_RECIPE_FORMAT_V1,
                        recipe_revision: 1,
                        recipe_ref: recipe_ref.clone(),
                        recipe_fingerprint: recipe_fingerprint.clone(),
                    },
                },
                completion,
            ));
        }
        Ok(declarations)
    }

    pub(crate) async fn core_code_workflow_tool_declaration(
        &self,
    ) -> Result<WorkflowToolDeclaration, AgentApiError> {
        let recipe_bytes = serde_json::to_vec(&temporal_workflow::WorkflowToolRecipeV1 {
            workflow_type: tools::code::CODE_EXECUTION_WORKFLOW_TYPE.to_owned(),
            task_queue: self.code_task_queue.clone(),
        })
        .map_err(|error| {
            AgentApiError::internal(format!("encode code workflow recipe: {error}"))
        })?;
        let recipe_fingerprint = temporal_workflow::workflow_tool_recipe_fingerprint(&recipe_bytes);
        let recipe_ref = self
            .store
            .put_bytes(recipe_bytes)
            .await
            .map_err(map_blob_store_error)?;
        let output_schema = serde_json::to_vec(&tools::code::code_execution_output_schema())
            .map_err(|error| {
                AgentApiError::internal(format!("encode code output schema: {error}"))
            })?;
        let reply_schema_ref = self
            .store
            .put_bytes(output_schema)
            .await
            .map_err(map_blob_store_error)?;
        Ok(WorkflowToolDeclaration::new(
            WorkflowToolDefinition {
                workflow_tool_id: WorkflowToolId::new(tools::code::CODE_EXECUTE_WORKFLOW_TOOL_ID),
                schema_revision: 1,
                semantic_type: tools::code::CODE_EXECUTE_WORKFLOW_SEMANTIC_TYPE.to_owned(),
                tool: tools::definitions::register(
                    "code.execute",
                    Default::default(),
                    harness::ToolParallelism::ParallelSafe,
                    Default::default(),
                ),
            },
            WorkflowToolTarget::Start {
                start: WorkflowStartRef {
                    recipe_format: temporal_workflow::WORKFLOW_TOOL_RECIPE_FORMAT_V1,
                    recipe_revision: 1,
                    recipe_ref,
                    recipe_fingerprint,
                },
            },
            WorkflowToolCompletion::Joined {
                reply_schema_ref: Some(reply_schema_ref),
                deadline_after_ms: Some(tools::code::CODE_EXECUTION_DEADLINE_CEILING_MS),
            },
        ))
    }

    pub(crate) async fn prepare_toolset(
        &self,
        session_id: &SessionId,
        source: SessionToolsetSource,
    ) -> Result<SessionToolsetPreparation, AgentApiError> {
        let session_config = &source.config;
        let jobs = session_config
            .features
            .environments
            .as_ref()
            .and_then(|environments| environments.tool_access())
            .is_some_and(|access| access.allows_jobs());
        let subagents = session_config
            .features
            .subagents
            .as_ref()
            .is_some_and(harness::SubagentsFeature::can_delegate);
        let code_mode = session_config.features.code_mode.is_some();
        let mut declarations = Vec::new();
        if jobs {
            declarations.extend(
                self.core_environment_job_workflow_tool_declarations()
                    .await?,
            );
        }
        if subagents {
            declarations.extend(self.core_subagent_workflow_tool_declarations().await?);
        }
        if code_mode {
            declarations.push(self.core_code_workflow_tool_declaration().await?);
        }
        for declaration in &declarations {
            let id = &declaration.definition.workflow_tool_id;
            if let Some(existing) = source.bindings.get(id)
                && (!source.system_binding_ids.contains(id)
                    || existing.session_universe_id != self.store.config().universe_id
                    || existing.definition.semantic_type != declaration.definition.semantic_type
                    || existing.definition.tool.id != declaration.definition.tool.id)
            {
                return Err(AgentApiError::invalid_request(format!(
                    "system workflow tool {id} conflicts with an existing immutable binding"
                )));
            }
        }
        let mut validation_state = harness::CoreAgentState::new();
        validation_state.workflow_tools.bindings = source.bindings.clone();
        validate_code_deadline_for_existing_bindings(&validation_state, &session_config.features)?;
        // A recorded system binding is visible only while the feature set
        // declares it, even after its tool is retired.
        let mut bindings = source.bindings.clone();
        bindings.retain(|id, _| {
            !source.system_binding_ids.contains(id)
                || declarations
                    .iter()
                    .any(|declaration| declaration.definition.workflow_tool_id == *id)
        });
        declarations.retain(|declaration| {
            !source
                .bindings
                .contains_key(&declaration.definition.workflow_tool_id)
        });
        for declaration in &declarations {
            let binding = harness::WorkflowToolBinding::admit(
                self.store.config().universe_id,
                declaration.definition.clone(),
                declaration.target.clone(),
                declaration.completion.clone(),
            )
            .map_err(|error| AgentApiError::invalid_request(error.message()))?;
            bindings.insert(binding.definition.workflow_tool_id.clone(), binding);
        }
        let materialized = bindings
            .values()
            .filter(|binding| {
                (jobs || !is_core_environment_job_binding(binding))
                    && (subagents || !is_core_subagent_binding(binding))
                    && (code_mode
                        || binding.definition.workflow_tool_id.as_str()
                            != tools::code::CODE_EXECUTE_WORKFLOW_TOOL_ID)
            })
            .collect::<Vec<_>>();
        let mut config = Self::session_toolset_config(
            session_config,
            session_config.features.environments.is_some(),
            jobs,
        );
        let record = self
            .store
            .load_session(session_id)
            .await
            .map_err(map_session_store_error)?;
        // A native child can report to its parent without its own delegation grant.
        if !config.agent_message {
            config.agent_message = record.as_ref().is_some_and(|record| {
                record.engine == harness::storage::SessionEngine::Core && record.origin.is_some()
            });
        }
        // Questions need someone to answer them. A child reports to its parent
        // with agent_message, and a lifecycle controller such as a bot does not
        // answer questions.
        config.ask_user = record.as_ref().is_some_and(|record| {
            record.engine == harness::storage::SessionEngine::Core
                && record.origin.is_none()
                && !record.lifecycle_controlled
        });
        // Every native session, root or child, can rename itself; delegation
        // grants do not gate it. External drivers have no session-bound tools.
        config.session_rename = record
            .as_ref()
            .is_some_and(|record| record.engine == harness::storage::SessionEngine::Core);
        enable_concurrency_for_workflow_tools(&mut config, materialized.iter().copied());
        let mut toolset = register_toolset(&config)
            .map_err(|e| AgentApiError::internal(format!("build session tools: {e}")))?;
        register_workflow_tools(&mut toolset, materialized.iter().copied()).map_err(|e| {
            AgentApiError::invalid_request(format!("materialize workflow tools: {e}"))
        })?;
        let inventory = self.mcp_inventory(&session_config.features).await?;
        if let Some(name) = toolset
            .tools
            .keys()
            .find(|name| inventory.tools.contains_key(*name))
        {
            return Err(AgentApiError::invalid_request(format!(
                "tool name {name} collides with a remote MCP tool"
            )));
        }
        let mut tools = toolset.tools;
        tools.extend(inventory.tools);
        for server in &inventory.unavailable {
            tracing::warn!(
                session_config_revision = source.config_revision,
                server_id = %server.attachment.server_id,
                reason = %server.error.message,
                "attached MCP server is unavailable and its tool is left out"
            );
        }
        validate_prepared_toolset(session_config, &tools, !inventory.unavailable.is_empty())?;
        let mcp_catalog =
            mcp_api::mcp_catalog_entry(self.store.as_ref(), &inventory.unavailable).await?;
        Ok(SessionToolsetPreparation {
            source,
            declarations,
            tools,
            model_facts: Default::default(),
            mcp_catalog,
        })
    }
}

/// What every turn's request would refuse, told to the caller while they can still
/// change it: session start, run start and config put all prepare a toolset first.
/// With an MCP server left out, a tool choice may name its tool, and refusing here
/// would let one catalog action stop the session after all. That choice stands and
/// each run it touches fails with the reason.
pub(super) fn validate_prepared_toolset(
    config: &harness::SessionConfig,
    tools: &BTreeMap<harness::ToolId, harness::ToolSpec>,
    mcp_server_left_out: bool,
) -> Result<(), AgentApiError> {
    harness::validate_tools_for_api_kind(tools.values(), &config.model.api_kind)
        .and_then(|()| {
            if mcp_server_left_out {
                return Ok(());
            }
            harness::validate_tool_choice_for_tools(tools, config.generation.tool_choice.as_ref())
        })
        .map_err(|error| AgentApiError::invalid_request(error.message()))
}

impl SessionPreparationService {
    pub(crate) async fn validate_workspace_attachment_targets(
        &self,
        features: &harness::FeaturesConfig,
    ) -> Result<(), AgentApiError> {
        let Some(vfs) = features.vfs.as_ref() else {
            return Ok(());
        };
        if vfs.workspaces.is_empty() {
            return Ok(());
        }
        let blobs: Arc<dyn BlobStore> = self.store.clone();
        let workspace_store: Arc<dyn VfsWorkspaceStore> = self.store.clone();
        let resolved = vfs::resolve_workspace_attachments(blobs, workspace_store, &vfs.workspaces)
            .await
            .map_err(map_vfs_catalog_error)?;
        if let Some(link) = resolved.iter().find(|link| !link.is_available()) {
            return Err(AgentApiError::invalid_request(format!(
                "workspace attachment target at {} is unavailable: {}",
                link.path,
                link.unavailable_reason().unwrap_or("unknown reason")
            )));
        }
        Ok(())
    }

    pub(crate) async fn validate_configuration(
        &self,
        config: &SessionConfig,
    ) -> Result<(), AgentApiError> {
        config
            .validate()
            .map_err(|e| AgentApiError::invalid_request(e.message()))?;
        // What must exist before anything resolves it. An MCP server is not among
        // it: a server that has gone away is left out of the toolset instead.
        authorization::require_resources(
            &store_pg::PgAccessStore::new(self.store.pool().clone()),
            self.store.config().universe_id,
            &temporal_workflow::attached_resources(&config.features),
        )
        .await?;
        self.validate_workspace_attachment_targets(&config.features)
            .await?;
        if let Some(subagents) = &config.features.subagents {
            for agent in &subagents.agents {
                let id = api::ProfileId::try_new(agent.profile_id.clone())
                    .map_err(|e| AgentApiError::invalid_request(e.to_string()))?;
                self.store
                    .read_agent_profile(&id)
                    .await
                    .map_err(profiles::map_profile_error)?;
            }
        }
        Ok(())
    }

    pub(crate) async fn prepare_profile(
        &self,
        request: temporal_workflow::SessionProfilePreparationRequest,
    ) -> Result<temporal_workflow::SessionProfilePreparation, AgentApiError> {
        self.validate_configuration(&request.source.config).await?;
        let mut instructions = BTreeMap::new();
        if let Some(input) = request.instructions {
            let reference = match input {
                SessionProfileInstructions::Text { text } => self
                    .store
                    .put_bytes(text.into_bytes())
                    .await
                    .map_err(map_blob_store_error)?,
                SessionProfileInstructions::TextRef { blob_ref } => {
                    if !self
                        .store
                        .has_blob(&blob_ref)
                        .await
                        .map_err(map_blob_store_error)?
                    {
                        return Err(AgentApiError::not_found(format!(
                            "profile instructions blob not found: {blob_ref}"
                        )));
                    }
                    blob_ref
                }
            };
            instructions.insert(
                ContextEntryKey::new("instructions.050.profile"),
                ContextEntryInput {
                    kind: ContextEntryKind::Instructions,
                    content: harness::ContentRef::text(reference),
                    preview: Some("Profile instructions".to_owned()),
                    origin: None,
                    provenance_ref: None,
                    token_estimate: None,
                },
            );
        }
        // The fill candidate must be an attachment of the configuration being
        // applied and selectable in the registry; whether it is applied is
        // decided by the workflow against the live pointer.
        let environment_id = match request.environment {
            None => None,
            Some(environment_id) => {
                let attached = request
                    .source
                    .config
                    .features
                    .environments
                    .as_ref()
                    .is_some_and(|environments| environments.is_attached(environment_id.as_str()));
                if !attached {
                    return Err(AgentApiError::rejected(format!(
                        "environment {environment_id} is not attached in the session configuration"
                    )));
                }
                crate::environments::resolver::EnvironmentResolver::from_pg_store(
                    self.store.clone(),
                )
                .selectable(&environment_id)
                .await
                .map_err(super::environments::map_environment_resolve_error)?;
                Some(environment_id)
            }
        };
        let toolset = self
            .prepare_toolset(&request.session_id, request.source)
            .await?;
        Ok(temporal_workflow::SessionProfilePreparation {
            toolset,
            instructions,
            environment_id,
        })
    }
}

impl GatewayAgentApi {
    pub(super) fn preparation_service(&self) -> SessionPreparationService {
        SessionPreparationService {
            store: self.store.clone(),
            task_queue: self.task_queue.clone(),
            code_task_queue: self.code_task_queue.clone(),
        }
    }
}
