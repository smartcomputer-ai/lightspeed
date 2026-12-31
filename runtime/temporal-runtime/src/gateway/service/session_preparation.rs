//! Shared materialization service used by workflow activities and API preflight.
use super::*;
use temporal_workflow::{SessionToolsetPreparation, SessionToolsetSource};

#[derive(Clone)]
pub(crate) struct SessionPreparationService {
    pub(crate) store: Arc<PgStore>,
    pub(crate) task_queue: String,
    pub(crate) code_task_queue: String,
    /// Without it, nothing is known about models.
    pub(crate) model_discovery: Option<Arc<ModelDiscoveryService>>,
}

impl SessionPreparationService {
    pub(crate) fn session_toolset_config(session_config: &SessionConfig) -> ToolsetConfig {
        let own = &session_config.tools;
        let mut config = ToolsetConfig::empty();
        let agents = session_config.agents.as_ref();
        config.agent_close = session_config.delegation().is_some();
        config.agent_message =
            config.agent_close || agents.is_some_and(|agents| agents.reach.is_some());
        config.agent_configure =
            agents.is_some_and(|agents| agents.configure || agents.configure_self);
        // The catalog describes profiles that are listed, so they need no search.
        config.universe = config.agent_configure
            || agents.is_some_and(|agents| agents.profiles == harness::Selection::ALL)
            || session_config.universe.as_ref().is_some_and(|universe| {
                [
                    &universe.environments,
                    &universe.mcp_servers,
                    &universe.workspaces,
                ]
                .into_iter()
                .any(|selection| !selection.is_none())
            });
        config.model_call = !session_config.models.is_none();
        config.code_mode = own.code_mode.is_some();
        // Any attached workspace installs the read tools, one with edit the write tools.
        let workspaces = session_config.workspaces.as_ref();
        config.builtin = match workspaces.and_then(harness::WorkspacesConfig::tool_access) {
            None => tools::toolset::BuiltinToolsetConfig::disabled(),
            Some(harness::WorkspaceAccess::Read) => tools::toolset::BuiltinToolsetConfig {
                vfs: tools::toolset::FilesystemToolsetConfig::read_only(),
                ..tools::toolset::BuiltinToolsetConfig::disabled()
            },
            Some(harness::WorkspaceAccess::Edit) => {
                tools::toolset::BuiltinToolsetConfig::workspace()
            }
        };
        if let Some((_, environment_use)) = session_config.machine() {
            let access = environment_use.access;
            config.environment_read = true;
            config.builtin.environment.filesystem = if access.allows_edit() {
                tools::toolset::FilesystemToolsetConfig::workspace_edit()
            } else {
                tools::toolset::FilesystemToolsetConfig::read_only()
            };
            config.builtin.environment.run_process = access.allows_exec();
            config.builtin.environment.continue_process = access.allows_exec();
        }
        if let Some(search) = &own.web_search {
            config.web.search = Some(WebSearchToolConfig::new(
                search.allowed_domains.clone(),
                search.blocked_domains.clone(),
            ));
        }
        config.web.fetch = own.web_fetch;
        if own.timers {
            config.concurrency = tools::concurrency::ConcurrencyToolsetConfig::timer();
        } else if agents.is_some() {
            // An existing assignment's promise remains controllable after the
            // last delegate is disabled. Sleep stays behind the timers grant.
            config.concurrency = tools::concurrency::ConcurrencyToolsetConfig::enabled();
        }
        config
    }

    async fn core_subagent_workflow_tool_declarations(
        &self,
    ) -> Result<Vec<WorkflowToolDeclaration>, AgentApiError> {
        let recipe_bytes = serde_json::to_vec(&temporal_workflow::WorkflowToolRecipeV1 {
            workflow_type: tools::agents::SUBAGENT_WORKFLOW_TYPE.to_owned(),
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
                    tools::agents::SubagentResultEnvelope,
                >())
                .map_err(|error| AgentApiError::internal(error.to_string()))?,
            )
            .await
            .map_err(map_blob_store_error)?;
        // No hard promise deadline: the grant's optional `runTimeoutMs` is pinned
        // per call and enforced inside the execution, so the immutable binding
        // never has to change with the grant. A dead execution is found by the
        // holder's recovery poll, and a dead child by the execution.
        let kinds = [
            tools::agents::SubagentToolKind::Start,
            tools::agents::SubagentToolKind::Assign,
        ];
        let mut declarations = Vec::with_capacity(kinds.len());
        for kind in kinds {
            let completion = WorkflowToolCompletion::Promises {
                reply_schema_ref: Some(reply_schema_ref.clone()),
                deadline_after_ms: None,
                max_promises: 1,
                key_source: WorkflowToolCompletionKeySource::Reply,
            };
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
        let subagents = session_config.delegation().is_some();
        let code_mode = session_config.tools.code_mode.is_some();
        let mut declarations = Vec::new();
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
        validate_code_deadline_for_existing_bindings(&validation_state, session_config)?;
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
                (subagents || !is_core_subagent_binding(binding))
                    && (code_mode
                        || binding.definition.workflow_tool_id.as_str()
                            != tools::code::CODE_EXECUTE_WORKFLOW_TOOL_ID)
            })
            .collect::<Vec<_>>();
        let mut config = Self::session_toolset_config(session_config);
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
        // Questions need someone to answer them. People answer a child in its own
        // session. A lifecycle controller such as a bot does not answer questions.
        let root = match record.as_ref().and_then(|record| record.origin.as_ref()) {
            Some(origin) => self
                .store
                .load_session(&origin.root_session_id)
                .await
                .map_err(map_session_store_error)?,
            None => record.clone(),
        };
        config.ask_user = record
            .as_ref()
            .is_some_and(|record| record.engine == harness::storage::SessionEngine::Core)
            && root.is_some_and(|root| !root.lifecycle_controlled);
        // Every native session, root or child, can rename and read itself, whatever
        // it is granted. External drivers have no session-bound tools.
        config.agent_self = record
            .as_ref()
            .is_some_and(|record| record.engine == harness::storage::SessionEngine::Core);
        enable_concurrency_for_workflow_tools(&mut config, materialized.iter().copied());
        let mut toolset = register_toolset(&config)
            .map_err(|e| AgentApiError::internal(format!("build session tools: {e}")))?;
        register_workflow_tools(&mut toolset, materialized.iter().copied()).map_err(|e| {
            AgentApiError::invalid_request(format!("materialize workflow tools: {e}"))
        })?;
        let inventory = self.mcp_inventory(session_config).await?;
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
                server_id = %server.server_id,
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
            mcp_catalog,
        })
    }
}

/// What every turn's request would refuse, told to the caller while they can still
/// change it: a session prepares its toolset when it starts, and each run its own.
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
            harness::validate_tool_choice_for_tools(tools, config.options.tool_choice.as_ref())
        })
        .map_err(|error| AgentApiError::invalid_request(error.message()))
}

impl SessionPreparationService {
    /// What is attached must be readable, and not only exist.
    pub(super) async fn validate_attached_workspaces(
        &self,
        config: &SessionConfig,
    ) -> Result<(), AgentApiError> {
        let Some(workspaces) = config
            .workspaces
            .as_ref()
            .filter(|workspaces| !workspaces.attached.is_empty())
        else {
            return Ok(());
        };
        let blobs: Arc<dyn BlobStore> = self.store.clone();
        let workspace_store: Arc<dyn VfsWorkspaceStore> = self.store.clone();
        let resolved =
            vfs::resolve_workspace_attachments(blobs, workspace_store, &workspaces.attached)
                .await
                .map_err(map_vfs_catalog_error)?;
        if let Some(link) = resolved.iter().find(|link| !link.is_available()) {
            return Err(AgentApiError::invalid_request(format!(
                "the workspace at {} is unavailable: {}",
                link.path,
                link.unavailable_reason().unwrap_or("unknown reason")
            )));
        }
        Ok(())
    }
}

impl GatewayAgentApi {
    pub(super) fn preparation_service(&self) -> SessionPreparationService {
        SessionPreparationService {
            store: self.store.clone(),
            task_queue: self.task_queue.clone(),
            code_task_queue: self.code_task_queue.clone(),
            model_discovery: Some(self.model_discovery.clone()),
        }
    }
}
