use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use environment_client::{ClientError, DataClient};
use environment_protocol::{
    data::fs::{FileKind, GetMetadataParams},
    paths::EnvironmentPath,
};
use environments::{EnvironmentId, EnvironmentRecord, EnvironmentRegistryError, EnvironmentStore};
use harness::PromiseIdAllocator;
use harness::{
    CoreAgentIoError, CoreAgentTools, PromiseSource, SessionId, ToolBatchOutcome, ToolCallStatus,
    ToolInvocationBatchRequest, ToolInvocationBatchResult, ToolInvocationResult,
    promise_create_effect,
    storage::{BlobEdge, BlobGraphStore, BlobStore, BlobStoreError, SessionStore},
};
use store_pg::PgStore;
use tools::{
    builtin::BuiltinToolRequirements,
    concurrency::{
        AwaitArgs, CancelArgs, DetachArgs, SleepArgs, SleepOutput, cancel_promises_from_runtime,
        cancel_promises_model_visible_text, detach_promises_from_runtime,
        detach_promises_model_visible_text, is_concurrency_tool, sleep_model_visible_text,
    },
    environment::control::{
        EnvironmentActivateArgs, EnvironmentActivateOutput, EnvironmentDeactivateArgs,
        EnvironmentDeactivateOutput, EnvironmentListArgs, EnvironmentListOutput,
        EnvironmentModelView, EnvironmentReadArgs, EnvironmentReadOutput,
        is_environment_control_tool, is_environment_selection_tool,
    },
    environment::jobs::{
        DEFAULT_JOB_OUTPUT_BYTES, JOB_RUN_WORKFLOW_SEMANTIC_TYPE, JOB_RUN_WORKFLOW_TOOL_ID,
        JOB_SUBMIT_WORKFLOW_SEMANTIC_TYPE, JOB_SUBMIT_WORKFLOW_TOOL_ID, JobHandle, JobHandleArg,
        JobReadArgs, JobSubmitExecutionContextV1, ModelJobResult, ModelJobResultSet,
        NormalizeJobResultInput, job_output_read, model_job_error, normalize_job_result,
    },
    environment_protocol::RemoteEnvironmentConnection,
    fs::{AttachedVfsFileSystem, FsPath, FsToolContext},
    limits::ToolLimits,
    runtime::InlineToolRuntime,
    runtime::ToolCatalog,
    subagents::{AgentCallArgs, SubagentExecutionContext, SubagentToolKind},
    workflow_tool::invoke_workflow_tool,
};
use vfs::{ResolvedWorkspaceAttachment, VfsCatalogError, VfsWorkspaceStore};

use crate::{
    credential_injection::EnvironmentCredentialResolver,
    environments::runtime::{
        ActiveEnvironmentBlocker, RuntimeEnvironment, SessionEnvironmentManager,
    },
    subagents::{SubagentChildRuntime, await_spec_from_args},
};

#[derive(Clone)]
pub struct SessionTools {
    blobs: Arc<dyn BlobStore>,
    blob_graph: Option<Arc<dyn BlobGraphStore>>,
    sessions: Option<Arc<dyn SessionStore>>,
    pub(super) subagent_runtime: Option<Arc<dyn SubagentChildRuntime>>,
    workspace_store: Arc<dyn VfsWorkspaceStore>,
    environments: SessionEnvironmentManager,
    environment_store: Option<Arc<dyn EnvironmentStore>>,
    environment_resolver: Option<crate::environments::resolver::EnvironmentResolver>,
    environment_credentials: Option<EnvironmentCredentialResolver>,
    environment_gateway: Option<crate::environments::gateway::EnvironmentGatewayClientConfig>,
}

impl SessionTools {
    pub fn new(blobs: Arc<dyn BlobStore>, workspace_store: Arc<dyn VfsWorkspaceStore>) -> Self {
        let environments = SessionEnvironmentManager::new(blobs.clone());
        Self {
            blobs,
            blob_graph: None,
            sessions: None,
            subagent_runtime: None,
            workspace_store,
            environments,
            environment_store: None,
            environment_resolver: None,
            environment_credentials: None,
            environment_gateway: None,
        }
    }

    pub fn with_environment_store(mut self, environments: Arc<dyn EnvironmentStore>) -> Self {
        self.environment_store = Some(environments);
        self
    }

    /// Session history supplies recorded short aliases independently of active context.
    pub fn with_session_store(mut self, sessions: Arc<dyn SessionStore>) -> Self {
        self.sessions = Some(sessions);
        self
    }

    pub(crate) fn with_environment_resolver(
        mut self,
        resolver: crate::environments::resolver::EnvironmentResolver,
    ) -> Self {
        self.environment_resolver = Some(resolver);
        self
    }

    pub(crate) fn with_environment_credentials(
        mut self,
        credentials: EnvironmentCredentialResolver,
    ) -> Self {
        self.environment_credentials = Some(credentials);
        self
    }

    /// Route environment calls through this deployment's gateway.
    pub fn with_environment_gateway(
        mut self,
        gateway: crate::environments::gateway::EnvironmentGatewayClientConfig,
    ) -> Self {
        if let Some(resolver) = self.environment_resolver.take() {
            self.environment_resolver = Some(resolver.with_gateway(gateway.clone()));
        }
        self.environment_gateway = Some(gateway);
        self
    }

    pub fn with_environment(mut self, environment: RuntimeEnvironment) -> Self {
        self.environments.insert_environment(environment);
        self
    }

    /// Tools over a universe's store, reaching its credential vaults through
    /// HTTP clients of their own; see [`Self::from_pg_store_with_vaults`] to
    /// share a deployment's.
    pub fn from_pg_store(store: Arc<PgStore>) -> Self {
        let vaults = crate::worker::default_vaults(&store);
        Self::from_pg_store_with_vaults(store, vaults)
    }

    pub fn from_pg_store_with_vaults(
        store: Arc<PgStore>,
        vaults: Arc<crate::credential_vaults::CredentialVaults>,
    ) -> Self {
        let blobs: Arc<dyn BlobStore> = store.clone();
        let blob_graph: Arc<dyn BlobGraphStore> = store.clone();
        let workspace_store: Arc<dyn VfsWorkspaceStore> = store.clone();
        let environments: Arc<dyn EnvironmentStore> = store.clone();
        let credentials = EnvironmentCredentialResolver::from_pg_store(store.clone(), vaults);
        let resolver =
            crate::environments::resolver::EnvironmentResolver::from_pg_store(store.clone());
        Self::new(blobs, workspace_store)
            .with_session_store(store)
            .with_blob_graph(blob_graph)
            .with_environment_store(environments)
            .with_environment_resolver(resolver)
            .with_environment_credentials(credentials)
    }

    fn with_blob_graph(mut self, blob_graph: Arc<dyn BlobGraphStore>) -> Self {
        self.blob_graph = Some(blob_graph);
        self
    }

    async fn invoke_concurrency_call(
        &self,
        request: &ToolInvocationBatchRequest,
        call: &harness::ToolInvocationRequest,
        promise_ids: &PromiseIdAllocator,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        match call.tool_id.as_ref().map(|id| id.as_str()) {
            Some(harness::CANCEL_TOOL_ID) => self.invoke_cancel_call(call).await,
            Some(harness::DETACH_TOOL_ID) => self.invoke_detach_call(request.run_id, call).await,
            Some(harness::SLEEP_TOOL_ID) => self.invoke_sleep_call(call, promise_ids).await,
            other => {
                failed_result(
                    self.blobs.as_ref(),
                    call.call_id.clone(),
                    format!("unknown concurrency tool {other:?}"),
                )
                .await
            }
        }
    }

    async fn invoke_agent_list(
        &self,
        request: &harness::ToolInvocationCallRequest,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let call = &request.call;
        let args: tools::agent_list::AgentListArgs = match self.read_tool_args(call).await? {
            Ok(args) => args,
            Err(failed) => return Ok(failed),
        };
        let after = match args.after.map(SessionId::try_new).transpose() {
            Ok(after) => after,
            Err(error) => {
                return failed_result(self.blobs.as_ref(), call.call_id.clone(), error.to_string())
                    .await;
            }
        };
        let sessions = self
            .sessions
            .as_deref()
            .ok_or_else(|| io_error("agent listing requires a session store"))?;
        let result = super::agent_directory::list(
            sessions,
            self.blobs.as_ref(),
            &request.session_id,
            super::agent_directory::OwnGrant::Invocation(
                request.subagents_policy.as_ref(),
                request.environment_policy.as_ref(),
            ),
            after.as_ref(),
        )
        .await
        .map_err(|error| CoreAgentIoError::Retryable {
            message: error.to_string(),
            retry_after: None,
        })?;
        let visible = serde_json::to_string(&result).map_err(io_error)?;
        self.succeeded_tool_result(call, &result, visible).await
    }

    async fn invoke_agent_message(
        &self,
        request: &harness::ToolInvocationCallRequest,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        use tools::agent_message::{AgentMessageArgs, AgentMessageDelivery};
        let call = &request.call;
        let args: AgentMessageArgs = match self.read_tool_args(call).await? {
            Ok(args) => args,
            Err(failed) => return Ok(failed),
        };
        if let Err(error) = args.validate() {
            return failed_result(self.blobs.as_ref(), call.call_id.clone(), error.to_string())
                .await;
        }
        let runtime = self
            .subagent_runtime
            .as_ref()
            .ok_or_else(|| io_error("agent messaging is unavailable on this worker"))?;
        match runtime.send_message(request, &args.to, &args.text).await {
            Ok(receipt) => {
                let timing = match receipt.delivery {
                    AgentMessageDelivery::NextModelStep => "the next model step",
                    AgentMessageDelivery::NextPrompt => "the next explicitly started prompt",
                };
                let text = format!("Message recorded in {} for {timing}.", receipt.session_id);
                self.succeeded_tool_result(call, &receipt, text).await
            }
            Err(error)
                if matches!(
                    error.kind,
                    api::AgentApiErrorKind::Internal | api::AgentApiErrorKind::OperationPending
                ) =>
            {
                Err(CoreAgentIoError::Retryable {
                    message: error.message,
                    retry_after: None,
                })
            }
            Err(error) => {
                failed_result(self.blobs.as_ref(), call.call_id.clone(), error.message).await
            }
        }
    }

    /// Posts a question without waiting. The harness raises it as a
    /// non-blocking interaction from the result's effect.
    async fn invoke_ask_user(
        &self,
        request: &harness::ToolInvocationCallRequest,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let call = &request.call;
        let args: tools::ask_user::AskUserArgs = match self.read_tool_args(call).await? {
            Ok(args) => args,
            Err(failed) => return Ok(failed),
        };
        if let Err(error) = args.validate() {
            return failed_result(self.blobs.as_ref(), call.call_id.clone(), error.to_string())
                .await;
        }
        let output = tools::ask_user::AskUserOutput {
            status: tools::ask_user::AskUserStatus::Posted,
        };
        let mut result = self
            .succeeded_tool_result(call, &output, tools::ask_user::ASK_USER_RECEIPT)
            .await?;
        result.effects.push(args.effect());
        Ok(result)
    }

    async fn invoke_agent_close(
        &self,
        request: &harness::ToolInvocationCallRequest,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        use crate::subagents::{OwnedChildClose, close_owned_child};
        let call = &request.call;
        let args: tools::agent_close::AgentCloseArgs = match self.read_tool_args(call).await? {
            Ok(args) => args,
            Err(failed) => return Ok(failed),
        };
        let child_session_id = match args.validate() {
            Ok(id) => id,
            Err(error) => {
                return failed_result(self.blobs.as_ref(), call.call_id.clone(), error.to_string())
                    .await;
            }
        };
        if request.subagents_policy.is_none() {
            return failed_result(
                self.blobs.as_ref(),
                call.call_id.clone(),
                "agent_close requires the subagents grant",
            )
            .await;
        }
        let sessions = self
            .sessions
            .as_deref()
            .ok_or_else(|| io_error("closing a child requires a session store"))?;
        let runtime = self
            .subagent_runtime
            .as_deref()
            .ok_or_else(|| io_error("closing a child is unavailable on this worker"))?;
        let refusal = match close_owned_child(
            sessions,
            runtime,
            &request.session_id,
            &child_session_id,
        )
        .await
        {
            Ok(OwnedChildClose::Closed) => {
                let output = tools::agent_close::AgentCloseOutput {
                    session_id: child_session_id.as_str().to_owned(),
                };
                let text = format!("Closed child {child_session_id}.");
                return self.succeeded_tool_result(call, &output, text).await;
            }
            Ok(OwnedChildClose::NotOwnedChild) => {
                "child_session_id must identify one of your direct children.".to_owned()
            }
            Ok(OwnedChildClose::AssignmentOutstanding) => format!(
                "child {child_session_id} still has an outstanding assignment. Await or cancel its assignment first, then close it."
            ),
            Err(error)
                if matches!(
                    error.kind,
                    api::AgentApiErrorKind::Internal | api::AgentApiErrorKind::OperationPending
                ) =>
            {
                return Err(CoreAgentIoError::Retryable {
                    message: error.message,
                    retry_after: None,
                });
            }
            Err(error) => error.message,
        };
        failed_result(self.blobs.as_ref(), call.call_id.clone(), refusal).await
    }

    /// Renames the session that owns the call. The target comes from the
    /// trusted request, never the arguments, and the source is always
    /// `agent`. The rename is store metadata: it starts no run and wakes no
    /// wait.
    async fn invoke_session_rename(
        &self,
        request: &harness::ToolInvocationCallRequest,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        use harness::storage::{DisplayNameSource, SessionStoreError};
        use tools::session_rename::{SessionRenameArgs, SessionRenameOutput};
        let call = &request.call;
        let args: SessionRenameArgs = match self.read_tool_args(call).await? {
            Ok(args) => args,
            Err(failed) => return Ok(failed),
        };
        let name = match args.validate() {
            Ok(name) => name.to_owned(),
            Err(error) => {
                return failed_result(self.blobs.as_ref(), call.call_id.clone(), error.to_string())
                    .await;
            }
        };
        let sessions = self
            .sessions
            .as_deref()
            .ok_or_else(|| io_error("renaming a session requires a session store"))?;
        let record = match sessions
            .set_session_display_name(
                &request.session_id,
                Some(name),
                Some(DisplayNameSource::Agent),
            )
            .await
        {
            Ok(record) => record,
            Err(SessionStoreError::SessionNotFound { .. }) => {
                return failed_result(
                    self.blobs.as_ref(),
                    call.call_id.clone(),
                    "this session no longer exists",
                )
                .await;
            }
            Err(error) => {
                return Err(CoreAgentIoError::Retryable {
                    message: format!("rename session: {error}"),
                    retry_after: None,
                });
            }
        };
        let (Some(name), Some(source)) = (record.display_name, record.display_name_source) else {
            return Err(io_error("the renamed session record has no named source"));
        };
        let output = SessionRenameOutput {
            name,
            source: source.as_str().to_owned(),
        };
        // Debug formatting quotes and escapes the name as data.
        let text = format!("Renamed this session to {:?}.", output.name);
        self.succeeded_tool_result(call, &output, text).await
    }

    async fn invoke_cancel_call(
        &self,
        call: &harness::ToolInvocationRequest,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let args: CancelArgs = match self.read_tool_args(call).await? {
            Ok(args) => args,
            Err(failed) => return Ok(failed),
        };
        let result = match cancel_promises_from_runtime(&args, call.promise_control.as_ref()) {
            Ok((output, effects)) => {
                let visible = cancel_promises_model_visible_text(&output);
                let mut result = self.succeeded_tool_result(call, &output, visible).await?;
                result.effects = effects;
                result
            }
            Err(error) => {
                failed_result(self.blobs.as_ref(), call.call_id.clone(), error.to_string()).await?
            }
        };
        Ok(result)
    }

    async fn invoke_detach_call(
        &self,
        run_id: harness::RunId,
        call: &harness::ToolInvocationRequest,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let args: DetachArgs = match self.read_tool_args(call).await? {
            Ok(args) => args,
            Err(failed) => return Ok(failed),
        };
        let result =
            match detach_promises_from_runtime(&args, run_id, call.promise_control.as_ref()) {
                Ok((output, effects)) => {
                    let visible = detach_promises_model_visible_text(&output);
                    let mut result = self.succeeded_tool_result(call, &output, visible).await?;
                    result.effects = effects;
                    result
                }
                Err(error) => {
                    failed_result(self.blobs.as_ref(), call.call_id.clone(), error.to_string())
                        .await?
                }
            };
        Ok(result)
    }

    async fn invoke_sleep_call(
        &self,
        call: &harness::ToolInvocationRequest,
        promise_ids: &PromiseIdAllocator,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let args: SleepArgs = match self.read_tool_args(call).await? {
            Ok(args) => args,
            Err(failed) => return Ok(failed),
        };
        let fire_at_ms = now_unix_ms()?.saturating_add(args.ms);
        let promise_id = promise_ids.allocate();
        let output = SleepOutput {
            promise: promise_id.to_string(),
            fire_at_ms,
        };
        let visible = sleep_model_visible_text(&output, args.ms);
        let mut result = self.succeeded_tool_result(call, &output, visible).await?;
        result.effects = vec![promise_create_effect(
            &promise_id,
            &PromiseSource::Timer { fire_at_ms },
            None,
        )];
        Ok(result)
    }

    /// The wait an `await` call asks for, or that call's failed result when its
    /// request makes no sense.
    async fn prepare_await(
        &self,
        call: &harness::ToolInvocationRequest,
    ) -> Result<Result<harness::AwaitSpec, ToolInvocationResult>, CoreAgentIoError> {
        let args: AwaitArgs = match self.read_tool_args(call).await? {
            Ok(args) => args,
            Err(failed) => return Ok(Err(failed)),
        };
        match await_spec_from_args(args, now_unix_ms()?).map_err(io_error) {
            Ok(spec) => Ok(Ok(spec)),
            Err(error) => {
                failed_result(self.blobs.as_ref(), call.call_id.clone(), error.to_string())
                    .await
                    .map(Err)
            }
        }
    }

    async fn invoke_environment_job_call(
        &self,
        request: &ToolInvocationBatchRequest,
        call: &harness::ToolInvocationRequest,
        environments: &SessionEnvironmentManager,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        match call.tool_id.as_ref().map(|id| id.as_str()) {
            Some("env.job_read") => {
                let args: JobReadArgs = match self.read_tool_args(call).await? {
                    Ok(args) => args,
                    Err(failed) => return Ok(failed),
                };
                let result = self
                    .read_environment_jobs(
                        &request.session_id,
                        request.active_environment_id.as_ref(),
                        request.environment_policy.as_ref(),
                        environments,
                        args.jobs,
                        args.output_bytes,
                        args.after,
                    )
                    .await?;
                self.succeeded_job_read_result(call, result.entries).await
            }
            _ => {
                failed_result(
                    self.blobs.as_ref(),
                    call.call_id.clone(),
                    format!("unknown environment job tool {}", call.tool_name),
                )
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_environment_jobs(
        &self,
        session_id: &SessionId,
        active_environment_id: Option<&EnvironmentId>,
        policy: Option<&harness::EnvironmentsFeature>,
        environments: &SessionEnvironmentManager,
        handles: Vec<JobHandleArg>,
        output_bytes: Option<u64>,
        after: Option<u64>,
    ) -> Result<EnvironmentJobRead, CoreAgentIoError> {
        let output_bytes = output_bytes
            .unwrap_or(DEFAULT_JOB_OUTPUT_BYTES)
            .min(ToolLimits::default().max_model_visible_output_bytes);
        let mut entries = Vec::with_capacity(handles.len());
        for handle in handles {
            let resolved = match resolve_job_handle_arg(active_environment_id, policy, handle) {
                Ok(handle) => handle,
                Err(error) => {
                    entries.push(model_job_error(None, error));
                    continue;
                }
            };
            let environment_id = match EnvironmentId::try_new(resolved.environment_id.clone()) {
                Ok(environment_id) => environment_id,
                Err(error) => {
                    entries.push(model_job_error(
                        Some(resolved),
                        format!("invalid job handle environment_id: {error}"),
                    ));
                    continue;
                }
            };
            // A handle may name a machine other than the active one (a job
            // started before a switch), but only an attached one.
            if !policy.is_some_and(|policy| policy.is_attached(environment_id.as_str())) {
                entries.push(model_job_error(
                    Some(resolved),
                    format!("environment {environment_id} is not attached to this session"),
                ));
                continue;
            }
            let (environment, close_after_read) = if let Some(environment) =
                environments.environment(environment_id.as_str()).cloned()
            {
                (Ok(environment), false)
            } else if let Some(resolver) = self.environment_resolver.as_ref() {
                // The single use gate, as for the active environment.
                let resource = match now_unix_ms().and_then(|now| {
                    i64::try_from(now)
                        .map_err(|_| io_error("current timestamp does not fit in i64"))
                }) {
                    Ok(now) => resolver
                        .resolve_for_connection(&environment_id, now)
                        .await
                        .map_err(RuntimeEnvironmentError::Refused),
                    Err(error) => Err(error.into()),
                };
                (
                    match resource {
                        Ok(resource) => {
                            self.runtime_environment_for_resource(session_id, resource, None)
                                .await
                        }
                        Err(error) => Err(error),
                    },
                    true,
                )
            } else if let Some(store) = self.environment_store.as_ref() {
                (
                    match store.read_environment(&environment_id).await {
                        Ok(resource) => {
                            self.runtime_environment_for_resource(session_id, resource, None)
                                .await
                        }
                        Err(error) => Err(map_environments_error(error).into()),
                    },
                    true,
                )
            } else {
                (
                    Err(io_error("environment store is not configured on this runtime").into()),
                    false,
                )
            };
            let environment = match environment {
                Ok(environment) => environment,
                Err(error) => {
                    entries.push(model_job_error(
                        Some(resolved),
                        format!("environment instance is not reachable: {error}"),
                    ));
                    continue;
                }
            };
            let Some(jobs) = environment.tool_context().jobs.as_ref() else {
                entries.push(model_job_error(
                    Some(resolved),
                    format!("environment does not support durable jobs: {environment_id}"),
                ));
                if close_after_read {
                    environment.close().await;
                }
                continue;
            };
            // The head and the tail of the output, or a page from `after`,
            // within the daemon's read ceiling.
            let budget = jobs.limits().map_or(output_bytes, |limits| {
                output_bytes.min(limits.max_read_bytes)
            });
            match jobs
                .read_jobs(job_output_read(
                    std::slice::from_ref(&resolved.job_id),
                    after,
                    budget,
                ))
                .await
            {
                Ok(response) => {
                    let input =
                        NormalizeJobResultInput::from_entries(Some(resolved), response.jobs);
                    entries.push(
                        normalize_job_result(self.blobs.as_ref(), input)
                            .await
                            .map_err(map_blob_error)?,
                    );
                }
                Err(error) => {
                    entries.push(model_job_error(Some(resolved), error.to_string()));
                }
            }
            if close_after_read {
                environment.close().await;
            }
        }
        Ok(EnvironmentJobRead { entries })
    }

    /// A call's arguments, or its failed result when they do not parse. The model
    /// wrote them, so that is this call's failure and must not touch its siblings.
    /// Only a store that cannot read them is an error.
    /// A failed result for a call whose arguments are not one JSON object, which
    /// no tool may run with. Arguments that cannot be read are left to the
    /// call's own route, which fails only that call.
    async fn refuse_malformed_arguments(
        &self,
        call: &harness::ToolInvocationRequest,
    ) -> Result<Option<ToolInvocationResult>, CoreAgentIoError> {
        let Ok(bytes) = self.blobs.read_bytes(&call.arguments_ref).await else {
            return Ok(None);
        };
        match tools::arguments::malformed_arguments_message(&bytes) {
            Some(message) => failed_result(self.blobs.as_ref(), call.call_id.clone(), message)
                .await
                .map(Some),
            None => Ok(None),
        }
    }

    async fn read_tool_args<T>(
        &self,
        call: &harness::ToolInvocationRequest,
    ) -> Result<Result<T, ToolInvocationResult>, CoreAgentIoError>
    where
        T: serde::de::DeserializeOwned,
    {
        let bytes = self
            .blobs
            .read_bytes(&call.arguments_ref)
            .await
            .map_err(|error| io_error(format!("read tool arguments: {error}")))?;
        match serde_json::from_slice(&bytes) {
            Ok(args) => Ok(Ok(args)),
            Err(error) => failed_result(
                self.blobs.as_ref(),
                call.call_id.clone(),
                format!("invalid JSON tool arguments: {error}"),
            )
            .await
            .map(Err),
        }
    }

    async fn invoke_workflow_tool_call(
        &self,
        request: &ToolInvocationBatchRequest,
        call: &harness::ToolInvocationRequest,
        binding: &harness::WorkflowToolBinding,
        in_flight_count: u32,
        promise_ids: &PromiseIdAllocator,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        if binding.completion.is_promise_bearing()
            && in_flight_count >= harness::MAX_IN_FLIGHT_WORKFLOW_TOOL_INVOCATIONS
        {
            return failed_result(
                self.blobs.as_ref(),
                call.call_id.clone(),
                harness::in_flight_limit_message(&binding.definition.workflow_tool_id),
            )
            .await;
        }
        let is_environment_job_workflow_tool = matches!(
            (
                binding.definition.workflow_tool_id.as_str(),
                binding.definition.semantic_type.as_str()
            ),
            (
                JOB_SUBMIT_WORKFLOW_TOOL_ID,
                JOB_SUBMIT_WORKFLOW_SEMANTIC_TYPE
            ) | (JOB_RUN_WORKFLOW_TOOL_ID, JOB_RUN_WORKFLOW_SEMANTIC_TYPE)
        );
        let subagent_kind = SubagentToolKind::from_binding(
            binding.definition.workflow_tool_id.as_str(),
            binding.definition.semantic_type.as_str(),
        );
        let mut continuing_child = None;
        let execution_context_ref = if is_environment_job_workflow_tool {
            let Some(environment_id) = request.active_environment_id.as_ref() else {
                return failed_result(
                    self.blobs.as_ref(),
                    call.call_id.clone(),
                    format!(
                        "{} requires an active environment",
                        binding.definition.tool.id
                    ),
                )
                .await;
            };
            // Durable job tools are installed for the union of attachment
            // grants; the active attachment decides whether this call may
            // start work, before any workflow invocation is emitted.
            let policy = supplied_environment_policy(request)?;
            let Some(attachment) = policy.attachment(environment_id.as_str()) else {
                return failed_result(
                    self.blobs.as_ref(),
                    call.call_id.clone(),
                    format!("active environment {environment_id} is not attached to this session"),
                )
                .await;
            };
            if !attachment.access.allows_jobs() {
                return failed_result(
                    self.blobs.as_ref(),
                    call.call_id.clone(),
                    format!(
                        "{} requires jobs access on the active environment {environment_id}, which grants {}",
                        binding.definition.tool.id,
                        attachment.access.describe()
                    ),
                )
                .await;
            }
            let context = JobSubmitExecutionContextV1::new(
                environment_id.as_str().to_owned(),
                attachment.working_directory.clone(),
            );
            Some(
                self.blobs
                    .put_bytes(serde_json::to_vec(&context).map_err(io_error)?)
                    .await
                    .map_err(map_blob_error)?,
            )
        } else if subagent_kind.is_some() {
            // The tool dispatch pins the parent's profile and environment grants.
            // Bind its selected target before handing off to the assignment workflow.
            let Some(policy) = request.subagents_policy.as_ref() else {
                return failed_result(
                    self.blobs.as_ref(),
                    call.call_id.clone(),
                    format!(
                        "{} requires the subagents grant",
                        binding.definition.tool.id
                    ),
                )
                .await;
            };
            let args: AgentCallArgs = match self.read_tool_args(call).await? {
                Ok(args) => args,
                Err(failed) => return Ok(failed),
            };
            if let Err(error) = args.validate() {
                return failed_result(self.blobs.as_ref(), call.call_id.clone(), error.to_string())
                    .await;
            }
            let environments = request.environment_policy.as_ref();
            let (name, external) = if let Some(id) = &args.child_session_id {
                let store = self
                    .sessions
                    .as_ref()
                    .ok_or_else(|| io_error("subagent admission requires a session store"))?;
                let child_id = harness::SessionId::try_new(id).map_err(io_error)?;
                let record = store.load_session(&child_id).await.map_err(io_error)?;
                let Some(origin) = record.and_then(|child| {
                    child.origin.filter(|origin| {
                        origin.parent_session_id == request.session_id
                            && child.lifecycle_status
                                != harness::storage::SessionLifecycleStatus::Closed
                    })
                }) else {
                    return failed_result(
                        self.blobs.as_ref(),
                        call.call_id.clone(),
                        "child_session_id must identify an open direct child. A newly spawned child may still be starting. Await its assignment promise for the outcome.",
                    )
                    .await;
                };
                if !origin.agent.permitted_by(policy, environments) {
                    return failed_result(
                        self.blobs.as_ref(),
                        call.call_id.clone(),
                        "child's delegate binding is no longer granted",
                    )
                    .await;
                }
                match origin.agent {
                    harness::storage::SubagentOriginAgent::External { external } => {
                        (external.agent_id.clone(), Some(external))
                    }
                    harness::storage::SubagentOriginAgent::Profile { profile_id, .. } => {
                        (profile_id, None)
                    }
                }
            } else if let Some(external) = args.environment_agent {
                if !policy.environment_agent_allowed(&external.environment_id, environments) {
                    let message = format!(
                        "Environment agent delegation requires an exec or jobs attachment to {} and allowEnvironmentAgents.",
                        external.environment_id
                    );
                    return failed_result(self.blobs.as_ref(), call.call_id.clone(), message).await;
                }
                (external.agent_id.clone(), Some(external))
            } else {
                let name = args.agent.expect("validated native agent target");
                if !policy.agent_allowed(&name) {
                    let allowed = policy
                        .agents
                        .iter()
                        .map(|agent| agent.profile_id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return failed_result(self.blobs.as_ref(), call.call_id.clone(), format!(
                        "agent {name} is not in this session's sub-agent catalog (allowed: {allowed})"
                    )).await;
                }
                (name, None)
            };
            let mut context = SubagentExecutionContext::new(
                request.session_id.as_str().to_owned(),
                request.run_id.as_u64(),
                name,
                policy.limits,
                request
                    .active_environment_id
                    .as_ref()
                    .map(|id| id.as_str().to_owned()),
            );
            context.external_working_directory = external
                .as_ref()
                .and_then(|target| environments?.attachment(&target.environment_id))
                .and_then(|attachment| attachment.working_directory.clone());
            context.external = external;
            continuing_child = args.child_session_id.clone();
            context.child_session_id = args.child_session_id;
            Some(
                self.blobs
                    .put_bytes(serde_json::to_vec(&context).map_err(io_error)?)
                    .await
                    .map_err(map_blob_error)?,
            )
        } else if tools::code::is_code_execution_binding(
            binding.definition.workflow_tool_id.as_str(),
            binding.definition.semantic_type.as_str(),
        ) {
            let Some(policy) = request.code_mode_policy.as_ref() else {
                return failed_result(
                    self.blobs.as_ref(),
                    call.call_id.clone(),
                    "code_execute requires the code mode grant".to_owned(),
                )
                .await;
            };
            if let Err(error) = policy.validate() {
                return failed_result(self.blobs.as_ref(), call.call_id.clone(), error.to_string())
                    .await;
            }
            // Bound encoded arguments before materializing source. A JSON string
            // can use six bytes per source byte when every character is escaped.
            let argument_size = self
                .blobs
                .stat_blob(&call.arguments_ref)
                .await
                .map_err(map_blob_error)?
                .byte_len;
            if argument_size
                > policy
                    .limits
                    .max_source_bytes
                    .saturating_mul(6)
                    .saturating_add(1024)
            {
                return failed_result(
                    self.blobs.as_ref(),
                    call.call_id.clone(),
                    "code_execute arguments exceed the admitted source budget".to_owned(),
                )
                .await;
            }
            let args: tools::code::CodeExecuteArgs = match self.read_tool_args(call).await? {
                Ok(args) => args,
                Err(failed) => return Ok(failed),
            };
            let limits = match args.effective_limits(policy.limits) {
                Ok(limits) => limits,
                Err(error) => {
                    return failed_result(
                        self.blobs.as_ref(),
                        call.call_id.clone(),
                        error.to_string(),
                    )
                    .await;
                }
            };
            if !matches!(binding.completion, harness::WorkflowToolCompletion::Joined { deadline_after_ms: Some(deadline_after_ms), .. }
                if limits.timeout_ms + tools::code::CODE_EXECUTION_OVERHEAD_MS <= deadline_after_ms)
            {
                return failed_result(self.blobs.as_ref(), call.call_id.clone(),
                    "code execution budget exceeds the session's immutable workflow binding deadline".to_owned()).await;
            }
            let source_ref = self
                .blobs
                .put_bytes(args.code.into_bytes())
                .await
                .map_err(map_blob_error)?;
            let context = tools::code::CodeExecutionContextV1 {
                version: tools::code::CodeExecutionContextV1::VERSION,
                parent_session_id: request.session_id.as_str().to_owned(),
                parent_run_id: request.run_id.as_u64(),
                source_ref,
                limits,
                allowed_tools: policy
                    .allowed_tools
                    .as_ref()
                    .map(|names| {
                        names
                            .iter()
                            .filter(|name| {
                                !matches!(
                                    name.as_str(),
                                    tools::code::CODE_EXECUTE_TOOL_NAME | "code.execute"
                                )
                            })
                            .cloned()
                            .map(harness::ToolId::try_new)
                            .collect::<Result<std::collections::BTreeSet<_>, _>>()
                    })
                    .transpose()
                    .map_err(io_error)?,
            };
            context.validate().map_err(io_error)?;
            let context_ref = self
                .blobs
                .put_bytes(serde_json::to_vec(&context).map_err(io_error)?)
                .await
                .map_err(map_blob_error)?;
            harness::storage::record_contains_edges(
                self.blob_graph.as_deref(),
                &context_ref,
                [context.source_ref],
            )
            .await
            .map_err(map_blob_error)?;
            Some(context_ref)
        } else {
            None
        };
        match invoke_workflow_tool(
            self.blobs.as_ref(),
            binding,
            &request.session_id,
            request.run_id,
            request.turn_id,
            request.batch_id,
            call,
            execution_context_ref,
            promise_ids,
            now_unix_ms()?,
        )
        .await
        {
            Ok(mut output) => {
                if subagent_kind == Some(SubagentToolKind::Delegate) {
                    let session_id = match continuing_child {
                        Some(id) => id,
                        None => {
                            let execution = output.output_json["executionId"]
                                .as_str()
                                .ok_or_else(|| io_error("missing subagent execution ID"))?;
                            temporal_workflow::subagent_child_session_id(execution).to_string()
                        }
                    };
                    let mut visible: serde_json::Value =
                        serde_json::from_str(&output.model_visible_text).map_err(io_error)?;
                    output.output_json["session_id"] = serde_json::json!(session_id);
                    visible["session_id"] = serde_json::Value::String(session_id);
                    output.model_visible_text = visible.to_string();
                }
                let mut result = self
                    .succeeded_tool_result(call, &output.output_json, output.model_visible_text)
                    .await?;
                result.effects = output.effects;
                Ok(result)
            }
            Err(error) => {
                failed_result(self.blobs.as_ref(), call.call_id.clone(), error.to_string()).await
            }
        }
    }

    async fn invoke_supplied_workflow_tool_call(
        &self,
        request: &ToolInvocationBatchRequest,
        call: &harness::ToolInvocationRequest,
        successful_siblings: &mut BTreeMap<harness::WorkflowToolId, u32>,
        promise_ids: &PromiseIdAllocator,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let runtime = call
            .workflow_tool
            .as_ref()
            .expect("supplied workflow-tool dispatch requires runtime facts");
        if runtime.version != harness::WorkflowToolCallRuntime::VERSION {
            return failed_result(
                self.blobs.as_ref(),
                call.call_id.clone(),
                format!(
                    "unsupported workflow-tool runtime facts version {}",
                    runtime.version
                ),
            )
            .await;
        }
        let tool_id = runtime.binding.definition.workflow_tool_id.clone();
        let sibling_count = successful_siblings.get(&tool_id).copied().unwrap_or(0);
        let in_flight_count = runtime
            .in_flight_invocation_count
            .saturating_add(sibling_count);
        let result = self
            .invoke_workflow_tool_call(
                request,
                call,
                &runtime.binding,
                in_flight_count,
                promise_ids,
            )
            .await?;
        if result.status == ToolCallStatus::Succeeded {
            successful_siblings.insert(tool_id, sibling_count.saturating_add(1));
        }
        Ok(result)
    }

    async fn succeeded_tool_result<T: serde::Serialize>(
        &self,
        call: &harness::ToolInvocationRequest,
        output: &T,
        visible: impl Into<String>,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let output_ref = self
            .blobs
            .put_bytes(serde_json::to_vec(output).map_err(io_error)?)
            .await
            .map_err(map_blob_error)?;
        let visible = visible.into().into_bytes();
        let output_bytes = visible.len() as u64;
        let visible_ref = self
            .blobs
            .put_bytes(visible)
            .await
            .map_err(map_blob_error)?;
        Ok(ToolInvocationResult {
            attachments: Vec::new(),
            duration_ms: None,
            output_bytes: Some(output_bytes),
            truncated: false,
            call_id: call.call_id.clone(),
            status: ToolCallStatus::Succeeded,
            output_ref: Some(output_ref),
            model_visible_context_entries: vec![ToolInvocationResult::tool_result_context_entry(
                &call.call_id,
                ToolCallStatus::Succeeded,
                visible_ref,
            )],
            error_ref: None,
            effects: Vec::new(),
        })
    }

    async fn succeeded_job_read_result(
        &self,
        call: &harness::ToolInvocationRequest,
        jobs: Vec<ModelJobResult>,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let output = ModelJobResultSet { jobs };
        let output_json = serde_json::to_vec(&output).map_err(io_error)?;
        let output_bytes = output_json.len() as u64;
        let output_ref = self
            .blobs
            .put_bytes(output_json)
            .await
            .map_err(map_blob_error)?;
        let edges = output
            .jobs
            .iter()
            .flat_map(|job| &job.output)
            .filter_map(|segment| {
                segment
                    .blob_ref
                    .clone()
                    .map(|child| BlobEdge::contains(output_ref.clone(), child))
            })
            .collect::<Vec<_>>();
        if !edges.is_empty()
            && let Some(blob_graph) = &self.blob_graph
        {
            blob_graph
                .record_blob_edges(edges)
                .await
                .map_err(map_blob_error)?;
        }
        Ok(ToolInvocationResult {
            attachments: Vec::new(),
            duration_ms: None,
            output_bytes: Some(output_bytes),
            truncated: false,
            call_id: call.call_id.clone(),
            status: ToolCallStatus::Succeeded,
            output_ref: Some(output_ref.clone()),
            model_visible_context_entries: vec![ToolInvocationResult::tool_result_context_entry(
                &call.call_id,
                ToolCallStatus::Succeeded,
                output_ref,
            )],
            error_ref: None,
            effects: Vec::new(),
        })
    }

    async fn invoke_environment_control_call(
        &self,
        request: &ToolInvocationBatchRequest,
        call: &harness::ToolInvocationRequest,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let Some(resolver) = self.environment_resolver.as_ref() else {
            return failed_result(
                self.blobs.as_ref(),
                call.call_id.clone(),
                "environment resolver is not configured on this runtime",
            )
            .await;
        };
        let policy = supplied_environment_policy(request)?;
        let active = request.active_environment_id.as_ref();
        match call.tool_id.as_ref().map(|id| id.as_str()) {
            Some("environment.list") => {
                let _: EnvironmentListArgs = match self.read_tool_args(call).await? {
                    Ok(args) => args,
                    Err(failed) => return Ok(failed),
                };
                let mut environments = Vec::with_capacity(policy.environments.len());
                for attachment in &policy.environments {
                    let environment_id =
                        match EnvironmentId::try_new(attachment.environment_id.clone()) {
                            Ok(id) => id,
                            Err(error) => {
                                return failed_result(
                                    self.blobs.as_ref(),
                                    call.call_id.clone(),
                                    error.to_string(),
                                )
                                .await;
                            }
                        };
                    let record = match resolver.read(&environment_id).await {
                        Ok(record) => Some(record),
                        Err(crate::environments::resolver::EnvironmentResolveError::Store(
                            EnvironmentRegistryError::NotFound { .. },
                        )) => None,
                        Err(error) => {
                            return failed_result(
                                self.blobs.as_ref(),
                                call.call_id.clone(),
                                error.to_string(),
                            )
                            .await;
                        }
                    };
                    environments.push(environment_model_view(
                        attachment,
                        record.as_ref(),
                        active,
                        policy,
                    ));
                }
                let output = EnvironmentListOutput { environments };
                self.succeeded_tool_result(
                    call,
                    &output,
                    serde_json::to_string_pretty(&output).map_err(io_error)?,
                )
                .await
            }
            Some("environment.read") => {
                let args: EnvironmentReadArgs = match self.read_tool_args(call).await? {
                    Ok(args) => args,
                    Err(failed) => return Ok(failed),
                };
                let environment_id = match environment_read_target(args, active, Some(policy)) {
                    Ok(environment_id) => environment_id,
                    Err(EnvironmentReadTargetError::NoActiveEnvironment) => {
                        return failed_structured_result(
                            self.blobs.as_ref(),
                            call.call_id.clone(),
                            "no_active_environment",
                            "No active environment is selected for this session.",
                        )
                        .await;
                    }
                    Err(EnvironmentReadTargetError::InvalidEnvironmentId(message)) => {
                        return failed_result(self.blobs.as_ref(), call.call_id.clone(), message)
                            .await;
                    }
                };
                let Some(attachment) = policy.attachment(environment_id.as_str()) else {
                    return failed_result(
                        self.blobs.as_ref(),
                        call.call_id.clone(),
                        unattached_message(&environment_id, policy),
                    )
                    .await;
                };
                let environment = match resolver.read(&environment_id).await {
                    Ok(environment) => environment,
                    Err(error) => {
                        return failed_result(
                            self.blobs.as_ref(),
                            call.call_id.clone(),
                            error.to_string(),
                        )
                        .await;
                    }
                };
                let view = environment_model_view(attachment, Some(&environment), active, policy);
                let observed = match &self.environment_gateway {
                    Some(gateway) => {
                        crate::environments::sources::observe_environment(
                            resolver,
                            gateway,
                            &environment,
                        )
                        .await
                    }
                    None => None,
                };
                let output = EnvironmentReadOutput::new(view, observed);
                self.succeeded_tool_result(
                    call,
                    &output,
                    serde_json::to_string_pretty(&output).map_err(io_error)?,
                )
                .await
            }
            Some("environment.activate") => {
                let args: EnvironmentActivateArgs = match self.read_tool_args(call).await? {
                    Ok(args) => args,
                    Err(failed) => return Ok(failed),
                };
                let environment_id =
                    match resolve_attached_environment(&args.environment_id, Some(policy)) {
                        Ok(id) => id,
                        Err(error) => {
                            return failed_result(
                                self.blobs.as_ref(),
                                call.call_id.clone(),
                                error.to_string(),
                            )
                            .await;
                        }
                    };
                let Some(attachment) = policy.attachment(environment_id.as_str()) else {
                    return failed_result(
                        self.blobs.as_ref(),
                        call.call_id.clone(),
                        unattached_message(&environment_id, policy),
                    )
                    .await;
                };
                let environment = match resolver.selectable(&environment_id).await {
                    Ok(environment) => environment,
                    Err(error) => {
                        return failed_result(
                            self.blobs.as_ref(),
                            call.call_id.clone(),
                            error.to_string(),
                        )
                        .await;
                    }
                };
                let status = environment.display_status();
                let ready = status == environments::EnvironmentDisplayStatus::Ready;
                let reference = tools::environment::handles::environment_reference(
                    environment.environment_id.as_str(),
                    policy
                        .environments
                        .iter()
                        .map(|attachment| attachment.environment_id.as_str()),
                );
                let output = EnvironmentActivateOutput {
                    environment_id: reference.clone(),
                    active: true,
                    ready,
                    status: status.as_str().to_owned(),
                    access: attachment.access.describe().to_owned(),
                    working_directory: attachment.working_directory.clone(),
                };
                let summary = if ready {
                    format!(
                        "Active environment set to {} (access: {}).",
                        reference,
                        attachment.access.describe()
                    )
                } else {
                    format!(
                        "Active environment set to {} (access: {}; currently {}; availability is checked when an environment tool uses it).",
                        reference,
                        attachment.access.describe(),
                        status
                    )
                };
                let mut result = self.succeeded_tool_result(call, &output, summary).await?;
                result.effects.push(harness::environment_activate_effect(
                    &environment.environment_id,
                ));
                Ok(result)
            }
            Some("environment.deactivate") => {
                let _: EnvironmentDeactivateArgs = match self.read_tool_args(call).await? {
                    Ok(args) => args,
                    Err(failed) => return Ok(failed),
                };
                let output = EnvironmentDeactivateOutput { active: false };
                let mut result = self
                    .succeeded_tool_result(call, &output, "Active environment cleared.")
                    .await?;
                result
                    .effects
                    .push(harness::environment_deactivate_effect());
                Ok(result)
            }
            other => {
                failed_result(
                    self.blobs.as_ref(),
                    call.call_id.clone(),
                    format!("unknown environment control tool {other:?}"),
                )
                .await
            }
        }
    }

    async fn environment_manager_for_session(
        &self,
        request: &ToolInvocationBatchRequest,
    ) -> Result<SessionEnvironmentManager, CoreAgentIoError> {
        let mut environments = self.environments.clone();
        let Some(environment_id) = request.active_environment_id.as_ref() else {
            return Ok(environments);
        };
        let policy = supplied_environment_policy(request)?;
        let Some(attachment) = policy.attachment(environment_id.as_str()) else {
            return Ok(
                environments.with_active_blocker(ActiveEnvironmentBlocker::Unavailable {
                    message: format!(
                        "active environment {environment_id} is not attached to this session"
                    ),
                }),
            );
        };
        let working_directory = attachment.working_directory.as_deref();
        if let Some(environment) = environments.environment(environment_id.as_str()).cloned() {
            if let Some(cwd) = working_directory {
                let environment = environment
                    .with_working_directory(FsPath::new(cwd).map_err(io_error)?)
                    .await
                    .map_err(io_error)?;
                environments.insert_environment(environment);
            }
            return Ok(environments);
        }
        let resource = if let Some(resolver) = self.environment_resolver.as_ref() {
            match resolver
                .resolve_for_connection(
                    environment_id,
                    i64::try_from(now_unix_ms()?)
                        .map_err(|_| io_error("current timestamp does not fit in i64"))?,
                )
                .await
            {
                Ok(resource) => resource,
                Err(crate::environments::resolver::EnvironmentResolveError::Store(
                    environments::EnvironmentRegistryError::Store { message },
                )) => return Err(io_error(message)),
                Err(crate::environments::resolver::EnvironmentResolveError::NotReady {
                    environment_id,
                    reason,
                    ..
                }) => {
                    return Ok(environments.with_active_blocker(
                        ActiveEnvironmentBlocker::NotReady {
                            environment_id,
                            reason,
                        },
                    ));
                }
                Err(error) => {
                    return Ok(environments.with_active_blocker(
                        ActiveEnvironmentBlocker::Unavailable {
                            message: error.to_string(),
                        },
                    ));
                }
            }
        } else {
            let store = self
                .environment_store
                .as_ref()
                .ok_or_else(|| io_error("environment store is not configured on this runtime"))?;
            match store.read_environment(environment_id).await {
                Ok(resource) => resource,
                Err(environments::EnvironmentRegistryError::Store { message }) => {
                    return Err(io_error(message));
                }
                Err(_) => return Ok(environments),
            }
        };
        let environment = match self
            .runtime_environment_for_resource(&request.session_id, resource, working_directory)
            .await
        {
            Ok(environment) => environment,
            Err(error) => return Ok(environments.with_active_blocker(error.into_blocker())),
        };
        environments.insert_environment(environment);
        Ok(environments)
    }

    async fn runtime_environment_for_resource(
        &self,
        session_id: &SessionId,
        resource: EnvironmentRecord,
        working_directory: Option<&str>,
    ) -> Result<RuntimeEnvironment, RuntimeEnvironmentError> {
        let gateway = self
            .environment_gateway
            .as_ref()
            .ok_or_else(|| io_error("environment gateway is not configured on this worker"))?;
        let endpoint = gateway.endpoint_for(
            self.environment_resolver
                .as_ref()
                .map(|resolver| resolver.universe_id())
                .unwrap_or_default(),
            &resource,
        );
        let (client, _) = DataClient::connect_initialized(
            &endpoint,
            gateway.connect_options("lightspeed-temporal-runtime"),
        )
        .await
        .map_err(|error| {
            match crate::environments::resolver::route_refusal_error(&resource, &error) {
                Some(refusal) => RuntimeEnvironmentError::Refused(refusal),
                None => map_environment_client_error(error).into(),
            }
        })?;
        let cwd = match environment_working_directory(&client, working_directory).await {
            Ok(cwd) => cwd,
            Err(error) => {
                let _ = client.close().await;
                return Err(io_error(error).into());
            }
        };
        let remote_connection =
            RemoteEnvironmentConnection::new(client).with_cwd(FsPath::from_environment(cwd));
        let (_fs_context, mut environment_context) =
            remote_connection.clone().into_contexts(self.blobs.clone());
        if let Some(credentials) = &self.environment_credentials {
            environment_context =
                credentials.wrap_context(environment_context, resource.environment_id.clone());
        }
        let environment_context =
            environment_context.with_session_id(session_id.as_str().to_owned());
        Ok(
            RuntimeEnvironment::from_resource(resource, environment_context)
                .with_remote_connection(remote_connection),
        )
    }

    async fn runtime_for_domains(
        &self,
        attachments: Vec<ResolvedWorkspaceAttachment>,
        environments: &SessionEnvironmentManager,
        active_environment_id: Option<&EnvironmentId>,
        vfs_working_directory: Option<&str>,
    ) -> Result<InlineToolRuntime, CoreAgentIoError> {
        let vfs = if attachments.is_empty() {
            None
        } else {
            let fs = AttachedVfsFileSystem::new(
                self.blobs.clone(),
                self.workspace_store.clone(),
                attachments.clone(),
            )
            .map_err(io_error)?
            .with_blob_graph(self.blob_graph.clone());
            let cwd = FsPath::new(vfs_working_directory.unwrap_or("/")).map_err(io_error)?;
            let metadata = tools::fs::FileSystem::get_metadata(&fs, &cwd)
                .await
                .map_err(io_error)?;
            if !metadata.is_directory {
                return Err(io_error(format!(
                    "VFS working directory is not a directory: {cwd}"
                )));
            }
            Some(FsToolContext::new(Arc::new(fs), self.blobs.clone()).with_cwd(cwd))
        };
        let environment =
            active_environment_id.and_then(|id| environments.active_tool_context(id.as_str()));
        let mut runtime = InlineToolRuntime::with_contexts_and_blob_store(
            vfs,
            environment,
            self.blobs.clone(),
            ToolLimits::default(),
            ToolCatalog::new(),
        )
        .with_vfs_attachments(attachments);
        if let Some(graph) = &self.blob_graph {
            runtime = runtime.with_blob_graph(graph.clone());
        }
        Ok(runtime)
    }

    async fn with_recorded_content(
        &self,
        runtime: InlineToolRuntime,
        request: &ToolInvocationBatchRequest,
    ) -> Result<InlineToolRuntime, CoreAgentIoError> {
        let runtime = runtime.with_call_scope(request);
        // Process, read, and control calls do not need historical alias lookup.
        if !request.calls.iter().any(|call| {
            call.tool_id.as_ref().is_some_and(|id| {
                matches!(
                    id.as_str(),
                    "blob.info"
                        | "blob.read"
                        | "blob.put"
                        | "vfs.write_file"
                        | "env.write_file"
                        | "vfs.reference"
                        | "env.reference"
                )
            })
        }) {
            return Ok(runtime);
        }
        let Some(sessions) = &self.sessions else {
            return Ok(runtime);
        };
        let attachments = super::session_content::recorded_content_attachments(
            sessions.as_ref(),
            &request.session_id,
        )
        .await?;
        let mut resolver =
            tools::content::ContentResolver::new(self.blobs.clone()).with_attachments(attachments);
        if let Some(graph) = &self.blob_graph {
            resolver = resolver.with_blob_graph(graph.clone());
        }
        Ok(runtime.with_content_resolver(resolver))
    }
}

struct EnvironmentJobRead {
    entries: Vec<ModelJobResult>,
}

/// One attached environment as the model sees it: the attachment's grant
/// joined with the registry record, which may be missing.
fn environment_model_view(
    attachment: &harness::EnvironmentAttachment,
    environment: Option<&EnvironmentRecord>,
    active: Option<&EnvironmentId>,
    policy: &harness::EnvironmentsFeature,
) -> EnvironmentModelView {
    EnvironmentModelView {
        environment_id: tools::environment::handles::environment_reference(
            &attachment.environment_id,
            policy
                .environments
                .iter()
                .map(|attachment| attachment.environment_id.as_str()),
        ),
        display_name: environment.and_then(|environment| environment.display_name.clone()),
        status: environment.map(|environment| environment.display_status().as_str().to_owned()),
        access: attachment.access.describe().to_owned(),
        default: attachment.default,
        working_directory: attachment.working_directory.clone(),
        active: active.is_some_and(|active| active.as_str() == attachment.environment_id),
        status_message: environment.and_then(environment_status_message),
    }
}

/// What the model should know about an environment that is not ready: a
/// powered-down target wakes when a tool uses it, a disconnected daemon may
/// come back, and a failed environment says why.
fn environment_status_message(environment: &EnvironmentRecord) -> Option<String> {
    use environments::EnvironmentDisplayStatus as Status;
    match environment.display_status() {
        status @ (Status::Paused | Status::Suspended | Status::Stopped) => Some(format!(
            "Environment is {status}. Tools that use it wake it and wait until it is ready."
        )),
        Status::Away => Some(
            match environment.registered() {
                Some(source) if source.awaits_daemon() => {
                    "No daemon has registered for this environment yet; tools wait up to two minutes for one."
                }
                Some(source)
                    if source.identity_mode == environments::RegisteredIdentityMode::Persistent =>
                {
                    "The daemon is disconnected; tools wait up to two minutes for it to reconnect."
                }
                _ => "The daemon is disconnected.",
            }
            .to_owned(),
        ),
        Status::Failed => environment.state_message.clone(),
        _ => None,
    }
}

fn unattached_message(
    environment_id: &EnvironmentId,
    policy: &harness::EnvironmentsFeature,
) -> String {
    let attached = policy
        .environments
        .iter()
        .map(|attachment| attachment.environment_id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if attached.is_empty() {
        format!(
            "environment {environment_id} is not attached to this session (no environments are attached)"
        )
    } else {
        format!(
            "environment {environment_id} is not attached to this session (attached: {attached})"
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum EnvironmentReadTargetError {
    NoActiveEnvironment,
    InvalidEnvironmentId(String),
}

fn resolve_attached_environment(
    reference: &str,
    policy: Option<&harness::EnvironmentsFeature>,
) -> Result<EnvironmentId, String> {
    tools::environment::handles::resolve_environment_reference(
        reference,
        policy
            .into_iter()
            .flat_map(|policy| policy.environments.iter())
            .map(|attachment| attachment.environment_id.as_str()),
    )
    .map_err(|error| error.to_string())
}

fn environment_read_target(
    args: EnvironmentReadArgs,
    active: Option<&EnvironmentId>,
    policy: Option<&harness::EnvironmentsFeature>,
) -> Result<EnvironmentId, EnvironmentReadTargetError> {
    match args.environment_id {
        Some(environment_id) => resolve_attached_environment(&environment_id, policy)
            .map_err(EnvironmentReadTargetError::InvalidEnvironmentId),
        None => active
            .cloned()
            .ok_or(EnvironmentReadTargetError::NoActiveEnvironment),
    }
}

/// Reject operations the active attachment does not grant before
/// connecting to or waking a machine. Tools are installed for the union of
/// attachment grants, so this is where the active machine's own access
/// applies. Without an active environment the environment-required path
/// reports that instead.
fn environment_tool_denial(
    policy: Option<&harness::EnvironmentsFeature>,
    active: Option<&EnvironmentId>,
    call: &harness::ToolInvocationRequest,
) -> Option<String> {
    let id = call.tool_id.as_ref()?.as_str();
    let required = match id {
        "env.read_file" | "env.reference" | "env.grep" | "env.glob" | "env.list_dir"
        | "vfs.capture" => harness::EnvironmentAccess::Read,
        "env.write_file" | "env.edit_file" | "env.apply_patch" | "vfs.materialize" => {
            harness::EnvironmentAccess::Edit
        }
        "env.run_process" | "env.continue_process" => harness::EnvironmentAccess::Exec,
        _ => return None,
    };
    let active = active?;
    match policy.and_then(|policy| policy.attachment(active.as_str())) {
        None => Some(format!(
            "active environment {active} is not attached to this session"
        )),
        Some(attachment) if attachment.access >= required => None,
        Some(attachment) => Some(format!(
            "{} requires {} access on the active environment {active}, which grants {}",
            call.tool_name,
            match required {
                harness::EnvironmentAccess::Read => "read",
                harness::EnvironmentAccess::Edit => "edit",
                harness::EnvironmentAccess::Exec => "exec",
                harness::EnvironmentAccess::Jobs => "jobs",
            },
            attachment.access.describe()
        )),
    }
}

fn supplied_environment_policy(
    request: &ToolInvocationBatchRequest,
) -> Result<&harness::EnvironmentsFeature, CoreAgentIoError> {
    request
        .environment_policy
        .as_ref()
        .ok_or_else(|| io_error("environment grant is missing from the batch request"))
}

/// The session's working directory in the environment: the attachment's
/// configured one, else the daemon's `defaultCwd`. It must be a directory,
/// a symlink to one inside the fs root included; a daemon without the
/// filesystem family cannot be asked, so its directory is taken as given.
async fn environment_working_directory(
    client: &DataClient,
    configured: Option<&str>,
) -> Result<EnvironmentPath, String> {
    let initialized = client.initialize_response();
    let cwd = match configured {
        Some(value) => {
            environment_client::paths::absolute(value, initialized.platform.path_convention)
                .map_err(|error| format!("environment working directory {value}: {error}"))?
        }
        None => initialized.default_cwd.clone(),
    };
    if initialized.capabilities.filesystem.is_none() {
        return Ok(cwd);
    }
    let response = client
        .get_metadata(&GetMetadataParams {
            path: cwd.clone(),
            follow_symlinks: true,
        })
        .await
        .map_err(|error| format!("working directory {}: {error}", cwd.as_str()))?;
    if response.metadata.kind != FileKind::Directory {
        return Err(format!(
            "working directory is not a directory: {}",
            cwd.as_str()
        ));
    }
    Ok(cwd)
}

#[async_trait]
impl CoreAgentTools for SessionTools {
    /// Run the calls that must commit together: workflow-tool calls, which only
    /// build effects here, and `await`. The workflow runs every other call on the
    /// per-call path first, so nothing this does has an external effect until the
    /// results commit.
    async fn invoke_batch(
        &self,
        request: ToolInvocationBatchRequest,
    ) -> Result<ToolBatchOutcome, CoreAgentIoError> {
        let completed = |results| {
            ToolBatchOutcome::completed(ToolInvocationBatchResult {
                run_id: request.run_id,
                turn_id: request.turn_id,
                batch_id: request.batch_id,
                results,
            })
        };
        let (await_calls, calls): (Vec<_>, Vec<_>) = request.calls.iter().partition(|call| {
            call.tool_id
                .as_ref()
                .is_some_and(|id| id.as_str() == harness::AWAIT_TOOL_ID)
        });
        let mut results = Vec::with_capacity(request.calls.len());
        if await_calls.len() > 1 {
            for call in &request.calls {
                results.push(
                    failed_result(
                        self.blobs.as_ref(),
                        call.call_id.clone(),
                        "a tool batch may contain at most one await call",
                    )
                    .await?,
                );
            }
            return Ok(completed(results));
        }
        // One allocator per dispatch: every promise this batch's calls mint
        // is numbered from the harness's base, whichever call draws first.
        let promise_ids = PromiseIdAllocator::new(request.promise_id_base);
        let mut successful_workflow_siblings = BTreeMap::new();
        for call in calls {
            if let Some(failed) = self.refuse_malformed_arguments(call).await? {
                results.push(failed);
                continue;
            }
            results.push(if call.workflow_tool.is_some() {
                self.invoke_supplied_workflow_tool_call(
                    &request,
                    call,
                    &mut successful_workflow_siblings,
                    &promise_ids,
                )
                .await?
            } else {
                failed_result(
                    self.blobs.as_ref(),
                    call.call_id.clone(),
                    "this tool call runs on the per-call path, not in a batch",
                )
                .await?
            });
        }
        let Some(call) = await_calls.first() else {
            return Ok(completed(results));
        };
        if let Some(failed) = self.refuse_malformed_arguments(call).await? {
            results.push(failed);
            return Ok(completed(results));
        }
        // The siblings above have finished, so an error from here on must not take
        // their results with it.
        Ok(match self.prepare_await(call).await {
            Ok(Ok(spec)) => ToolBatchOutcome::Parked {
                batch_id: request.batch_id,
                call_id: call.call_id.clone(),
                completed_results: results,
                spec,
            },
            Ok(Err(failed)) => {
                results.push(failed);
                completed(results)
            }
            Err(error) => {
                results.push(
                    failed_result(self.blobs.as_ref(), call.call_id.clone(), error.to_string())
                        .await?,
                );
                completed(results)
            }
        })
    }

    async fn invoke_call(
        &self,
        request: harness::ToolInvocationCallRequest,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        match self.invoke_call_execution(request).await? {
            ToolCallExecution::Completed(result) => Ok(result),
            ToolCallExecution::EnvironmentNotReady {
                call_id,
                environment_id,
                reason,
            } => {
                failed_result(
                    self.blobs.as_ref(),
                    call_id,
                    active_environment_blocker_message(&ActiveEnvironmentBlocker::NotReady {
                        environment_id,
                        reason,
                    }),
                )
                .await
            }
        }
    }
}

/// Outcome of executing one call on the hosted per-call path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolCallExecution {
    Completed(ToolInvocationResult),
    /// The call did not execute because the session's active environment is
    /// provisioning, waking, booting, or its daemon is reconnecting. The
    /// workflow waits for readiness and re-dispatches the same call.
    EnvironmentNotReady {
        call_id: harness::ToolCallId,
        environment_id: String,
        reason: environments::EnvironmentWaitReason,
    },
}

/// A session-owned code tool call can prepare a wait without parking the model's
/// outer tool batch. The owning workflow retains this wait on its code tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodeToolCallExecution {
    Completed(ToolInvocationResult),
    Deferred(harness::AwaitSpec),
    EnvironmentNotReady { environment_id: String },
}

impl SessionTools {
    /// Execute a separately admitted call using the same policy and argument
    /// preparation as model calls. Parent run/turn/batch IDs are provenance;
    /// the canonical code tool call ID identifies this invocation independently.
    pub async fn invoke_code_tool_call_execution(
        &self,
        request: harness::ToolInvocationCallRequest,
    ) -> Result<CodeToolCallExecution, CoreAgentIoError> {
        let call = &request.call;
        if let Some(message) = environment_tool_denial(
            request.environment_policy.as_ref(),
            request.active_environment_id.as_ref(),
            call,
        ) {
            return failed_result(self.blobs.as_ref(), call.call_id.clone(), message)
                .await
                .map(CodeToolCallExecution::Completed);
        }
        if call.workflow_tool.is_some() {
            let promise_ids = PromiseIdAllocator::new(request.promise_id_base);
            let batch = request.into_batch_request();
            return self
                .invoke_supplied_workflow_tool_call(
                    &batch,
                    &batch.calls[0],
                    &mut BTreeMap::new(),
                    &promise_ids,
                )
                .await
                .map(CodeToolCallExecution::Completed);
        }
        if call
            .tool_id
            .as_ref()
            .is_some_and(|id| id.as_str() == harness::AWAIT_TOOL_ID)
        {
            return Ok(match self.prepare_await(call).await? {
                Ok(spec) => CodeToolCallExecution::Deferred(spec),
                Err(failed) => CodeToolCallExecution::Completed(failed),
            });
        }
        Ok(match self.invoke_call_execution(request).await? {
            ToolCallExecution::Completed(result) => CodeToolCallExecution::Completed(result),
            ToolCallExecution::EnvironmentNotReady { environment_id, .. } => {
                CodeToolCallExecution::EnvironmentNotReady { environment_id }
            }
        })
    }

    /// Per-call execution that distinguishes "did not run because the active
    /// environment is not ready yet" from ordinary results, so the workflow
    /// can wait outside the tool activity's tight class deadline.
    pub async fn invoke_call_execution(
        &self,
        request: harness::ToolInvocationCallRequest,
    ) -> Result<ToolCallExecution, CoreAgentIoError> {
        let call = request.call.clone();
        if let Some(message) = environment_tool_denial(
            request.environment_policy.as_ref(),
            request.active_environment_id.as_ref(),
            &call,
        ) {
            return failed_result(self.blobs.as_ref(), call.call_id, message)
                .await
                .map(ToolCallExecution::Completed);
        }
        // These never arrive here: the workflow sends them to the batch activity
        // once every other call of their batch has finished.
        if call.workflow_tool.is_some()
            || call
                .tool_id
                .as_ref()
                .is_some_and(|id| id.as_str() == harness::AWAIT_TOOL_ID)
        {
            return failed_result(
                self.blobs.as_ref(),
                call.call_id,
                "this tool call requires batch-unit execution",
            )
            .await
            .map(ToolCallExecution::Completed);
        }
        if let Some(message) = per_call_batch_rule_violation(&request) {
            return failed_result(self.blobs.as_ref(), call.call_id, message)
                .await
                .map(ToolCallExecution::Completed);
        }
        if call
            .tool_id
            .as_ref()
            .is_some_and(|id| id.as_str() == tools::agent_list::AGENT_LIST_TOOL_ID)
        {
            return self
                .invoke_agent_list(&request)
                .await
                .map(ToolCallExecution::Completed);
        }
        if call
            .tool_id
            .as_ref()
            .is_some_and(|id| id.as_str() == tools::agent_message::AGENT_MESSAGE_TOOL_ID)
        {
            return self
                .invoke_agent_message(&request)
                .await
                .map(ToolCallExecution::Completed);
        }
        if call
            .tool_id
            .as_ref()
            .is_some_and(|id| id.as_str() == tools::ask_user::ASK_USER_TOOL_ID)
        {
            return self
                .invoke_ask_user(&request)
                .await
                .map(ToolCallExecution::Completed);
        }
        if call
            .tool_id
            .as_ref()
            .is_some_and(|id| id.as_str() == tools::agent_close::AGENT_CLOSE_TOOL_ID)
        {
            return self
                .invoke_agent_close(&request)
                .await
                .map(ToolCallExecution::Completed);
        }
        if call
            .tool_id
            .as_ref()
            .is_some_and(|id| id.as_str() == tools::session_rename::SESSION_RENAME_TOOL_ID)
        {
            return self
                .invoke_session_rename(&request)
                .await
                .map(ToolCallExecution::Completed);
        }
        let batch_request = request.into_batch_request();
        if call.tool_id.as_ref().is_some_and(is_concurrency_tool) {
            // A per-call dispatch owns exactly one promise slot.
            let promise_ids = PromiseIdAllocator::new(batch_request.promise_id_base);
            return self
                .invoke_concurrency_call(&batch_request, &call, &promise_ids)
                .await
                .map(ToolCallExecution::Completed);
        }
        if call
            .tool_id
            .as_ref()
            .is_some_and(is_environment_control_tool)
        {
            return self
                .invoke_environment_control_call(&batch_request, &call)
                .await
                .map(ToolCallExecution::Completed);
        }
        let is_job_call = call
            .tool_id
            .as_ref()
            .is_some_and(|id| id.as_str() == "env.job_read");
        let is_vfs_call = call
            .tool_id
            .as_ref()
            .is_some_and(|id| BuiltinToolRequirements::for_id(id).vfs);
        let is_environment_call = call
            .tool_id
            .as_ref()
            .is_some_and(|id| BuiltinToolRequirements::for_id(id).active_environment);
        let environments = if is_environment_call || is_job_call {
            let environments = self.environment_manager_for_session(&batch_request).await?;
            match environments.active_blocker() {
                Some(ActiveEnvironmentBlocker::NotReady {
                    environment_id,
                    reason,
                }) => {
                    return Ok(ToolCallExecution::EnvironmentNotReady {
                        call_id: call.call_id,
                        environment_id: environment_id.clone(),
                        reason: *reason,
                    });
                }
                Some(blocker @ ActiveEnvironmentBlocker::Unavailable { .. }) => {
                    return failed_result(
                        self.blobs.as_ref(),
                        call.call_id,
                        active_environment_blocker_message(blocker),
                    )
                    .await
                    .map(ToolCallExecution::Completed);
                }
                None => {}
            }
            environments
        } else {
            SessionEnvironmentManager::new(self.blobs.clone())
        };
        if is_job_call {
            let outcome = self
                .invoke_environment_job_call(&batch_request, &call, &environments)
                .await
                .map(ToolCallExecution::Completed);
            environments.close().await;
            return outcome;
        }
        let attachments = if is_vfs_call {
            vfs::resolve_workspace_attachments(
                self.blobs.clone(),
                self.workspace_store.clone(),
                &batch_request.workspace_attachments,
            )
            .await
            .map_err(map_catalog_error)?
        } else {
            Vec::new()
        };
        let outcome = async {
            let runtime = self
                .runtime_for_domains(
                    attachments,
                    &environments,
                    batch_request.active_environment_id.as_ref(),
                    batch_request.vfs_working_directory.as_deref(),
                )
                .await?;
            let runtime = self.with_recorded_content(runtime, &batch_request).await?;
            runtime
                .invoke_call(&call)
                .await
                .map(ToolCallExecution::Completed)
        }
        .await;
        environments.close().await;
        outcome
    }
}

impl SessionTools {
    /// Poll the registry (and probe the route) until the environment is
    /// ready for use, terminally unusable, or `deadline` passes. `heartbeat` is
    /// invoked on every poll so the hosting activity stays alive.
    pub async fn await_environment_ready<F: std::future::Future<Output = ()>>(
        &self,
        request: &temporal_workflow::AwaitEnvironmentReadyActivityRequest,
        deadline: tokio::time::Instant,
        heartbeat: impl Fn() -> F,
    ) -> temporal_workflow::AwaitEnvironmentReadyActivityResult {
        use temporal_workflow::AwaitEnvironmentReadyActivityResult as Outcome;
        let Some(resolver) = self.environment_resolver.as_ref() else {
            return Outcome::Failed {
                message: "environment resolver is not configured on this worker".to_owned(),
            };
        };
        let environment_id = match EnvironmentId::try_new(request.environment_id.clone()) {
            Ok(id) => id,
            Err(error) => {
                return Outcome::Failed {
                    message: format!("invalid environment id: {error}"),
                };
            }
        };
        let mut last_status;
        // A `disconnected` route refusal carries no bound of its own (the row
        // still reads connected), so consecutive ones are bounded here; once
        // the row records the disconnect the gate's own bound applies.
        let mut disconnected_since: Option<tokio::time::Instant> = None;
        loop {
            heartbeat().await;
            let now = i64::try_from(now_unix_ms().unwrap_or_default()).unwrap_or(i64::MAX);
            let poll = match resolver.ready_for_use(&environment_id, now).await {
                Ok(_) => return Outcome::Ready,
                Err(crate::environments::resolver::EnvironmentResolveError::NotReady {
                    reason,
                    retry_after_ms,
                    until_ms,
                    ..
                }) => {
                    last_status = reason.as_str().to_owned();
                    if reason == environments::EnvironmentWaitReason::Disconnected
                        && until_ms.is_none()
                    {
                        let since =
                            *disconnected_since.get_or_insert_with(tokio::time::Instant::now);
                        if since.elapsed() >= REGISTERED_RECONNECT_WAIT {
                            return Outcome::Failed {
                                message: format!(
                                    "environment {environment_id}: the daemon did not reconnect within {} seconds",
                                    REGISTERED_RECONNECT_WAIT.as_secs()
                                ),
                            };
                        }
                    } else {
                        disconnected_since = None;
                    }
                    std::time::Duration::from_millis(retry_after_ms)
                        .clamp(ENVIRONMENT_RETRY_AFTER_MIN, ENVIRONMENT_RETRY_AFTER_MAX)
                }
                Err(crate::environments::resolver::EnvironmentResolveError::Unreachable {
                    status,
                    ..
                }) => {
                    // The dial failed without a typed refusal: a gateway
                    // restart, a provider 5xx, or a daemon that has not yet
                    // missed its heartbeat. Keep polling until the deadline.
                    disconnected_since = None;
                    last_status = status;
                    temporal_workflow::ENVIRONMENT_READY_POLL_INTERVAL
                }
                Err(crate::environments::resolver::EnvironmentResolveError::Store(
                    environments::EnvironmentRegistryError::Store { message },
                )) => {
                    // Transient store trouble: keep polling.
                    disconnected_since = None;
                    last_status = format!("store error: {message}");
                    temporal_workflow::ENVIRONMENT_READY_POLL_INTERVAL
                }
                Err(error) => {
                    return Outcome::Failed {
                        message: error.to_string(),
                    };
                }
            };
            if tokio::time::Instant::now() >= deadline {
                return Outcome::TimedOut { last_status };
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::time::sleep(poll.min(remaining)).await;
        }
    }
}

/// Bounds on a not-ready wait's `Retry-After` between readiness polls.
const ENVIRONMENT_RETRY_AFTER_MIN: std::time::Duration = std::time::Duration::from_millis(250);
const ENVIRONMENT_RETRY_AFTER_MAX: std::time::Duration = std::time::Duration::from_secs(10);
/// How long consecutive `disconnected` route refusals of a persistent
/// daemon may last before the wait fails; an ephemeral daemon's refusal is
/// already terminal.
const REGISTERED_RECONNECT_WAIT: std::time::Duration =
    std::time::Duration::from_millis(environments::REGISTERED_RECONNECT_WAIT_MS.unsigned_abs());

/// Model-facing text for a call that cannot use the active environment.
/// A job handle names the session's active environment unless the model
/// says otherwise: `job_submit` and `job_run` only ever start jobs there,
/// so the common read needs just the job id.
fn resolve_job_handle_arg(
    active_environment_id: Option<&EnvironmentId>,
    policy: Option<&harness::EnvironmentsFeature>,
    handle: JobHandleArg,
) -> Result<JobHandle, String> {
    let environment_id = match handle.environment_id {
        Some(environment_id) => resolve_attached_environment(&environment_id, policy)?,
        None => active_environment_id.cloned().ok_or_else(|| {
            "job handle omits environment_id and the session has no active environment".to_owned()
        })?,
    };
    Ok(JobHandle {
        environment_id: environment_id.as_str().to_owned(),
        job_id: handle.job_id,
    })
}

fn active_environment_blocker_message(blocker: &ActiveEnvironmentBlocker) -> String {
    match blocker {
        ActiveEnvironmentBlocker::NotReady {
            environment_id,
            reason,
        } => format!(
            "active environment {environment_id} is not reachable yet ({reason}); retry once it is ready"
        ),
        ActiveEnvironmentBlocker::Unavailable { message } => {
            format!("active environment is unavailable: {message}")
        }
    }
}

/// Cross-call batch rules evaluated from the siblings' tool identities. Only the
/// calls participating in a violation fail; unrelated siblings execute
/// normally.
fn per_call_batch_rule_violation(
    request: &harness::ToolInvocationCallRequest,
) -> Option<&'static str> {
    let call = &request.call;
    let is_env_dependent = |tool_id: Option<&harness::ToolId>| {
        tool_id.is_some_and(|id| BuiltinToolRequirements::for_id(id).active_environment)
    };
    let sibling_selection = request
        .sibling_tool_ids
        .iter()
        .any(is_environment_selection_tool);
    if call
        .tool_id
        .as_ref()
        .is_some_and(is_environment_selection_tool)
        && (sibling_selection
            || request
                .sibling_tool_ids
                .iter()
                .any(|sibling| is_env_dependent(Some(sibling))))
    {
        return Some(
            "environment activation/deactivation cannot share a batch with another selection or an environment-dependent tool",
        );
    }
    if is_env_dependent(call.tool_id.as_ref()) && sibling_selection {
        return Some(
            "environment activation/deactivation cannot share a batch with another selection or an environment-dependent tool",
        );
    }
    None
}

async fn failed_result(
    blobs: &dyn BlobStore,
    call_id: harness::ToolCallId,
    message: impl Into<String>,
) -> Result<ToolInvocationResult, CoreAgentIoError> {
    failed_result_bytes(blobs, call_id, message.into().into_bytes()).await
}

async fn failed_structured_result(
    blobs: &dyn BlobStore,
    call_id: harness::ToolCallId,
    code: &str,
    message: &str,
) -> Result<ToolInvocationResult, CoreAgentIoError> {
    let bytes = serde_json::to_vec(&serde_json::json!({
        "code": code,
        "message": message,
    }))
    .map_err(io_error)?;
    failed_result_bytes(blobs, call_id, bytes).await
}

async fn failed_result_bytes(
    blobs: &dyn BlobStore,
    call_id: harness::ToolCallId,
    bytes: Vec<u8>,
) -> Result<ToolInvocationResult, CoreAgentIoError> {
    let error_ref = blobs.put_bytes(bytes).await.map_err(map_blob_error)?;
    Ok(ToolInvocationResult {
        attachments: Vec::new(),
        duration_ms: None,
        output_bytes: None,
        truncated: false,
        call_id: call_id.clone(),
        status: ToolCallStatus::Failed,
        output_ref: None,
        model_visible_context_entries: vec![ToolInvocationResult::tool_result_context_entry(
            &call_id,
            ToolCallStatus::Failed,
            error_ref.clone(),
        )],
        error_ref: Some(error_ref),
        effects: Vec::new(),
    })
}

fn map_catalog_error(error: VfsCatalogError) -> CoreAgentIoError {
    io_error(format!("load VFS mounts: {error}"))
}

fn map_environments_error(error: EnvironmentRegistryError) -> CoreAgentIoError {
    io_error(format!("load session environment bindings: {error}"))
}

fn map_environment_client_error(error: ClientError) -> CoreAgentIoError {
    io_error(format!("environment data-plane call failed: {error}"))
}

/// Why an environment record did not become a runtime environment.
#[derive(Debug)]
enum RuntimeEnvironmentError {
    /// The use gate or a typed data-route refusal answered.
    Refused(crate::environments::resolver::EnvironmentResolveError),
    Failed(CoreAgentIoError),
}

impl RuntimeEnvironmentError {
    /// A wait keeps the call for re-dispatch; anything else fails it.
    fn into_blocker(self) -> ActiveEnvironmentBlocker {
        match self {
            Self::Refused(crate::environments::resolver::EnvironmentResolveError::NotReady {
                environment_id,
                reason,
                ..
            }) => ActiveEnvironmentBlocker::NotReady {
                environment_id,
                reason,
            },
            other => ActiveEnvironmentBlocker::Unavailable {
                message: other.to_string(),
            },
        }
    }
}

impl From<CoreAgentIoError> for RuntimeEnvironmentError {
    fn from(error: CoreAgentIoError) -> Self {
        Self::Failed(error)
    }
}

impl std::fmt::Display for RuntimeEnvironmentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(error) => error.fmt(formatter),
            Self::Failed(error) => error.fmt(formatter),
        }
    }
}

fn map_blob_error(error: BlobStoreError) -> CoreAgentIoError {
    io_error(format!("write tool error blob: {error}"))
}

fn now_unix_ms() -> Result<u64, CoreAgentIoError> {
    let duration = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| io_error(format!("system clock is before unix epoch: {error}")))?;
    u64::try_from(duration.as_millis())
        .map_err(|_| io_error("current timestamp does not fit in u64 milliseconds"))
}

fn io_error(error: impl std::fmt::Display) -> CoreAgentIoError {
    CoreAgentIoError::Failed {
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use harness::ProviderApiKind;
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
    };
    use tools::concurrency::AWAIT_TOOL_NAME;
    use tools::environment::control::ENVIRONMENT_LIST_TOOL_NAME;

    use crate::environments::runtime::RuntimeEnvironment;
    use environment_protocol::ids::{JobId, ProviderTargetId};
    use environments::{
        CreateEnvironment, DaemonBuild, EnvironmentEndpoint, EnvironmentProviderBindingStore,
        EnvironmentProviderId, EnvironmentProviderStore, EnvironmentProvisionRequestId,
        EnvironmentSource, EnvironmentState, EnvironmentStore, EnvironmentTemplateId,
        EnvironmentWaitReason, InMemoryEnvironmentRegistryStore, ObservedTarget, OpenEnvironment,
        PowerState, ProviderCredentialChange, PutEnvironmentProvider,
        PutEnvironmentProviderBinding, RecordTargetObservation, RegisteredIdentityMode,
        RegisteredSource, TargetPhase,
    };
    use harness::{
        BlobRef, ContextEntryKind, FunctionToolSpec, RunId, SessionId, ToolBatchId, ToolCallId,
        ToolId, ToolKind, ToolName, ToolParallelism, ToolSpec, TurnId, WorkflowEndpointRef,
        WorkflowToolDefinition, WorkflowToolId, WorkspaceAccess, WorkspaceAttachment,
        WorkspaceAttachmentTarget,
        storage::{
            AppendSessionEvents, CreateSession, InMemoryBlobStore, InMemorySessionStore,
            SessionStore,
        },
    };
    use tools::environment::{
        EnvironmentToolContext,
        process::{
            ContinueProcessRequest, ProcessError, ProcessExecResult, ProcessExecutor,
            ProcessOutput, ProcessRequest, ProcessStatus, StreamOutput,
        },
    };
    use vfs::{
        CompareAndSetVfsWorkspaceHead, CreateInlineSnapshotRequest, CreateVfsWorkspaceRecord,
        InlineFile, VfsWorkspaceId, VfsWorkspaceRecord, create_inline_snapshot,
    };

    use super::*;

    fn visible_tool_result_ref(result: &ToolInvocationResult) -> BlobRef {
        result
            .model_visible_context_entries
            .iter()
            .find_map(|entry| {
                matches!(entry.kind, ContextEntryKind::ToolResult { .. })
                    .then(|| entry.content.content_ref.clone())
            })
            .expect("visible ref")
    }

    fn test_tool_id(name: &str) -> ToolId {
        ToolId::new(match name {
            "await" => "concurrency.await",
            "cancel" => "concurrency.cancel",
            "detach" => "concurrency.detach",
            "sleep" => "concurrency.sleep",
            "environment_read" => "environment.read",
            "environment_list" => "environment.list",
            "environment_activate" => "environment.activate",
            "environment_deactivate" => "environment.deactivate",
            "read_file" => "env.read_file",
            "env_reference" => "env.reference",
            "blob_info" => "blob.info",
            "blob_read" => "blob.read",
            "blob_put" => "blob.put",
            "run_process" => "env.run_process",
            "job_read" => "env.job_read",
            "vfs_read_file" | "VfsRead" => "vfs.read_file",
            "vfs_materialize" => "vfs.materialize",
            "vfs_capture" => "vfs.capture",
            "web_fetch" => "web.fetch",
            other => other,
        })
    }

    fn test_builtin_runtime() -> harness::BuiltinToolCallRuntime {
        harness::BuiltinToolCallRuntime {
            spec: harness::BuiltinToolSpec {
                settings: serde_json::json!({"presentation":"canonical"}),
            },
            model: harness::ModelSelection {
                api_kind: ProviderApiKind::OpenAiResponses,
                provider_id: "test".into(),
                model: "test".into(),
            },
        }
    }

    /// An environments grant attaching `attached` with jobs access and
    /// selection tools: the widest grant, so tests exercise policy through
    /// the active attachment rather than the tool surface.
    fn test_environment_policy(attached: &[&str]) -> harness::EnvironmentsFeature {
        test_environment_policy_with_access(attached, harness::EnvironmentAccess::Jobs)
    }

    fn test_environment_policy_with_access(
        attached: &[&str],
        access: harness::EnvironmentAccess,
    ) -> harness::EnvironmentsFeature {
        harness::EnvironmentsFeature {
            selection: true,
            environments: attached
                .iter()
                .map(|id| harness::EnvironmentAttachment {
                    environment_id: (*id).to_owned(),
                    default: false,
                    access,
                    working_directory: None,
                })
                .collect(),
            ..harness::EnvironmentsFeature::default()
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ungranted_environment_operations_fail_before_resolving_domains() {
        use harness::EnvironmentAccess;
        let active = EnvironmentId::new("environment-active");
        for access in [
            EnvironmentAccess::Read,
            EnvironmentAccess::Edit,
            EnvironmentAccess::Exec,
            EnvironmentAccess::Jobs,
        ] {
            // Tools are installed for the union of grants; the active
            // attachment's own access decides at execution.
            let policy = test_environment_policy_with_access(&["environment-active"], access);
            for (id, allowed) in [
                ("env.read_file", true),
                ("env.reference", true),
                ("env.grep", true),
                ("env.glob", true),
                ("env.list_dir", true),
                ("env.write_file", access.allows_edit()),
                ("env.edit_file", access.allows_edit()),
                ("env.apply_patch", access.allows_edit()),
                ("vfs.materialize", access.allows_edit()),
                ("vfs.capture", true),
                ("env.run_process", access.allows_exec()),
                ("env.continue_process", access.allows_exec()),
            ] {
                let blobs = Arc::new(InMemoryBlobStore::new());
                let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
                let mut request = per_call_request("read_file", b"{}", &[]);
                request.call.tool_id = Some(ToolId::new(id));
                request.active_environment_id = Some(active.clone());
                request.environment_policy = Some(policy.clone());
                let denial = environment_tool_denial(Some(&policy), Some(&active), &request.call);
                assert_eq!(denial.is_none(), allowed, "{id} under {access:?}");
                if let Some(message) = &denial {
                    assert!(
                        message.contains("environment-active") && message.contains("grants"),
                        "{message}"
                    );
                }
                if allowed {
                    continue;
                }
                // No resolver, workspace attachments, or argument blob: refusal
                // must happen before resolving any of these effectful resources.
                let result = tools.invoke_call(request).await.unwrap();
                assert_eq!(result.status, ToolCallStatus::Failed);
                assert!(
                    blobs
                        .read_text(result.error_ref.as_ref().unwrap())
                        .await
                        .unwrap()
                        .contains("grants")
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn denied_environment_call_does_not_block_an_independent_vfs_read() {
        let (blobs, tools, session_id, attachments) = session_tools_with_readme_attachment().await;
        let mut request =
            per_call_request("vfs_read_file", br#"{"path":"/workspace/README.md"}"#, &[]);
        request.session_id = session_id;
        request.workspace_attachments = attachments;
        request.call.arguments_ref = blobs
            .put_bytes(br#"{"path":"/workspace/README.md"}"#.to_vec())
            .await
            .unwrap();
        let mut denied = request.call.clone();
        denied.call_id = ToolCallId::new("denied");
        denied.tool_id = Some(ToolId::new("env.write_file"));
        let mut batch = request.into_batch_request();
        batch.active_environment_id = Some(EnvironmentId::new("environment-active"));
        batch.environment_policy = Some(test_environment_policy_with_access(
            &["environment-active"],
            harness::EnvironmentAccess::Read,
        ));
        batch.calls.push(denied);
        let results = invoke_each(&tools, batch).await;
        assert_eq!(results[0].status, ToolCallStatus::Succeeded);
        assert_eq!(results[1].status, ToolCallStatus::Failed);
        assert!(
            blobs
                .read_text(results[1].error_ref.as_ref().unwrap())
                .await
                .unwrap()
                .contains("requires edit access")
        );
    }

    fn batch_request_of(
        session_id: SessionId,
        calls: Vec<harness::ToolInvocationRequest>,
    ) -> ToolInvocationBatchRequest {
        ToolInvocationBatchRequest {
            vfs_working_directory: None,
            session_id,
            run_id: RunId::new(9),
            turn_id: TurnId::new(1),
            batch_id: ToolBatchId::new(1),
            promise_id_base: 1,
            active_environment_id: None,
            environment_policy: None,
            subagents_policy: None,
            code_mode_policy: None,
            workspace_attachments: Vec::new(),
            calls,
        }
    }

    fn await_call(call_id: &str, arguments_ref: BlobRef) -> harness::ToolInvocationRequest {
        harness::ToolInvocationRequest {
            builtin: Some(test_builtin_runtime()),
            call_id: ToolCallId::new(call_id),
            tool_id: Some(test_tool_id(::tools::concurrency::AWAIT_TOOL_NAME)),
            tool_name: ToolName::new(::tools::concurrency::AWAIT_TOOL_NAME),
            arguments_ref,
            workflow_tool: None,
            promise_control: None,
            remote_mcp: None,
        }
    }

    fn workflow_call(
        call_id: &str,
        binding: &harness::WorkflowToolBinding,
        arguments_ref: BlobRef,
    ) -> harness::ToolInvocationRequest {
        harness::ToolInvocationRequest {
            builtin: None,
            call_id: ToolCallId::new(call_id),
            tool_id: Some(binding.definition.tool.id.clone()),
            tool_name: binding.definition.tool.id.as_wire_name(),
            arguments_ref,
            workflow_tool: Some(harness::WorkflowToolCallRuntime::v1(binding.clone(), 0)),
            promise_control: None,
            remote_mcp: None,
        }
    }

    /// Run every call of a dispatch on the per-call path, as the workflow runs
    /// ordinary calls.
    async fn invoke_each(
        tools: &SessionTools,
        request: ToolInvocationBatchRequest,
    ) -> Vec<ToolInvocationResult> {
        let mut results = Vec::with_capacity(request.calls.len());
        for index in 0..request.calls.len() {
            let call = request
                .call_request(index, Default::default())
                .expect("index into this dispatch");
            results.push(tools.invoke_call(call).await.expect("invoke call"));
        }
        results
    }

    fn per_call_request(
        tool_name: &str,
        arguments: &[u8],
        siblings: &[&str],
    ) -> harness::ToolInvocationCallRequest {
        harness::ToolInvocationCallRequest {
            vfs_working_directory: None,
            session_id: SessionId::new("session-a"),
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
            batch_id: ToolBatchId::new(1),
            promise_id_base: 1,
            workspace_attachments: Vec::new(),
            active_environment_id: None,
            environment_policy: None,
            subagents_policy: None,
            code_mode_policy: None,
            call: harness::ToolInvocationRequest {
                builtin: Some(test_builtin_runtime()),
                call_id: ToolCallId::new("call_self"),
                tool_id: Some(test_tool_id(tool_name)),
                tool_name: ToolName::new(tool_name),
                arguments_ref: BlobRef::from_bytes(arguments),
                workflow_tool: None,
                promise_control: None,
                remote_mcp: None,
            },
            sibling_tool_ids: siblings.iter().map(|name| test_tool_id(name)).collect(),
            execution: harness::ToolExecutionSpec::default(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn live_agent_list_from_code_mode_finds_a_sibling_created_after_leaf_preparation() {
        use crate::worker::agent_directory::tests::open;
        use harness::storage::SubagentOriginAgent;
        let blobs = Arc::new(InMemoryBlobStore::new());
        let sessions = Arc::new(InMemorySessionStore::new());
        let reviewer = || SubagentOriginAgent::Profile {
            profile_id: "reviewer".into(),
            profile_revision: 1,
        };
        open(
            sessions.as_ref(),
            "root",
            None,
            Some(subagents_policy(&["reviewer"], Default::default())),
            1,
        )
        .await;
        open(
            sessions.as_ref(),
            "agent_leaf",
            Some(("root", reviewer())),
            None,
            2,
        )
        .await;
        let runtime = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()))
            .with_session_store(sessions.clone());
        let args = b"{}";
        blobs.put_bytes(args.to_vec()).await.unwrap();
        let mut call = per_call_request("agent_list", args, &[]);
        call.call.tool_id = Some(harness::ToolId::new(tools::agent_list::AGENT_LIST_TOOL_ID));
        call.session_id = SessionId::new("agent_leaf");
        let first = runtime.invoke_call(call.clone()).await.unwrap();
        let rows = |bytes: Vec<u8>| {
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["agents"]
                .as_array()
                .unwrap()
                .clone()
        };
        assert_eq!(
            rows(blobs.read_bytes(&first.output_ref.unwrap()).await.unwrap()).len(),
            1
        );
        open(
            sessions.as_ref(),
            "agent_peer",
            Some(("root", reviewer())),
            None,
            3,
        )
        .await;
        let CodeToolCallExecution::Completed(next) =
            runtime.invoke_code_tool_call_execution(call).await.unwrap()
        else {
            panic!("directory reads must complete inline");
        };
        let rows = rows(blobs.read_bytes(&next.output_ref.unwrap()).await.unwrap());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["session_id"], "agent_peer");
        assert_eq!(rows[0]["relation"], "sibling");
    }

    /// Records the closes `agent_close` asks for; nothing else is reachable
    /// from that tool.
    #[derive(Default)]
    struct ClosingChildRuntime {
        closed: Mutex<Vec<(String, bool)>>,
    }

    #[async_trait]
    impl SubagentChildRuntime for ClosingChildRuntime {
        async fn send_message(
            &self,
            _request: &harness::ToolInvocationCallRequest,
            _to: &str,
            _text: &str,
        ) -> Result<tools::agent_message::AgentMessageOutput, api::AgentApiError> {
            unreachable!("agent_close never sends messages")
        }

        async fn read_profile(
            &self,
            _profile_id: api::ProfileId,
        ) -> Result<api::AgentProfile, api::AgentApiError> {
            unreachable!("agent_close never reads profiles")
        }

        async fn start_session(
            &self,
            _session_id: &SessionId,
            _profile: api::ProfileSource,
        ) -> Result<(), api::AgentApiError> {
            unreachable!("agent_close never starts sessions")
        }

        async fn start_external_session(
            &self,
            _session_id: &SessionId,
            _target: &harness::SubagentExternalConfig,
            _working_directory: Option<&str>,
        ) -> Result<(), api::AgentApiError> {
            unreachable!("agent_close never starts sessions")
        }

        async fn cancel_submission(
            &self,
            _session_id: &SessionId,
            _submission_id: &harness::SubmissionId,
        ) -> Result<(), api::AgentApiError> {
            unreachable!("agent_close never cancels submissions")
        }

        async fn start_run(
            &self,
            _session_id: &SessionId,
            _input: Vec<api::InputItem>,
            _submission_id: harness::SubmissionId,
            _notify_on_terminal: Vec<harness::RunTerminalNotifyIntent>,
        ) -> Result<String, api::AgentApiError> {
            unreachable!("agent_close never starts runs")
        }

        async fn close_session(
            &self,
            session_id: &SessionId,
            force: bool,
        ) -> Result<(), api::AgentApiError> {
            self.closed
                .lock()
                .unwrap()
                .push((session_id.as_str().to_owned(), force));
            Ok(())
        }

        async fn stopped_reason(
            &self,
            _session_id: &SessionId,
        ) -> Result<Option<String>, api::AgentApiError> {
            unreachable!("agent_close never checks liveness")
        }

        async fn session_media(
            &self,
            _session_id: &SessionId,
        ) -> Result<Vec<harness::media::MediaDescriptor>, api::AgentApiError> {
            unreachable!("agent_close never reads media")
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_close_closes_only_an_idle_direct_child_of_a_granted_caller() {
        use crate::worker::agent_directory::tests::open;
        use harness::storage::SubagentOriginAgent;
        let blobs = Arc::new(InMemoryBlobStore::new());
        let sessions = Arc::new(InMemorySessionStore::new());
        let reviewer = || SubagentOriginAgent::Profile {
            profile_id: "reviewer".into(),
            profile_revision: 1,
        };
        let grant = subagents_policy(&["reviewer"], Default::default());
        open(sessions.as_ref(), "root", None, Some(grant.clone()), 1).await;
        open(
            sessions.as_ref(),
            "agent_child",
            Some(("root", reviewer())),
            None,
            2,
        )
        .await;
        open(
            sessions.as_ref(),
            "other_root",
            None,
            Some(grant.clone()),
            3,
        )
        .await;
        open(
            sessions.as_ref(),
            "agent_foreign",
            Some(("other_root", reviewer())),
            None,
            4,
        )
        .await;
        let runtime = Arc::new(ClosingChildRuntime::default());
        let mut tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()))
            .with_session_store(sessions.clone());
        tools.subagent_runtime = Some(runtime.clone() as Arc<dyn SubagentChildRuntime>);
        let close = |target: &str, grant: Option<harness::SubagentsFeature>| {
            let (session_tools, blobs) = (tools.clone(), blobs.clone());
            let args =
                serde_json::to_vec(&serde_json::json!({ "child_session_id": target })).unwrap();
            async move {
                blobs.put_bytes(args.clone()).await.unwrap();
                let mut call = per_call_request("agent_close", &args, &[]);
                call.call.tool_id = Some(harness::ToolId::new(
                    tools::agent_close::AGENT_CLOSE_TOOL_ID,
                ));
                call.session_id = SessionId::new("root");
                call.subagents_policy = grant;
                session_tools
                    .invoke_call(call)
                    .await
                    .expect("agent_close dispatch")
            }
        };

        let refused = close("agent_child", None).await;
        assert_eq!(
            failure_text(&blobs, &refused).await,
            "agent_close requires the subagents grant"
        );

        let refused = close("agent_foreign", Some(grant.clone())).await;
        assert_eq!(
            failure_text(&blobs, &refused).await,
            "child_session_id must identify one of your direct children."
        );

        // A delegation still holds the child's slot.
        let child = sessions
            .load_session(&SessionId::new("agent_child"))
            .await
            .unwrap()
            .expect("child row");
        sessions
            .reserve_subagent_assignment(
                "wte:outstanding",
                &harness::SubmissionId::new("submission-1"),
                CreateSession {
                    session_id: child.session_id.clone(),
                    display_name_source: None,
                    display_name: None,
                    metadata: Default::default(),
                    origin: child.origin.clone(),
                    delete_after_close_ms: None,
                    created_at_ms: 5,
                },
                child.engine,
                true,
            )
            .await
            .expect("reserve the child's slot");
        let refused = close("agent_child", Some(grant.clone())).await;
        assert_eq!(
            failure_text(&blobs, &refused).await,
            "child agent_child still has an outstanding assignment. Await or cancel its assignment first, then close it."
        );
        assert!(
            runtime.closed.lock().unwrap().is_empty(),
            "a refused close must not reach the child"
        );

        sessions
            .release_subagent_assignment("wte:outstanding", &SessionId::new("root"))
            .await
            .expect("release the slot");
        let closed = close("agent_child", Some(grant)).await;
        assert_eq!(closed.status, ToolCallStatus::Succeeded);
        assert!(closed.effects.is_empty());
        let output: serde_json::Value = serde_json::from_slice(
            &blobs
                .read_bytes(closed.output_ref.as_ref().expect("output"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(output, serde_json::json!({ "session_id": "agent_child" }));
        assert_eq!(
            blobs
                .read_text(&visible_tool_result_ref(&closed))
                .await
                .unwrap(),
            "Closed child agent_child."
        );
        assert_eq!(
            *runtime.closed.lock().unwrap(),
            [("agent_child".to_owned(), true)],
            "the child and its descendants are force-closed"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn core_blob_calls_retain_content_and_resolve_recorded_handles_without_features() {
        use harness::storage::{AppendSessionEvents, CreateSession, InMemorySessionStore};
        let blobs = Arc::new(InMemoryBlobStore::new());
        let sessions = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::new("session-a");
        sessions
            .create_session(CreateSession {
                session_id: session_id.clone(),
                display_name_source: None,
                display_name: None,
                metadata: Default::default(),
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let runtime = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()))
            .with_blob_graph(blobs.clone())
            .with_session_store(sessions.clone());
        let child = blobs.put_bytes(b"child content".to_vec()).await.unwrap();
        let absent = BlobRef::from_bytes(b"absent data");
        let payload = serde_json::json!({"answer":42, "child":child, "absent":absent});
        let args =
            serde_json::to_vec(&serde_json::json!({"json":payload, "name":"answer.json"})).unwrap();
        blobs.put_bytes(args.clone()).await.unwrap();
        let stored = runtime
            .invoke_call(per_call_request("blob_put", &args, &[]))
            .await
            .unwrap();
        assert_eq!(stored.status, ToolCallStatus::Succeeded);
        assert!(stored.attachments.is_empty());
        let descriptor: serde_json::Value = serde_json::from_slice(
            &blobs
                .read_bytes(stored.output_ref.as_ref().unwrap())
                .await
                .unwrap(),
        )
        .unwrap();
        let reference = BlobRef::parse(descriptor["content_ref"].as_str().unwrap()).unwrap();
        assert!(descriptor.get("handle").is_none());
        assert!(blobs.edges().contains(&BlobEdge::contains(
            stored.output_ref.clone().unwrap(),
            reference.clone()
        )));
        assert!(
            blobs
                .edges()
                .contains(&BlobEdge::contains(reference.clone(), child))
        );
        assert!(!blobs.edges().iter().any(|edge| edge.child == absent));

        let args = serde_json::to_vec(&serde_json::json!({"ref":descriptor,"presentation":"file"}))
            .unwrap();
        blobs.put_bytes(args.clone()).await.unwrap();
        let linked = runtime
            .invoke_call(per_call_request("blob_info", &args, &[]))
            .await
            .unwrap();
        assert_eq!(linked.status, ToolCallStatus::Succeeded);
        assert_eq!(linked.attachments.len(), 1);
        assert_eq!(
            linked.model_visible_context_entries.len(),
            1,
            "file presentation does not add native media"
        );
        let handle = linked.attachments[0].handle().to_owned();
        // The durable code completion is sufficient; the attachment need not
        // appear in active model context or the outer code result.
        sessions
            .append(AppendSessionEvents {
                session_id,
                expected_head: None,
                events: vec![harness::session::UncommittedStoredEvent {
                    observed_at_ms: 1,
                    joins: Default::default(),
                    event: harness::CoreAgentCodec
                        .encode_event(&harness::CoreAgentEvent::CodeTool(
                            harness::CodeToolEvent::CallCompleted {
                                origin: harness::CodeToolOrigin {
                                    execution_id: "execution".into(),
                                    request_id: "file".into(),
                                },
                                result: linked.into(),
                            },
                        ))
                        .unwrap(),
                }],
            })
            .await
            .unwrap();
        let fresh_runtime = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()))
            .with_blob_graph(blobs.clone())
            .with_session_store(sessions);
        for reference_input in [serde_json::json!(handle), serde_json::json!(reference)] {
            let args =
                serde_json::to_vec(&serde_json::json!({"ref":reference_input,"format":"json"}))
                    .unwrap();
            blobs.put_bytes(args.clone()).await.unwrap();
            let read = fresh_runtime
                .invoke_call(per_call_request("blob_read", &args, &[]))
                .await
                .unwrap();
            assert_eq!(read.status, ToolCallStatus::Succeeded);
            let output: serde_json::Value = serde_json::from_slice(
                &blobs
                    .read_bytes(read.output_ref.as_ref().unwrap())
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(output["json"], payload);
            assert_eq!(output["content_ref"], reference.to_string());
            assert_eq!(output["handle"], handle);
            assert_eq!(output["name"], "answer.json");
            assert!(blobs.edges().contains(&BlobEdge::contains(
                read.output_ref.unwrap(),
                reference.clone()
            )));
        }
        // A full hash is usable without ever registering it with this session.
        let independent = blobs.put_bytes(b"unregistered".to_vec()).await.unwrap();
        let args =
            serde_json::to_vec(&serde_json::json!({"ref":independent,"format":"text"})).unwrap();
        blobs.put_bytes(args.clone()).await.unwrap();
        let read = fresh_runtime
            .invoke_call(per_call_request("blob_read", &args, &[]))
            .await
            .unwrap();
        assert_eq!(read.status, ToolCallStatus::Succeeded);
    }

    #[test]
    fn per_call_batch_rules_flag_only_participating_calls() {
        for transfer in ["vfs_materialize", "vfs_capture"] {
            assert!(
                per_call_batch_rule_violation(&per_call_request(
                    transfer,
                    b"{}",
                    &["environment_activate"],
                ))
                .is_some()
            );
            assert!(
                per_call_batch_rule_violation(&per_call_request(
                    "environment_activate",
                    b"{}",
                    &[transfer],
                ))
                .is_some()
            );
        }
        // A selection call with an environment-dependent sibling fails, and
        // an environment-dependent call with a selection sibling fails.
        assert!(
            per_call_batch_rule_violation(&per_call_request(
                "environment_activate",
                b"{}",
                &["read_file"]
            ),)
            .is_some()
        );
        assert!(
            per_call_batch_rule_violation(&per_call_request(
                "read_file",
                b"{}",
                &["environment_activate"]
            ),)
            .is_some()
        );
        // Two selection calls in one batch both fail.
        assert!(
            per_call_batch_rule_violation(&per_call_request(
                "environment_activate",
                b"{}",
                &["environment_deactivate"],
            ),)
            .is_some()
        );
        // An unrelated sibling in the same violating batch is untouched.
        assert!(
            per_call_batch_rule_violation(&per_call_request(
                "web_fetch",
                b"{}",
                &["environment_activate", "read_file"],
            ),)
            .is_none()
        );
        // A lone selection call is allowed.
        assert!(
            per_call_batch_rule_violation(&per_call_request(
                "environment_activate",
                b"{}",
                &["web_fetch"]
            ),)
            .is_none()
        );
    }

    #[test]
    fn environment_read_defaults_to_active_and_accepts_an_explicit_id() {
        let active = EnvironmentId::new("environment_active");
        assert_eq!(
            environment_read_target(EnvironmentReadArgs::default(), Some(&active), None),
            Ok(active.clone())
        );
        assert_eq!(
            environment_read_target(
                EnvironmentReadArgs {
                    environment_id: Some("environment_other".to_owned()),
                },
                Some(&active),
                Some(&test_environment_policy(&["environment_other"])),
            ),
            Ok(EnvironmentId::new("environment_other"))
        );
        assert_eq!(
            environment_read_target(EnvironmentReadArgs::default(), None, None),
            Err(EnvironmentReadTargetError::NoActiveEnvironment)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn no_active_environment_failure_is_structured_and_model_visible() {
        let blobs = InMemoryBlobStore::new();
        let result = failed_structured_result(
            &blobs,
            ToolCallId::new("environment-read"),
            "no_active_environment",
            "No active environment is selected for this session.",
        )
        .await
        .expect("structured failure");

        assert_eq!(result.status, ToolCallStatus::Failed);
        let error = blobs
            .read_text(result.error_ref.as_ref().expect("error ref"))
            .await
            .expect("error json");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&error).expect("json error"),
            serde_json::json!({
                "code": "no_active_environment",
                "message": "No active environment is selected for this session.",
            })
        );
        assert_eq!(
            visible_tool_result_ref(&result),
            result.error_ref.clone().expect("error ref")
        );
    }

    async fn workflow_tool_session(
        blobs: &dyn BlobStore,
        sessions: &InMemorySessionStore,
    ) -> (SessionId, harness::WorkflowToolBinding) {
        workflow_tool_session_with(
            blobs,
            sessions,
            harness::BoundWorkflowToolDispatch::Pull,
            harness::WorkflowToolCompletion::Accepted,
        )
        .await
    }

    async fn reply_workflow_tool_session(
        blobs: &dyn BlobStore,
        sessions: &InMemorySessionStore,
    ) -> (SessionId, harness::WorkflowToolBinding) {
        workflow_tool_session_with(
            blobs,
            sessions,
            harness::BoundWorkflowToolDispatch::Push,
            harness::WorkflowToolCompletion::Promises {
                reply_schema_ref: None,
                deadline_after_ms: Some(60_000),
                max_promises: 1,
                key_source: harness::WorkflowToolCompletionKeySource::Reply,
            },
        )
        .await
    }

    async fn workflow_tool_session_with(
        blobs: &dyn BlobStore,
        sessions: &InMemorySessionStore,
        dispatch: harness::BoundWorkflowToolDispatch,
        completion: harness::WorkflowToolCompletion,
    ) -> (SessionId, harness::WorkflowToolBinding) {
        let session_id = SessionId::new("workflow-tool-session");
        let schema_ref = blobs
            .put_bytes(
                br#"{"type":"object","properties":{"status":{"type":"string"}},"required":["status"],"additionalProperties":false}"#
                    .to_vec(),
            )
            .await
            .expect("put schema");
        let definition = WorkflowToolDefinition {
            workflow_tool_id: WorkflowToolId::new("report"),
            schema_revision: 1,
            semantic_type: "lightspeed.work.report.v1".to_owned(),
            tool: ToolSpec {
                id: ToolId::new("work_report"),
                execution: Default::default(),
                kind: ToolKind::Function(FunctionToolSpec {
                    description_ref: None,
                    input_schema_ref: schema_ref,
                    output_schema_ref: None,
                    strict: Some(true),
                    provider_options_ref: None,
                }),
                parallelism: ToolParallelism::ParallelSafe,
            },
        };
        let receiver = WorkflowEndpointRef {
            workflow_id: "opaque work workflow id".to_owned(),
            workflow_kind: "agent_work".to_owned(),
        };
        let workflow_tools = harness::DeclaredSessionWorkflowTools::v1(
            Some(receiver.clone()),
            vec![harness::WorkflowToolDeclaration::new(
                definition.clone(),
                harness::WorkflowToolTarget::Bound { receiver, dispatch },
                completion,
            )],
        );
        let universe_id = uuid::Uuid::from_u128(1);
        let binding = workflow_tools
            .admit(universe_id)
            .expect("admit declared-session tools")
            .bindings
            .into_iter()
            .next()
            .expect("binding");
        sessions
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name_source: None,
                display_name: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");
        let config = crate::worker::default_session_config(harness::ModelSelection {
            api_kind: harness::ProviderApiKind::OpenAiResponses,
            provider_id: "test".to_owned(),
            model: "test-model".to_owned(),
        });
        let proposals = harness::admit_command(
            &harness::CoreAgentState::new(),
            harness::CoreAgentCommand::OpenDeclaredSession {
                config,
                session_universe_id: universe_id,
                workflow_tools,
            },
            2,
        )
        .expect("open declared session");
        let events = proposals
            .into_iter()
            .map(|proposal| {
                harness::CoreAgentCodec
                    .encode_uncommitted(&proposal.into_uncommitted(2))
                    .expect("encode opening event")
            })
            .collect();
        sessions
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head: None,
                events,
            })
            .await
            .expect("append opening events");
        (session_id, binding)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn batch_calls_keep_order_and_accounting_and_refuse_ordinary_calls() {
        let (blobs, tools, _, workspace_attachments) = session_tools_with_readme_attachment().await;
        let sessions = InMemorySessionStore::new();
        let (session_id, binding) = reply_workflow_tool_session(blobs.as_ref(), &sessions).await;
        let workflow_args = blobs
            .put_bytes(br#"{"status":"complete"}"#.to_vec())
            .await
            .unwrap();
        let call = |name: &str, id: &str, arguments_ref: BlobRef| {
            let mut call = per_call_request(name, b"{}", &[]).call;
            call.call_id = ToolCallId::new(id);
            call.arguments_ref = arguments_ref;
            call
        };
        let mut workflow = call("work_report", "workflow", workflow_args.clone());
        workflow.builtin = None;
        workflow.workflow_tool = Some(harness::WorkflowToolCallRuntime::v1(
            binding,
            harness::MAX_IN_FLIGHT_WORKFLOW_TOOL_INVOCATIONS - 1,
        ));
        let mut bad_route = workflow.clone();
        bad_route.call_id = ToolCallId::new("bad-route");
        // Supplied workflow routing wins over a builtin-looking ID. The mismatch
        // must fail validation without demanding VFS setup, and must not take up
        // the sibling's place under the in-flight limit.
        bad_route.tool_id = Some(test_tool_id("vfs_read_file"));
        let mut over_cap = workflow.clone();
        over_cap.call_id = ToolCallId::new("over-cap");
        let calls = vec![
            bad_route,
            workflow,
            call("vfs_read_file", "ordinary", workflow_args),
            over_cap,
        ];
        let expected_ids: Vec<_> = calls.iter().map(|call| call.call_id.clone()).collect();
        let results = tools
            .invoke_batch(ToolInvocationBatchRequest {
                session_id,
                run_id: RunId::new(9),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 5,
                // Nothing here may inspect this nonexistent cwd.
                vfs_working_directory: Some("/missing".into()),
                workspace_attachments,
                active_environment_id: None,
                environment_policy: Some(test_environment_policy(&[])),
                subagents_policy: None,
                code_mode_policy: None,
                calls,
            })
            .await
            .expect("dispatch")
            .completed_result()
            .expect("completed")
            .results;
        assert_eq!(
            results
                .iter()
                .map(|result| result.call_id.clone())
                .collect::<Vec<_>>(),
            expected_ids
        );
        for (index, result) in results.iter().enumerate() {
            let expected = if index == 1 {
                ToolCallStatus::Succeeded
            } else {
                ToolCallStatus::Failed
            };
            assert_eq!(result.status, expected, "call={}", result.call_id);
        }
        assert_eq!(
            results[1].effects[0].kind,
            harness::WORKFLOW_TOOL_INVOKE_EFFECT_KIND
        );
        for index in [0, 2, 3] {
            assert!(results[index].effects.is_empty());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn workflow_tool_calls_validate_schema_and_ack_and_a_notify_tool_is_never_limited() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let catalog = Arc::new(TestCatalog::default());
        let sessions = Arc::new(InMemorySessionStore::new());
        let (session_id, binding) = workflow_tool_session(blobs.as_ref(), sessions.as_ref()).await;
        let valid_arguments = blobs
            .put_bytes(br#"{"status":"complete"}"#.to_vec())
            .await
            .expect("put arguments");
        let invalid_arguments = blobs
            .put_bytes(br#"{"status":4}"#.to_vec())
            .await
            .expect("put invalid arguments");
        let in_flight_invocation_count = 2;
        let tools = SessionTools::new(blobs.clone(), catalog);
        let mut corrupt_binding = binding.clone();
        corrupt_binding.binding_fingerprint.push_str("-corrupt");
        let mut calls = vec![harness::ToolInvocationRequest {
            builtin: None,
            call_id: ToolCallId::new("call-invalid-schema"),
            tool_id: Some(binding.definition.tool.id.clone()),
            tool_name: binding.definition.tool.id.as_wire_name(),
            arguments_ref: invalid_arguments,
            workflow_tool: Some(harness::WorkflowToolCallRuntime::v1(
                binding.clone(),
                in_flight_invocation_count,
            )),
            promise_control: None,
            remote_mcp: None,
        }];
        calls.push(harness::ToolInvocationRequest {
            builtin: None,
            call_id: ToolCallId::new("call-name-mismatch"),
            tool_id: Some(ToolId::new("other_tool")),
            tool_name: ToolName::new("other_tool"),
            arguments_ref: valid_arguments.clone(),
            workflow_tool: Some(harness::WorkflowToolCallRuntime::v1(
                binding.clone(),
                in_flight_invocation_count,
            )),
            promise_control: None,
            remote_mcp: None,
        });
        calls.push(harness::ToolInvocationRequest {
            builtin: None,
            call_id: ToolCallId::new("call-fingerprint-mismatch"),
            tool_id: Some(binding.definition.tool.id.clone()),
            tool_name: binding.definition.tool.id.as_wire_name(),
            arguments_ref: valid_arguments.clone(),
            workflow_tool: Some(harness::WorkflowToolCallRuntime::v1(
                corrupt_binding,
                in_flight_invocation_count,
            )),
            promise_control: None,
            remote_mcp: None,
        });
        calls.push(harness::ToolInvocationRequest {
            builtin: None,
            call_id: ToolCallId::new("call-missing-runtime"),
            tool_id: Some(binding.definition.tool.id.clone()),
            tool_name: binding.definition.tool.id.as_wire_name(),
            arguments_ref: valid_arguments.clone(),
            workflow_tool: None,
            promise_control: None,
            remote_mcp: None,
        });
        calls.extend(
            (0..harness::MAX_IN_FLIGHT_WORKFLOW_TOOL_INVOCATIONS - in_flight_invocation_count).map(
                |index| harness::ToolInvocationRequest {
                    builtin: None,
                    call_id: ToolCallId::new(format!("call-{index}")),
                    tool_id: Some(binding.definition.tool.id.clone()),
                    tool_name: binding.definition.tool.id.as_wire_name(),
                    arguments_ref: valid_arguments.clone(),
                    workflow_tool: Some(harness::WorkflowToolCallRuntime::v1(
                        binding.clone(),
                        in_flight_invocation_count,
                    )),
                    promise_control: None,
                    remote_mcp: None,
                },
            ),
        );
        calls.push(harness::ToolInvocationRequest {
            builtin: None,
            call_id: ToolCallId::new("call-past-the-limit"),
            tool_id: Some(binding.definition.tool.id.clone()),
            tool_name: binding.definition.tool.id.as_wire_name(),
            arguments_ref: valid_arguments,
            workflow_tool: Some(harness::WorkflowToolCallRuntime::v1(
                binding.clone(),
                in_flight_invocation_count,
            )),
            promise_control: None,
            remote_mcp: None,
        });
        let request = ToolInvocationBatchRequest {
            vfs_working_directory: None,
            session_id,
            run_id: RunId::new(9),
            turn_id: TurnId::new(1),
            batch_id: ToolBatchId::new(1),
            promise_id_base: 1,
            active_environment_id: None,
            environment_policy: None,
            subagents_policy: None,
            code_mode_policy: None,
            workspace_attachments: Vec::new(),
            calls,
        };
        let retry_request = request.clone();
        let result = tools
            .invoke_batch(request)
            .await
            .expect("invoke workflow tools")
            .completed_result()
            .expect("completed batch");

        let successful = result
            .results
            .iter()
            .filter(|result| result.status == ToolCallStatus::Succeeded)
            .collect::<Vec<_>>();
        assert_eq!(
            successful.len(),
            // One past the limit too: nothing waits on a notify tool, so none is in flight.
            (harness::MAX_IN_FLIGHT_WORKFLOW_TOOL_INVOCATIONS - in_flight_invocation_count + 1)
                as usize
        );
        assert!(successful.iter().all(|result| {
            result.effects.len() == 1
                && result.effects[0].kind == harness::WORKFLOW_TOOL_INVOKE_EFFECT_KIND
        }));
        let acknowledgement = blobs
            .read_text(
                successful[0]
                    .output_ref
                    .as_ref()
                    .expect("acknowledgement ref"),
            )
            .await
            .expect("read acknowledgement");
        assert!(acknowledgement.contains("\"accepted\":true"));

        let invalid = result
            .results
            .iter()
            .find(|result| result.call_id.as_str() == "call-invalid-schema")
            .expect("schema result");
        let name_mismatch = result
            .results
            .iter()
            .find(|result| result.call_id.as_str() == "call-name-mismatch")
            .expect("name mismatch result");
        let fingerprint_mismatch = result
            .results
            .iter()
            .find(|result| result.call_id.as_str() == "call-fingerprint-mismatch")
            .expect("fingerprint mismatch result");
        let missing_runtime = result
            .results
            .iter()
            .find(|result| result.call_id.as_str() == "call-missing-runtime")
            .expect("missing runtime result");
        assert_eq!(invalid.status, ToolCallStatus::Failed);
        assert_eq!(name_mismatch.status, ToolCallStatus::Failed);
        assert_eq!(fingerprint_mismatch.status, ToolCallStatus::Failed);
        assert_eq!(missing_runtime.status, ToolCallStatus::Failed);
        assert!(invalid.effects.is_empty());
        assert!(name_mismatch.effects.is_empty());
        assert!(fingerprint_mismatch.effects.is_empty());
        assert!(missing_runtime.effects.is_empty());

        sessions
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: SessionId::new("unrelated-session-created-after-scheduling"),
                display_name_source: None,
                display_name: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 10,
            })
            .await
            .expect("mutate unrelated session-store state");
        let retried = tools
            .invoke_batch(retry_request)
            .await
            .expect("retry workflow tools")
            .completed_result()
            .expect("completed retry");
        assert_eq!(retried, result);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn job_submit_pins_active_environment_and_provider_policy_in_opaque_context() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let catalog = Arc::new(TestCatalog::default());
        let schema_ref = blobs
            .put_bytes(
                br#"{"type":"object","properties":{"jobs":{"type":"array","items":{"type":"object"}}},"required":["jobs"],"additionalProperties":false}"#
                    .to_vec(),
            )
            .await
            .expect("put job schema");
        let recipe = b"test environment job recipe".to_vec();
        let recipe_fingerprint = temporal_workflow::workflow_tool_recipe_fingerprint(&recipe);
        let recipe_ref = blobs.put_bytes(recipe).await.expect("put job recipe");
        let definition = WorkflowToolDefinition {
            workflow_tool_id: WorkflowToolId::new(JOB_SUBMIT_WORKFLOW_TOOL_ID),
            schema_revision: 1,
            semantic_type: JOB_SUBMIT_WORKFLOW_SEMANTIC_TYPE.to_owned(),
            tool: ToolSpec {
                id: ToolId::new(tools::environment::jobs::JOB_SUBMIT_TOOL_NAME),
                execution: Default::default(),
                kind: ToolKind::Function(FunctionToolSpec {
                    description_ref: None,
                    input_schema_ref: schema_ref,
                    output_schema_ref: None,
                    strict: Some(true),
                    provider_options_ref: None,
                }),
                parallelism: ToolParallelism::ParallelSafe,
            },
        };
        let binding = harness::WorkflowToolBinding::admit(
            uuid::Uuid::from_u128(1),
            definition,
            harness::WorkflowToolTarget::Start {
                start: harness::WorkflowStartRef {
                    recipe_format: temporal_workflow::WORKFLOW_TOOL_RECIPE_FORMAT_V1,
                    recipe_revision: 1,
                    recipe_ref,
                    recipe_fingerprint,
                },
            },
            harness::WorkflowToolCompletion::Promises {
                reply_schema_ref: None,
                deadline_after_ms: None,
                max_promises: harness::MAX_COMPLETION_PROMISES,
                key_source: harness::WorkflowToolCompletionKeySource::ArrayItemField {
                    pointer: "/jobs".to_owned(),
                    field: "job_id".to_owned(),
                },
            },
        )
        .expect("admit environment job binding");
        let arguments_ref = blobs
            .put_bytes(br#"{"jobs":[{"job_id":"build","argv":["make"]}]}"#.to_vec())
            .await
            .expect("put job arguments");
        let call = harness::ToolInvocationRequest {
            builtin: None,
            call_id: ToolCallId::new("call-job-start"),
            tool_id: Some(binding.definition.tool.id.clone()),
            tool_name: binding.definition.tool.id.as_wire_name(),
            arguments_ref: arguments_ref.clone(),
            workflow_tool: Some(harness::WorkflowToolCallRuntime::v1(binding.clone(), 0)),
            promise_control: None,
            remote_mcp: None,
        };
        let mut request = ToolInvocationBatchRequest {
            vfs_working_directory: None,
            session_id: SessionId::new("session-job-start"),
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
            batch_id: ToolBatchId::new(1),
            promise_id_base: 1,
            active_environment_id: Some(EnvironmentId::new("environment-original")),
            environment_policy: Some(test_environment_policy(&["environment-original"])),
            subagents_policy: None,
            code_mode_policy: None,
            workspace_attachments: Vec::new(),
            calls: vec![call.clone()],
        };
        request.environment_policy.as_mut().unwrap().environments[0].working_directory =
            Some("/project".into());
        let tools = SessionTools::new(blobs.clone(), catalog);

        let first = tools
            .invoke_batch(request.clone())
            .await
            .expect("invoke job_submit")
            .completed_result()
            .expect("completed job_submit");
        assert_eq!(first.results[0].status, ToolCallStatus::Succeeded);
        let effect = &first.results[0].effects[0];
        assert_eq!(
            effect.refs.get("arguments_ref").map(BlobRef::as_str),
            Some(arguments_ref.as_str())
        );
        let context_ref = effect
            .refs
            .get("execution_context_ref")
            .expect("execution context ref")
            .clone();
        let context: JobSubmitExecutionContextV1 = serde_json::from_slice(
            &blobs
                .read_bytes(&context_ref)
                .await
                .expect("read execution context"),
        )
        .expect("decode execution context");
        assert_eq!(context.environment_id, "environment-original");
        assert_eq!(context.working_directory.as_deref(), Some("/project"));
        let mut code_call = request.call_request(0, Default::default()).unwrap();
        code_call.call.call_id = ToolCallId::new("code-tool:job-submit");
        code_call.promise_id_base = 65;
        let CodeToolCallExecution::Completed(code_call) = tools
            .invoke_code_tool_call_execution(code_call)
            .await
            .expect("prepare code tool job")
        else {
            panic!("code tool job effects")
        };
        assert_eq!(code_call.status, ToolCallStatus::Succeeded);
        assert_eq!(
            code_call.effects[0].refs["execution_context_ref"],
            context_ref
        );
        let promises: BTreeMap<String, String> =
            serde_json::from_str(&code_call.effects[0].data["completion_promises"]).unwrap();
        assert_eq!(promises["build"], "promise_65");
        let retried = tools
            .invoke_batch(request)
            .await
            .expect("retry job_submit")
            .completed_result()
            .expect("completed retry");
        assert_eq!(retried, first);

        let missing_active = tools
            .invoke_batch(ToolInvocationBatchRequest {
                vfs_working_directory: None,
                session_id: SessionId::new("session-job-start"),
                run_id: RunId::new(2),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 1,
                active_environment_id: None,
                environment_policy: Some(test_environment_policy(&[])),
                subagents_policy: None,
                code_mode_policy: None,
                workspace_attachments: Vec::new(),
                calls: vec![call.clone()],
            })
            .await
            .expect("invoke job_submit without active environment")
            .completed_result()
            .expect("completed missing-active call");
        assert_eq!(missing_active.results[0].status, ToolCallStatus::Failed);
        assert!(missing_active.results[0].effects.is_empty());
        let error = blobs
            .read_text(
                missing_active.results[0]
                    .error_ref
                    .as_ref()
                    .expect("missing-active error"),
            )
            .await
            .expect("read missing-active error");
        assert!(error.contains("requires an active environment"));
    }

    /// The `agent_run` system binding as the gateway admits it: a
    /// start-on-call recipe with joined completion.
    #[tokio::test(flavor = "current_thread")]
    async fn a_tool_with_replies_is_refused_at_its_in_flight_limit_and_says_so() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let sessions = Arc::new(InMemorySessionStore::new());
        let (session_id, binding) =
            reply_workflow_tool_session(blobs.as_ref(), sessions.as_ref()).await;
        let arguments = blobs
            .put_bytes(br#"{"status":"complete"}"#.to_vec())
            .await
            .expect("put arguments");
        let call = |id: &str, in_flight| harness::ToolInvocationRequest {
            builtin: None,
            call_id: ToolCallId::new(id),
            tool_id: Some(binding.definition.tool.id.clone()),
            tool_name: binding.definition.tool.id.as_wire_name(),
            arguments_ref: arguments.clone(),
            workflow_tool: Some(harness::WorkflowToolCallRuntime::v1(
                binding.clone(),
                in_flight,
            )),
            promise_control: None,
            remote_mcp: None,
        };
        let limit = harness::MAX_IN_FLIGHT_WORKFLOW_TOOL_INVOCATIONS;
        let results = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()))
            .invoke_batch(ToolInvocationBatchRequest {
                vfs_working_directory: None,
                session_id,
                run_id: RunId::new(9),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 1,
                active_environment_id: None,
                environment_policy: None,
                subagents_policy: None,
                code_mode_policy: None,
                workspace_attachments: Vec::new(),
                calls: vec![
                    call("last-place", limit - 1),
                    call("sibling-took-it", limit - 1),
                ],
            })
            .await
            .expect("invoke")
            .completed_result()
            .expect("completed")
            .results;
        assert_eq!(results[0].status, ToolCallStatus::Succeeded);
        assert_eq!(results[1].status, ToolCallStatus::Failed);
        assert_eq!(
            blobs
                .read_text(results[1].error_ref.as_ref().expect("error"))
                .await
                .expect("message"),
            harness::in_flight_limit_message(&binding.definition.workflow_tool_id)
        );
    }

    async fn agent_run_binding(blobs: &InMemoryBlobStore) -> harness::WorkflowToolBinding {
        subagent_binding(blobs, tools::subagents::SubagentToolKind::Run).await
    }

    async fn subagent_binding(
        blobs: &InMemoryBlobStore,
        kind: SubagentToolKind,
    ) -> harness::WorkflowToolBinding {
        let tool = tools::definitions::register(
            kind.builtin_tool_id(),
            Default::default(),
            harness::ToolParallelism::ParallelSafe,
            Default::default(),
        );
        let recipe = b"test subagent recipe".to_vec();
        let recipe_fingerprint = temporal_workflow::workflow_tool_recipe_fingerprint(&recipe);
        let recipe_ref = blobs.put_bytes(recipe).await.expect("put subagent recipe");
        harness::WorkflowToolBinding::admit(
            uuid::Uuid::from_u128(1),
            WorkflowToolDefinition {
                workflow_tool_id: WorkflowToolId::new(kind.workflow_tool_id()),
                schema_revision: 1,
                semantic_type: kind.semantic_type().to_owned(),
                tool,
            },
            harness::WorkflowToolTarget::Start {
                start: harness::WorkflowStartRef {
                    recipe_format: temporal_workflow::WORKFLOW_TOOL_RECIPE_FORMAT_V1,
                    recipe_revision: 1,
                    recipe_ref,
                    recipe_fingerprint,
                },
            },
            match kind {
                SubagentToolKind::Run => harness::WorkflowToolCompletion::Joined {
                    reply_schema_ref: None,
                    deadline_after_ms: None,
                },
                SubagentToolKind::Delegate => harness::WorkflowToolCompletion::Promises {
                    reply_schema_ref: None,
                    deadline_after_ms: None,
                    max_promises: 1,
                    key_source: harness::WorkflowToolCompletionKeySource::Reply,
                },
            },
        )
        .expect("admit agent_run binding")
    }

    fn subagents_policy(
        agents: &[&str],
        limits: harness::SubagentLimits,
    ) -> harness::SubagentsFeature {
        harness::SubagentsFeature {
            agents: agents
                .iter()
                .map(|profile_id| harness::SubagentAgentConfig {
                    profile_id: (*profile_id).to_owned(),
                })
                .collect(),
            limits,
            ..harness::SubagentsFeature::default()
        }
    }

    async fn agent_run_batch(
        blobs: &InMemoryBlobStore,
        binding: &harness::WorkflowToolBinding,
        arguments: &[u8],
        policy: Option<harness::SubagentsFeature>,
    ) -> ToolInvocationBatchRequest {
        let arguments_ref = blobs
            .put_bytes(arguments.to_vec())
            .await
            .expect("put agent arguments");
        ToolInvocationBatchRequest {
            vfs_working_directory: None,
            session_id: SessionId::new("session-parent"),
            run_id: RunId::new(7),
            turn_id: TurnId::new(2),
            batch_id: ToolBatchId::new(1),
            promise_id_base: 1,
            active_environment_id: None,
            environment_policy: None,
            subagents_policy: policy,
            code_mode_policy: None,
            workspace_attachments: Vec::new(),
            calls: vec![harness::ToolInvocationRequest {
                builtin: Some(test_builtin_runtime()),
                call_id: ToolCallId::new("call-agent-run"),
                tool_id: Some(binding.definition.tool.id.clone()),
                tool_name: ToolName::new("agent_run"),
                arguments_ref,
                workflow_tool: Some(harness::WorkflowToolCallRuntime::v1(binding.clone(), 0)),
                promise_control: None,
                remote_mcp: None,
            }],
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_rename_renames_only_the_calling_session_without_a_delegation_grant() {
        use crate::worker::agent_directory::tests::open;
        use harness::storage::{DisplayNameSource, SubagentOriginAgent};
        let blobs = Arc::new(InMemoryBlobStore::new());
        let sessions = Arc::new(InMemorySessionStore::new());
        open(sessions.as_ref(), "root", None, None, 1).await;
        open(
            sessions.as_ref(),
            "agent_child",
            Some((
                "root",
                SubagentOriginAgent::Profile {
                    profile_id: "reviewer".into(),
                    profile_revision: 1,
                },
            )),
            None,
            2,
        )
        .await;
        sessions
            .set_session_display_name(
                &SessionId::new("root"),
                Some("Release review".into()),
                Some(DisplayNameSource::User),
            )
            .await
            .unwrap();
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()))
            .with_session_store(sessions.clone());
        let call = |session: &str, args: serde_json::Value| {
            let blobs = blobs.clone();
            let args = serde_json::to_vec(&args).unwrap();
            let session = SessionId::new(session);
            async move {
                blobs.put_bytes(args.clone()).await.unwrap();
                let mut call = per_call_request("session_rename", &args, &[]);
                call.call.tool_id = Some(harness::ToolId::new(
                    tools::session_rename::SESSION_RENAME_TOOL_ID,
                ));
                call.session_id = session;
                call
            }
        };
        let name = |id: &str| {
            let sessions = sessions.clone();
            let id = SessionId::new(id);
            async move {
                let record = sessions.load_session(&id).await.unwrap().expect("record");
                (record.display_name, record.display_name_source)
            }
        };

        let renamed = tools
            .invoke_call(
                call(
                    "agent_child",
                    serde_json::json!({"name": "Rollback reviewer"}),
                )
                .await,
            )
            .await
            .unwrap();
        assert_eq!(renamed.status, ToolCallStatus::Succeeded);
        let output: serde_json::Value = serde_json::from_slice(
            &blobs
                .read_bytes(&renamed.output_ref.unwrap())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            output,
            serde_json::json!({"name": "Rollback reviewer", "source": "agent"})
        );
        assert_eq!(
            name("agent_child").await,
            (
                Some("Rollback reviewer".into()),
                Some(DisplayNameSource::Agent)
            )
        );
        let user_named = (
            Some("Release review".to_owned()),
            Some(DisplayNameSource::User),
        );
        assert_eq!(name("root").await, user_named);

        // No argument can redirect the rename to another session.
        for args in [
            serde_json::json!({"name": "Hijacked", "session_id": "root"}),
            serde_json::json!({"name": "Hijacked", "child_session_id": "root"}),
        ] {
            let refused = tools
                .invoke_call(call("agent_child", args).await)
                .await
                .unwrap();
            assert_eq!(refused.status, ToolCallStatus::Failed);
        }
        assert_eq!(name("root").await, user_named);

        // The sub-agent label rules apply, and a refusal leaves the name alone.
        for invalid in ["", "  ", "a\0b"] {
            let refused = tools
                .invoke_call(call("agent_child", serde_json::json!({"name": invalid})).await)
                .await
                .unwrap();
            assert_eq!(refused.status, ToolCallStatus::Failed);
        }
        assert_eq!(
            name("agent_child").await.0.as_deref(),
            Some("Rollback reviewer")
        );

        // Code mode reaches the same session-bound path; a user-assigned name
        // becomes the agent's once the session renames itself.
        let CodeToolCallExecution::Completed(renamed) = tools
            .invoke_code_tool_call_execution(
                call("root", serde_json::json!({"name": "Rollback review"})).await,
            )
            .await
            .unwrap()
        else {
            panic!("a rename completes inline");
        };
        assert_eq!(renamed.status, ToolCallStatus::Succeeded);
        assert!(
            renamed.effects.is_empty(),
            "a rename starts and wakes nothing"
        );
        assert_eq!(
            name("root").await,
            (
                Some("Rollback review".into()),
                Some(DisplayNameSource::Agent)
            )
        );

        let missing = tools
            .invoke_call(call("gone", serde_json::json!({"name": "Anything"})).await)
            .await
            .unwrap();
        assert_eq!(
            failure_text(&blobs, &missing).await,
            "this session no longer exists"
        );
    }

    async fn failure_text(blobs: &InMemoryBlobStore, result: &ToolInvocationResult) -> String {
        assert_eq!(result.status, ToolCallStatus::Failed);
        assert!(result.effects.is_empty(), "a refused call must not emit");
        blobs
            .read_text(result.error_ref.as_ref().expect("error ref"))
            .await
            .expect("read error")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_run_requires_the_subagents_grant() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let binding = agent_run_binding(&blobs).await;
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
        let request = agent_run_batch(
            &blobs,
            &binding,
            br#"{"agent":"reviewer","input":"review PR 1"}"#,
            None,
        )
        .await;

        let outcome = tools
            .invoke_batch(request)
            .await
            .expect("invoke agent_run")
            .completed_result()
            .expect("completed batch");
        let error = failure_text(&blobs, &outcome.results[0]).await;
        assert!(error.contains("requires the subagents grant"), "{error}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn code_tool_workflow_calls_preserve_parent_identity_and_reserved_promise_ranges() {
        for kind in [SubagentToolKind::Run, SubagentToolKind::Delegate] {
            let blobs = Arc::new(InMemoryBlobStore::new());
            let binding = subagent_binding(&blobs, kind).await;
            let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
            let mut request = agent_run_batch(
                &blobs,
                &binding,
                br#"{"agent":"reviewer","input":"review this change"}"#,
                Some(subagents_policy(&["reviewer"], Default::default())),
            )
            .await;
            request.calls[0].tool_name = ToolName::new(kind.tool_name());
            request.calls[0].call_id = ToolCallId::new("code-tool:execution-a:request-a");
            request.promise_id_base = 65;
            let call = request.call_request(0, Default::default()).unwrap();
            let CodeToolCallExecution::Completed(first) = tools
                .invoke_code_tool_call_execution(call)
                .await
                .expect("code tool workflow preparation")
            else {
                panic!("workflow preparation must return effects");
            };
            assert_eq!(first.status, ToolCallStatus::Succeeded);
            if kind == SubagentToolKind::Delegate {
                let ack: serde_json::Value = serde_json::from_slice(
                    &blobs
                        .read_bytes(
                            first
                                .output_ref
                                .as_ref()
                                .expect("delegation acknowledgement"),
                        )
                        .await
                        .unwrap(),
                )
                .unwrap();
                let expected = temporal_workflow::subagent_child_session_id(
                    ack["executionId"].as_str().unwrap(),
                );
                assert_eq!(ack["session_id"], expected.as_str());
                assert_eq!(ack["promise"], "promise_65");
            }
            let invocation = &first.effects[0].data;
            assert_eq!(invocation["run_id"], request.run_id.to_string());
            assert_eq!(invocation["turn_id"], request.turn_id.to_string());
            assert_eq!(invocation["tool_batch_id"], request.batch_id.to_string());
            assert_eq!(
                invocation["tool_call_id"],
                request.calls[0].call_id.as_str()
            );
            let promises: BTreeMap<String, String> =
                serde_json::from_str(&invocation["completion_promises"]).unwrap();
            assert_eq!(promises[harness::REPLY_COMPLETION_KEY], "promise_65");
            let context_ref = &first.effects[0].refs["execution_context_ref"];
            let context: SubagentExecutionContext =
                serde_json::from_slice(&blobs.read_bytes(context_ref).await.unwrap()).unwrap();
            assert_eq!(
                context,
                SubagentExecutionContext::new(
                    "session-parent".to_owned(),
                    7,
                    "reviewer".to_owned(),
                    Default::default(),
                    None
                )
            );
            request.calls[0].call_id = ToolCallId::new("code-tool:execution-a:request-b");
            request.promise_id_base = 97;
            let CodeToolCallExecution::Completed(second) = tools
                .invoke_code_tool_call_execution(
                    request.call_request(0, Default::default()).unwrap(),
                )
                .await
                .unwrap()
            else {
                panic!("workflow result")
            };
            let second_invocation = &second.effects[0].data;
            assert_ne!(
                invocation["invocation_id"],
                second_invocation["invocation_id"]
            );
            let promises: BTreeMap<String, String> =
                serde_json::from_str(&second_invocation["completion_promises"]).unwrap();
            assert_eq!(promises[harness::REPLY_COMPLETION_KEY], "promise_97");

            request.subagents_policy = None;
            let CodeToolCallExecution::Completed(denied) = tools
                .invoke_code_tool_call_execution(
                    request.call_request(0, Default::default()).unwrap(),
                )
                .await
                .unwrap()
            else {
                panic!("denied result")
            };
            assert!(
                failure_text(&blobs, &denied)
                    .await
                    .contains("requires the subagents grant")
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn code_tool_job_run_pins_active_environment_before_emitting_joined_work() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
        let recipe = b"code tool job recipe";
        let binding = harness::WorkflowToolBinding::admit(
            uuid::Uuid::from_u128(1),
            WorkflowToolDefinition {
                workflow_tool_id: WorkflowToolId::new(JOB_RUN_WORKFLOW_TOOL_ID),
                schema_revision: 1,
                semantic_type: JOB_RUN_WORKFLOW_SEMANTIC_TYPE.to_owned(),
                tool: tools::definitions::register(
                    "env.job_run",
                    Default::default(),
                    ToolParallelism::ParallelSafe,
                    Default::default(),
                ),
            },
            harness::WorkflowToolTarget::Start {
                start: harness::WorkflowStartRef {
                    recipe_format: temporal_workflow::WORKFLOW_TOOL_RECIPE_FORMAT_V1,
                    recipe_revision: 1,
                    recipe_ref: blobs.put_bytes(recipe.to_vec()).await.unwrap(),
                    recipe_fingerprint: temporal_workflow::workflow_tool_recipe_fingerprint(recipe),
                },
            },
            harness::WorkflowToolCompletion::Joined {
                reply_schema_ref: None,
                deadline_after_ms: Some(tools::environment::jobs::JOB_RUN_DEADLINE_AFTER_MS),
            },
        )
        .unwrap();
        let arguments = br#"{"argv":["make"]}"#;
        let mut request = per_call_request("job_run", arguments, &[]);
        request.call.tool_id = Some(ToolId::new("env.job_run"));
        request.call.call_id = ToolCallId::new("code-tool:job-run");
        request.call.arguments_ref = blobs.put_bytes(arguments.to_vec()).await.unwrap();
        request.call.workflow_tool = Some(harness::WorkflowToolCallRuntime::v1(binding, 0));
        request.active_environment_id = Some(EnvironmentId::new("environment-original"));
        request.environment_policy = Some(test_environment_policy(&["environment-original"]));
        request.promise_id_base = 129;
        let CodeToolCallExecution::Completed(result) = tools
            .invoke_code_tool_call_execution(request.clone())
            .await
            .unwrap()
        else {
            panic!("code tool job_run preparation")
        };
        assert_eq!(result.status, ToolCallStatus::Succeeded);
        let context_ref = result.effects[0].refs["execution_context_ref"].clone();
        let context: JobSubmitExecutionContextV1 =
            serde_json::from_slice(&blobs.read_bytes(&context_ref).await.unwrap()).unwrap();
        assert_eq!(context.environment_id, "environment-original");
        let promises: BTreeMap<String, String> =
            serde_json::from_str(&result.effects[0].data["completion_promises"]).unwrap();
        assert_eq!(promises[harness::REPLY_COMPLETION_KEY], "promise_129");
        request.active_environment_id = None;
        let CodeToolCallExecution::Completed(denied) = tools
            .invoke_code_tool_call_execution(request)
            .await
            .unwrap()
        else {
            panic!("job requires active environment")
        };
        assert!(
            failure_text(&blobs, &denied)
                .await
                .contains("requires an active environment")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn code_tool_await_returns_wait_facts_and_rejects_invalid_arguments() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
        let mut request = per_call_request(
            "await",
            br#"{"promises":["promise_4","promise_5"],"mode":"any","timeout_ms":1000}"#,
            &[],
        );
        request.call.call_id = ToolCallId::new("code-tool:await");
        request.call.arguments_ref = blobs
            .put_bytes(
                br#"{"promises":["promise_4","promise_5"],"mode":"any","timeout_ms":1000}"#
                    .to_vec(),
            )
            .await
            .unwrap();
        let CodeToolCallExecution::Deferred(spec) = tools
            .invoke_code_tool_call_execution(request.clone())
            .await
            .expect("prepare code tool wait")
        else {
            panic!("code tool wait facts")
        };
        assert_eq!(
            spec.promise_ids,
            vec![
                harness::PromiseId::new("promise_4"),
                harness::PromiseId::new("promise_5")
            ]
        );
        assert_eq!(spec.mode, harness::AwaitMode::Any);
        assert!(spec.deadline_at_ms.is_some());
        request.call.arguments_ref = blobs
            .put_bytes(br#"{"promises":[]}"#.to_vec())
            .await
            .unwrap();
        let CodeToolCallExecution::Completed(failed) = tools
            .invoke_code_tool_call_execution(request)
            .await
            .expect("invalid code tool wait")
        else {
            panic!("invalid wait fails")
        };
        assert_eq!(failed.status, ToolCallStatus::Failed);
        assert!(failed.effects.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_run_rejects_agents_outside_the_catalog_and_invalid_briefs() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let binding = agent_run_binding(&blobs).await;
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
        let policy = subagents_policy(&["reviewer", "planner"], harness::SubagentLimits::default());

        let unlisted = tools
            .invoke_batch(
                agent_run_batch(
                    &blobs,
                    &binding,
                    br#"{"agent":"intruder","input":"review PR 1"}"#,
                    Some(policy.clone()),
                )
                .await,
            )
            .await
            .expect("invoke unlisted agent")
            .completed_result()
            .expect("completed batch");
        let error = failure_text(&blobs, &unlisted.results[0]).await;
        assert!(
            error.contains("intruder is not in this session's sub-agent catalog")
                && error.contains("allowed: reviewer, planner"),
            "{error}"
        );

        let blank = tools
            .invoke_batch(
                agent_run_batch(
                    &blobs,
                    &binding,
                    br#"{"agent":"reviewer","input":"   "}"#,
                    Some(policy),
                )
                .await,
            )
            .await
            .expect("invoke blank brief")
            .completed_result()
            .expect("completed batch");
        let error = failure_text(&blobs, &blank.results[0]).await;
        assert!(error.contains("input must be a non-empty brief"), "{error}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn followup_admission_refuses_foreign_and_revoked_children_without_starting_work() {
        use harness::storage::{
            SessionEngine, SessionOrigin, SessionOriginKind, SubagentOriginAgent,
        };

        let blobs = Arc::new(InMemoryBlobStore::new());
        let sessions = Arc::new(InMemorySessionStore::new());
        let owner = SessionId::new("session-parent");
        let foreign = SessionId::new("other-parent");
        let child = SessionId::new("review-child");
        let session = |id: &SessionId| CreateSession {
            session_id: id.clone(),
            display_name_source: None,
            display_name: None,
            metadata: Default::default(),
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        };
        for parent in [&owner, &foreign] {
            sessions.create_session(session(parent)).await.unwrap();
        }
        sessions
            .reserve_subagent_assignment(
                "creation",
                &harness::SubmissionId::new("initial-review"),
                CreateSession {
                    origin: Some(SessionOrigin {
                        kind: SessionOriginKind::Subagent,
                        parent_session_id: owner.clone(),
                        parent_run_id: 1,
                        root_session_id: owner.clone(),
                        depth: 1,
                        invocation_id: "initial-review".into(),
                        agent: SubagentOriginAgent::Profile {
                            profile_id: "reviewer".into(),
                            profile_revision: 1,
                        },
                        limits: Default::default(),
                    }),
                    ..session(&child)
                },
                SessionEngine::Core,
                false,
            )
            .await
            .unwrap();
        let opened = harness::CoreAgentCodec
            .encode_uncommitted(&harness::UncommittedCoreAgentEvent {
                observed_at_ms: 2,
                joins: Default::default(),
                event: harness::CoreAgentEvent::Lifecycle(
                    harness::CoreAgentLifecycleEvent::Opened {
                        config: crate::worker::default_session_config(test_builtin_runtime().model),
                    },
                ),
            })
            .unwrap();
        sessions
            .append(AppendSessionEvents {
                session_id: child,
                expected_head: None,
                events: vec![opened],
            })
            .await
            .unwrap();
        sessions
            .release_subagent_assignment("creation", &owner)
            .await
            .unwrap();

        let binding = agent_run_binding(&blobs).await;
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()))
            .with_session_store(sessions);
        for (caller, grant, reason) in [
            (foreign, "reviewer", "open direct child"),
            (owner, "planner", "no longer granted"),
        ] {
            let mut request = agent_run_batch(
                &blobs,
                &binding,
                br#"{"child_session_id":"review-child","input":"Review the fix"}"#,
                Some(subagents_policy(&[grant], Default::default())),
            )
            .await;
            request.session_id = caller;
            let outcome = tools
                .invoke_batch(request)
                .await
                .unwrap()
                .completed_result()
                .unwrap();
            let error = failure_text(&blobs, &outcome.results[0]).await;
            assert!(error.contains(reason), "{error}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn environment_agent_pins_its_exec_attachment_and_cwd() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let binding = agent_run_binding(&blobs).await;
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
        let mut request = agent_run_batch(
            &blobs,
            &binding,
            br#"{"environment_agent":{"environment_id":"review","agent_id":"codex"},"input":"Review the patch"}"#,
            Some(harness::SubagentsFeature {
                allow_environment_agents: true,
                ..Default::default()
            }),
        )
        .await;
        request.active_environment_id = Some(EnvironmentId::new("active"));
        let attachment = |id: &str, access| harness::EnvironmentAttachment {
            environment_id: id.into(),
            access,
            working_directory: Some(format!("/{id}")),
            default: false,
        };
        for (enabled, target_access, should_allow) in [
            (true, None, false),
            (true, Some(harness::EnvironmentAccess::Edit), false),
            (false, Some(harness::EnvironmentAccess::Exec), false),
            (true, Some(harness::EnvironmentAccess::Exec), true),
            (true, Some(harness::EnvironmentAccess::Jobs), true),
        ] {
            let mut environments = vec![attachment("active", harness::EnvironmentAccess::Exec)];
            if let Some(access) = target_access {
                environments.push(attachment("review", access));
            }
            request.environment_policy = Some(harness::EnvironmentsFeature {
                environments,
                ..Default::default()
            });
            request
                .subagents_policy
                .as_mut()
                .unwrap()
                .allow_environment_agents = enabled;
            let result = tools
                .invoke_batch(request.clone())
                .await
                .unwrap()
                .completed_result()
                .unwrap();
            let call = &result.results[0];
            if should_allow {
                assert_eq!(call.status, ToolCallStatus::Succeeded);
                let reference = &call.effects[0].refs["execution_context_ref"];
                let context: SubagentExecutionContext =
                    serde_json::from_slice(&blobs.read_bytes(reference).await.unwrap()).unwrap();
                let pin = context.external.unwrap();
                assert_eq!(pin.environment_id, "review");
                assert_eq!(pin.agent_id, "codex");
                assert_eq!(
                    context.external_working_directory.as_deref(),
                    Some("/review")
                );
            } else {
                assert_eq!(call.status, ToolCallStatus::Failed);
                assert!(
                    failure_text(&blobs, call)
                        .await
                        .contains("exec or jobs attachment")
                );
                assert!(call.effects.is_empty());
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn agent_run_pins_the_grant_and_parent_identity_in_the_execution_context() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let binding = agent_run_binding(&blobs).await;
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
        let limits = harness::SubagentLimits {
            max_depth: 1,
            max_concurrent: 2,
            run_timeout_ms: Some(45_000),
        };
        let request = agent_run_batch(
            &blobs,
            &binding,
            br#"{"agent":"reviewer","input":"review PR 1","label":"reviewer: PR 1"}"#,
            Some(subagents_policy(&["reviewer"], limits)),
        )
        .await;

        let first = tools
            .invoke_batch(request.clone())
            .await
            .expect("invoke agent_run")
            .completed_result()
            .expect("completed batch");
        assert_eq!(first.results[0].status, ToolCallStatus::Succeeded);
        let effect = &first.results[0].effects[0];
        assert_eq!(
            effect.refs.get("arguments_ref").map(BlobRef::as_str),
            Some(request.calls[0].arguments_ref.as_str()),
            "the model arguments stay in CAS untouched"
        );
        let context_ref = effect
            .refs
            .get("execution_context_ref")
            .expect("execution context ref")
            .clone();
        let context: SubagentExecutionContext = serde_json::from_slice(
            &blobs
                .read_bytes(&context_ref)
                .await
                .expect("read execution context"),
        )
        .expect("decode execution context");
        assert_eq!(
            context,
            SubagentExecutionContext::new(
                "session-parent".to_owned(),
                7,
                "reviewer".to_owned(),
                limits,
                None
            )
        );
        assert_eq!(context.version, SubagentExecutionContext::VERSION);

        // Admission is idempotent per call identity.
        let retried = tools
            .invoke_batch(request)
            .await
            .expect("retry agent_run")
            .completed_result()
            .expect("completed retry");
        // No hard deadline on the binding, and so none stamped on the call.
        for effect in &first.results[0].effects {
            assert!(!effect.data.contains_key("completion_deadline_at_ms"));
        }
        assert_eq!(retried, first);
    }

    async fn code_binding(
        blobs: &InMemoryBlobStore,
        deadline_after_ms: u64,
    ) -> harness::WorkflowToolBinding {
        let recipe = b"test code recipe".to_vec();
        let recipe_fingerprint = temporal_workflow::workflow_tool_recipe_fingerprint(&recipe);
        let recipe_ref = blobs.put_bytes(recipe).await.unwrap();
        harness::WorkflowToolBinding::admit(
            uuid::Uuid::from_u128(1),
            WorkflowToolDefinition {
                workflow_tool_id: WorkflowToolId::new(tools::code::CODE_EXECUTE_WORKFLOW_TOOL_ID),
                schema_revision: 1,
                semantic_type: tools::code::CODE_EXECUTE_WORKFLOW_SEMANTIC_TYPE.into(),
                tool: tools::definitions::register(
                    "code.execute",
                    Default::default(),
                    harness::ToolParallelism::ParallelSafe,
                    Default::default(),
                ),
            },
            harness::WorkflowToolTarget::Start {
                start: harness::WorkflowStartRef {
                    recipe_format: temporal_workflow::WORKFLOW_TOOL_RECIPE_FORMAT_V1,
                    recipe_revision: 1,
                    recipe_ref,
                    recipe_fingerprint,
                },
            },
            harness::WorkflowToolCompletion::Joined {
                reply_schema_ref: None,
                deadline_after_ms: Some(deadline_after_ms),
            },
        )
        .unwrap()
    }

    async fn code_batch(
        blobs: &InMemoryBlobStore,
        binding: &harness::WorkflowToolBinding,
        args: &[u8],
        policy: Option<harness::CodeModeFeature>,
    ) -> ToolInvocationBatchRequest {
        let mut request = agent_run_batch(blobs, binding, args, None).await;
        request.calls[0].tool_name = ToolName::new(tools::code::CODE_EXECUTE_TOOL_NAME);
        request.code_mode_policy = policy;
        request
    }

    #[tokio::test(flavor = "current_thread")]
    async fn code_execute_pins_source_narrowed_grant_and_identity() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()))
            .with_blob_graph(blobs.clone());
        let binding = code_binding(&blobs, tools::code::CODE_EXECUTION_DEADLINE_CEILING_MS).await;
        let policy = harness::CodeModeFeature {
            allowed_tools: Some(vec!["read_file".into(), "code_execute".into()]),
            ..Default::default()
        };
        let request = code_batch(
            &blobs,
            &binding,
            br#"{"code":"return 7;","timeout_ms":50}"#,
            Some(policy),
        )
        .await;
        let first = tools
            .invoke_batch(request.clone())
            .await
            .unwrap()
            .completed_result()
            .unwrap();
        assert_eq!(first.results[0].status, ToolCallStatus::Succeeded);
        let reference = first.results[0].effects[0].refs["execution_context_ref"].clone();
        let context: tools::code::CodeExecutionContextV1 =
            serde_json::from_slice(&blobs.read_bytes(&reference).await.unwrap()).unwrap();
        assert_eq!(context.parent_session_id, "session-parent");
        assert_eq!(context.parent_run_id, 7);
        assert_eq!(context.limits.timeout_ms, 50);
        assert_eq!(
            context.allowed_tools,
            Some(std::collections::BTreeSet::from([ToolId::new("read_file")]))
        );
        assert_eq!(
            blobs.read_text(&context.source_ref).await.unwrap(),
            "return 7;"
        );
        let retried = tools
            .invoke_batch(request)
            .await
            .unwrap()
            .completed_result()
            .unwrap();
        assert_eq!(
            retried.results[0].effects[0].refs["execution_context_ref"],
            reference
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn code_execute_rejects_missing_grant_budget_expansion_and_forged_context() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
        let binding = code_binding(&blobs, tools::code::CODE_EXECUTION_DEADLINE_CEILING_MS).await;
        for (args, policy) in [
            (br#"{"code":"return 7;"}"#.as_slice(), None),
            (
                br#"{"code":"return 7;","timeout_ms":30001}"#.as_slice(),
                Some(harness::CodeModeFeature {
                    limits: harness::CodeModeLimits {
                        timeout_ms: 30_000,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            ),
            (
                br#"{"code":"return 7;","timeout_ms":0}"#.as_slice(),
                Some(harness::CodeModeFeature::default()),
            ),
            (
                br#"{"code":"return 7;","source_ref":"forged"}"#.as_slice(),
                Some(harness::CodeModeFeature::default()),
            ),
            (
                br#"{"code":"return 7;"}"#.as_slice(),
                Some(harness::CodeModeFeature {
                    limits: harness::CodeModeLimits {
                        max_source_bytes: 3,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            ),
        ] {
            let request = code_batch(&blobs, &binding, args, policy).await;
            let result = tools
                .invoke_batch(request)
                .await
                .unwrap()
                .completed_result()
                .unwrap();
            assert_eq!(
                result.results[0].status,
                ToolCallStatus::Failed,
                "arguments: {}",
                String::from_utf8_lossy(args)
            );
            assert!(result.results[0].effects.is_empty());
        }
        let binding = code_binding(&blobs, tools::code::CODE_EXECUTION_OVERHEAD_MS + 10).await;
        let request = code_batch(
            &blobs,
            &binding,
            br#"{"code":"return 7;"}"#,
            Some(Default::default()),
        )
        .await;
        let result = tools
            .invoke_batch(request)
            .await
            .unwrap()
            .completed_result()
            .unwrap();
        assert_eq!(result.results[0].status, ToolCallStatus::Failed);
        assert!(result.results[0].effects.is_empty());
    }

    #[derive(Default)]
    struct TestCatalog {
        workspaces: Mutex<BTreeMap<VfsWorkspaceId, VfsWorkspaceRecord>>,
    }

    #[derive(Default)]
    struct RecordingProcessExecutor {
        requests: Mutex<Vec<ProcessRequest>>,
    }

    #[async_trait]
    impl ProcessExecutor for RecordingProcessExecutor {
        async fn run_process(&self, request: ProcessRequest) -> ProcessExecResult<ProcessOutput> {
            self.requests.lock().expect("process lock").push(request);
            Ok(ProcessOutput {
                status: ProcessStatus::Succeeded,
                handle: None,
                pid: Some(1),
                exit_code: Some(0),
                failure: None,
                stdout: StreamOutput {
                    bytes: b"process ok".to_vec(),
                    omitted_at: None,
                },
                stderr: StreamOutput::default(),
                omitted_bytes: 0,
                leftover_processes: Vec::new(),
            })
        }

        async fn continue_process(
            &self,
            _request: ContinueProcessRequest,
        ) -> ProcessExecResult<ProcessOutput> {
            Err(ProcessError::Unsupported {
                message: "not needed".to_owned(),
            })
        }
    }

    #[async_trait]
    impl VfsWorkspaceStore for TestCatalog {
        async fn create_workspace(
            &self,
            record: CreateVfsWorkspaceRecord,
        ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
            let workspace = VfsWorkspaceRecord {
                workspace_id: record.workspace_id,
                display_name: record.display_name,
                base_snapshot_ref: record.base_snapshot_ref,
                head_snapshot_ref: record.head_snapshot_ref,
                head_totals: record.head_totals,
                revision: 0,
                created_at_ms: record.created_at_ms,
                updated_at_ms: record.created_at_ms,
            };
            self.workspaces
                .lock()
                .expect("workspace lock")
                .insert(workspace.workspace_id.clone(), workspace.clone());
            Ok(workspace)
        }

        async fn read_workspace(
            &self,
            workspace_id: &VfsWorkspaceId,
        ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
            self.workspaces
                .lock()
                .expect("workspace lock")
                .get(workspace_id)
                .cloned()
                .ok_or_else(|| VfsCatalogError::NotFound {
                    kind: "workspace",
                    id: workspace_id.to_string(),
                })
        }

        async fn list_workspaces(&self) -> Result<Vec<VfsWorkspaceRecord>, VfsCatalogError> {
            Ok(self
                .workspaces
                .lock()
                .expect("workspace lock")
                .values()
                .cloned()
                .collect())
        }

        async fn compare_and_set_head(
            &self,
            request: CompareAndSetVfsWorkspaceHead,
        ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
            let mut workspaces = self.workspaces.lock().expect("workspace lock");
            let workspace = workspaces.get_mut(&request.workspace_id).ok_or_else(|| {
                VfsCatalogError::NotFound {
                    kind: "workspace",
                    id: request.workspace_id.to_string(),
                }
            })?;
            if let Some(expected_revision) = request.expected_revision
                && workspace.revision != expected_revision
            {
                return Err(VfsCatalogError::RevisionConflict {
                    workspace_id: request.workspace_id,
                    expected_revision,
                    actual_revision: workspace.revision,
                });
            }
            if let Some(display_name) = request.display_name {
                workspace.display_name = Some(display_name);
            }
            workspace.head_snapshot_ref = request.new_head_snapshot_ref;
            workspace.head_totals = request.new_head_totals;
            workspace.revision += 1;
            workspace.updated_at_ms = request.updated_at_ms;
            Ok(workspace.clone())
        }

        async fn delete_workspace(
            &self,
            workspace_id: &VfsWorkspaceId,
        ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
            self.workspaces
                .lock()
                .expect("workspace lock")
                .remove(workspace_id)
                .ok_or_else(|| VfsCatalogError::NotFound {
                    kind: "workspace",
                    id: workspace_id.to_string(),
                })
        }
    }

    async fn session_tools_with_readme_attachment() -> (
        Arc<InMemoryBlobStore>,
        SessionTools,
        SessionId,
        Vec<WorkspaceAttachment>,
    ) {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let catalog = Arc::new(TestCatalog::default());
        let session_id = SessionId::new("session_1");
        let snapshot = create_inline_snapshot(
            blobs.as_ref(),
            None,
            CreateInlineSnapshotRequest::new(vec![
                InlineFile::new("README.md", b"hello\n".to_vec()).expect("inline file"),
            ]),
        )
        .await
        .expect("snapshot");
        let workspace_id = VfsWorkspaceId::new("workspace_1");
        catalog
            .create_workspace(CreateVfsWorkspaceRecord {
                workspace_id: workspace_id.clone(),
                display_name: None,
                base_snapshot_ref: Some(snapshot.snapshot_ref.clone()),
                head_snapshot_ref: snapshot.snapshot_ref,
                head_totals: snapshot.manifest.totals.clone(),
                created_at_ms: 1,
            })
            .await
            .expect("workspace");
        let workspace_attachments = vec![WorkspaceAttachment {
            path: "/workspace".to_owned(),
            target: WorkspaceAttachmentTarget::Workspace {
                workspace_id: workspace_id.to_string(),
            },
            access: WorkspaceAccess::Edit,
        }];
        let tools = SessionTools::new(blobs.clone(), catalog);
        (blobs, tools, session_id, workspace_attachments)
    }

    fn test_environment(
        blobs: Arc<InMemoryBlobStore>,
        process: Arc<RecordingProcessExecutor>,
    ) -> RuntimeEnvironment {
        let resource = open_test_record("test", "test-provider");
        let fs_context = tools::fs::FsToolContext::new(
            Arc::new(tools::fs::InMemoryFileSystem::full_access()),
            blobs.clone(),
        );
        let tool_context = EnvironmentToolContext::new(Some(process), blobs)
            .with_process_cwd(FsPath::new("/workspace").expect("process cwd"))
            .with_filesystem(fs_context);
        RuntimeEnvironment::from_resource(resource, tool_context)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mod transfers {
        use super::*;
        use environment_protocol::handshake::ImplementationInfo;

        /// envd's data plane over an in-process socket, rooted at `root`
        /// with its state dir beside it.
        async fn in_process_envd(root: &std::path::Path, state: &std::path::Path) -> DataClient {
            let runtime =
                environment_daemon::DaemonRuntime::new(environment_daemon::config::DaemonConfig {
                    listen: None,
                    cwd: root.into(),
                    fs_root: root.into(),
                    state_dir: state.into(),
                    read_only_fs: false,
                    registration: None,
                    scrubbed_env: Vec::new(),
                })
                .expect("envd runtime");
            let (client_io, server_io) = tokio::io::duplex(1 << 20);
            tokio::spawn(environment_daemon::server::serve_stream(runtime, server_io));
            let options = environment_client::ConnectOptions::new(
                ImplementationInfo::new("session-tools-test").expect("client info"),
            );
            DataClient::connect_initialized_over(client_io, options)
                .await
                .expect("connect to in-process envd")
                .0
        }

        async fn succeeded(
            blobs: &InMemoryBlobStore,
            result: &ToolInvocationResult,
        ) -> serde_json::Value {
            if result.status != ToolCallStatus::Succeeded {
                panic!(
                    "{}",
                    blobs
                        .read_text(result.error_ref.as_ref().unwrap())
                        .await
                        .unwrap()
                );
            }
            serde_json::from_slice(
                &blobs
                    .read_bytes(result.output_ref.as_ref().unwrap())
                    .await
                    .unwrap(),
            )
            .unwrap()
        }

        #[tokio::test(flavor = "current_thread")]
        async fn hosted_transfer_dispatch_loads_both_domains_and_publishes_capture() {
            for api_kind in [
                ProviderApiKind::OpenAiResponses,
                ProviderApiKind::AnthropicMessages,
                ProviderApiKind::OpenAiCompletions,
            ] {
                let (blobs, tools, session_id, workspace_attachments) =
                    session_tools_with_readme_attachment().await;
                let temp = tempfile::tempdir().unwrap();
                let root = temp.path().canonicalize().unwrap().join("root");
                std::fs::create_dir_all(&root).unwrap();
                let client =
                    in_process_envd(&root, &temp.path().canonicalize().unwrap().join("state"))
                        .await;
                let environment =
                    test_environment(blobs.clone(), Arc::new(RecordingProcessExecutor::default()));
                let mut context = environment.tool_context().clone();
                context.process_cwd = Some(FsPath::new(root.to_string_lossy()).unwrap());
                context.transfer = Some(Arc::new(client));
                let environment =
                    RuntimeEnvironment::from_resource(environment.resource().clone(), context);
                let tools = tools
                    .with_blob_graph(blobs.clone())
                    .with_environment(environment);
                let args = serde_json::to_vec(&serde_json::json!({
                    "source_vfs_path": "/workspace/README.md",
                    "destination_environment_path": "./created/nested/README.md",
                }))
                .unwrap();
                let mut request = per_call_request("vfs_materialize", &args, &[]);
                request.session_id = session_id;
                request.workspace_attachments = workspace_attachments.clone();
                request.active_environment_id = Some(EnvironmentId::new("test"));
                request.environment_policy = Some(test_environment_policy(&["test"]));
                request.call.arguments_ref = blobs.put_bytes(args).await.unwrap();
                let builtin = request.call.builtin.as_mut().unwrap();
                builtin.model.api_kind = api_kind;
                builtin.spec.settings = serde_json::json!({"presentation":"provider_default"});
                let result = tools.invoke_call(request.clone()).await.unwrap();
                succeeded(&blobs, &result).await;
                assert_eq!(
                    std::fs::read(root.join("created/nested/README.md")).unwrap(),
                    b"hello\n"
                );

                // A completed retry through the hosted path must keep its operation
                // identity and preserve edits made after publication.
                std::fs::write(root.join("created/nested/README.md"), b"environment edit").unwrap();
                succeeded(&blobs, &tools.invoke_call(request.clone()).await.unwrap()).await;
                assert_eq!(
                    std::fs::read(root.join("created/nested/README.md")).unwrap(),
                    b"environment edit"
                );

                let mut capture = request.clone();
                capture.call.call_id = ToolCallId::new("capture");
                capture.call.tool_id = Some(test_tool_id("vfs_capture"));
                capture.call.tool_name = ToolName::new("vfs_capture");
                capture.call.arguments_ref = blobs
                    .put_bytes(
                        serde_json::to_vec(&serde_json::json!({
                            "source_environment_path":"./created/nested/README.md",
                            "destination_vfs_path":"/workspace/results/nested/captured.txt",
                        }))
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                let result = tools.invoke_call(capture.clone()).await.unwrap();
                let output = succeeded(&blobs, &result).await;
                assert_eq!(output["published"], true);
                let workspace = tools
                    .workspace_store
                    .read_workspace(&VfsWorkspaceId::new("workspace_1"))
                    .await
                    .unwrap();
                let manifest =
                    vfs::read_snapshot_manifest(blobs.as_ref(), &workspace.head_snapshot_ref)
                        .await
                        .unwrap();
                assert_eq!(
                    vfs::read_snapshot_file(
                        blobs.as_ref(),
                        &manifest,
                        &vfs::VfsPath::parse("/results/nested/captured.txt").unwrap()
                    )
                    .await
                    .unwrap(),
                    b"environment edit"
                );
                assert_eq!(
                    vfs::read_snapshot_file(
                        blobs.as_ref(),
                        &manifest,
                        &vfs::VfsPath::parse("/README.md").unwrap()
                    )
                    .await
                    .unwrap(),
                    b"hello\n"
                );
                let output_ref = result.output_ref.unwrap();
                let snapshot_ref =
                    BlobRef::parse(output["snapshot_ref"].as_str().unwrap()).unwrap();
                assert!(
                    blobs
                        .edges()
                        .contains(&BlobEdge::contains(output_ref, snapshot_ref))
                );
                assert!(
                    !result.effects.is_empty(),
                    "workspace effects must be drained from the VFS context"
                );

                // Attachment permissions are enforced even if a call has an admitted
                // editing-tool identity.
                capture.call.call_id = ToolCallId::new("capture-readonly");
                capture.workspace_attachments[0].access = WorkspaceAccess::Read;
                assert_eq!(
                    tools.invoke_call(capture).await.unwrap().status,
                    ToolCallStatus::Failed
                );
                request.workspace_attachments.clear();
                assert_eq!(
                    tools.invoke_call(request.clone()).await.unwrap().status,
                    ToolCallStatus::Failed
                );
                request.workspace_attachments = workspace_attachments;
                request.active_environment_id = None;
                assert_eq!(
                    tools.invoke_call(request).await.unwrap().status,
                    ToolCallStatus::Failed
                );
            }
        }
    }

    fn test_daemon_build() -> DaemonBuild {
        DaemonBuild {
            version: Some("test".to_owned()),
            git_sha: None,
            protocol_version: environment_protocol::ENVD_PROTOCOL_VERSION,
        }
    }

    fn test_create_environment(
        environment_id: &str,
        provider_id: &str,
        created_at_ms: i64,
    ) -> CreateEnvironment {
        CreateEnvironment {
            request_id: EnvironmentProvisionRequestId::new(format!("request-{environment_id}")),
            environment_id: EnvironmentId::new(environment_id),
            provider_id: EnvironmentProviderId::new(provider_id),
            template_id: EnvironmentTemplateId::new("test-template"),
            idle: None,
            display_name: None,
            metadata: BTreeMap::new(),
            created_at_ms,
        }
    }

    /// An open provisioned record, built without a store.
    fn open_test_record(
        environment_id: &str,
        provider_id: &str,
    ) -> environments::EnvironmentRecord {
        let mut record = test_create_environment(environment_id, provider_id, 1)
            .record()
            .expect("provisioned record");
        OpenEnvironment {
            environment_id: record.environment_id.clone(),
            daemon_build: test_daemon_build(),
            at_ms: 2,
        }
        .apply(&mut record)
        .expect("open record");
        record
    }

    async fn register_test_environment_provider(
        store: &InMemoryEnvironmentRegistryStore,
        provider_id: &str,
    ) {
        store
            .put_provider(PutEnvironmentProvider {
                provider_id: EnvironmentProviderId::new(provider_id),
                display_name: None,
                controller_endpoint: EnvironmentEndpoint::parse("ws://controller.test/control")
                    .unwrap(),
                data_route_base: None,
                credential: ProviderCredentialChange::Set(credentials::SecretValue::new(
                    "provider-credential",
                )),
                updated_at_ms: 10,
            })
            .await
            .expect("register provider");
        store
            .put_provider_binding(PutEnvironmentProviderBinding {
                universe_id: store.universe_id(),
                provider_id: EnvironmentProviderId::new(provider_id),
                updated_at_ms: 10,
            })
            .await
            .expect("register provider binding");
    }

    /// Create a provisioned environment and open it, as the reconciler does
    /// after its first handshake.
    async fn open_test_environment(
        store: &InMemoryEnvironmentRegistryStore,
        environment_id: &str,
        provider_id: &str,
        opened_at_ms: i64,
    ) {
        let created = store
            .create_environment(test_create_environment(
                environment_id,
                provider_id,
                opened_at_ms.saturating_sub(1),
            ))
            .await
            .expect("create environment");
        store
            .record_target_observation(RecordTargetObservation {
                environment_id: created.environment_id.clone(),
                provider_target_id: Some(
                    ProviderTargetId::new(format!("target-{environment_id}")).unwrap(),
                ),
                observed: ObservedTarget {
                    phase: TargetPhase::Active,
                    power: Some(PowerState::Running),
                    message: None,
                    observed_at_ms: opened_at_ms,
                },
                public_endpoint: None,
                ingress_access: None,
                observed_at_ms: opened_at_ms,
            })
            .await
            .expect("record target");
        store
            .open_environment(OpenEnvironment {
                environment_id: created.environment_id,
                daemon_build: test_daemon_build(),
                at_ms: opened_at_ms,
            })
            .await
            .expect("open environment");
    }

    fn test_resolver(
        registry: Arc<InMemoryEnvironmentRegistryStore>,
    ) -> crate::environments::resolver::EnvironmentResolver {
        crate::environments::resolver::EnvironmentResolver::new(registry)
    }

    #[test]
    fn status_messages_tell_the_model_what_a_tool_call_will_meet() {
        let open = open_test_record("environment-1", "allowed");
        assert_eq!(environment_status_message(&open), None);

        let mut paused = open.clone();
        if let EnvironmentSource::Provisioned(source) = &mut paused.source {
            source.observed = Some(ObservedTarget {
                phase: TargetPhase::Active,
                power: Some(PowerState::Paused),
                message: None,
                observed_at_ms: 3,
            });
        }
        assert_eq!(
            environment_status_message(&paused).as_deref(),
            Some("Environment is paused. Tools that use it wake it and wait until it is ready.")
        );

        let mut failed = open.clone();
        failed.state = EnvironmentState::Failed;
        failed.state_message = Some("no capacity".to_owned());
        assert_eq!(
            environment_status_message(&failed).as_deref(),
            Some("no capacity")
        );

        let away = |identity_mode| {
            let mut record = open.clone();
            record.source = EnvironmentSource::Registered(RegisteredSource {
                registration_key_id: environments::EnvironmentRegistrationKeyId::new("key"),
                registration_name: None,
                daemon_public_key: Some("00".repeat(32)),
                identity_mode,
                connected: false,
                connection_changed_at_ms: 3,
                last_seen_at_ms: 3,
            });
            record
        };
        assert_eq!(
            environment_status_message(&away(RegisteredIdentityMode::Persistent)).as_deref(),
            Some("The daemon is disconnected; tools wait up to two minutes for it to reconnect.")
        );
        assert_eq!(
            environment_status_message(&away(RegisteredIdentityMode::Ephemeral)).as_deref(),
            Some("The daemon is disconnected.")
        );
        // Declared, and its machine has not registered yet.
        let mut waiting = away(RegisteredIdentityMode::Persistent);
        if let EnvironmentSource::Registered(source) = &mut waiting.source {
            source.registration_name = Some("runner-0".to_owned());
            source.daemon_public_key = None;
        }
        assert_eq!(
            environment_status_message(&waiting).as_deref(),
            Some(
                "No daemon has registered for this environment yet; tools wait up to two minutes for one."
            )
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn environment_views_report_display_status_and_wake_messages() {
        for (power, expected_status, expected_message) in [
            (Some(PowerState::Running), "ready", None),
            (
                Some(PowerState::Paused),
                "paused",
                Some(
                    "Environment is paused. Tools that use it wake it and wait until it is ready.",
                ),
            ),
            (
                Some(PowerState::Suspended),
                "suspended",
                Some(
                    "Environment is suspended. Tools that use it wake it and wait until it is ready.",
                ),
            ),
            (
                Some(PowerState::Stopped),
                "stopped",
                Some(
                    "Environment is stopped. Tools that use it wake it and wait until it is ready.",
                ),
            ),
        ] {
            let blobs = Arc::new(InMemoryBlobStore::new());
            let registry = Arc::new(InMemoryEnvironmentRegistryStore::new());
            register_test_environment_provider(registry.as_ref(), "allowed").await;
            let environment_id = EnvironmentId::new("environment-allowed-1");
            open_test_environment(registry.as_ref(), environment_id.as_str(), "allowed", 10).await;
            registry
                .record_target_observation(RecordTargetObservation {
                    environment_id: environment_id.clone(),
                    provider_target_id: Some(
                        ProviderTargetId::new("target-environment-allowed-1").unwrap(),
                    ),
                    observed: ObservedTarget {
                        phase: TargetPhase::Active,
                        power,
                        message: None,
                        observed_at_ms: 11,
                    },
                    public_endpoint: None,
                    ingress_access: None,
                    observed_at_ms: 11,
                })
                .await
                .expect("observe power");
            let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()))
                .with_environment_resolver(test_resolver(registry));
            blobs.put_bytes(b"{}".to_vec()).await.expect("arguments");

            for tool_name in ["environment_read", "environment_list"] {
                let mut request = per_call_request(tool_name, b"{}", &[]);
                request.active_environment_id = Some(environment_id.clone());
                request.environment_policy = Some(test_environment_policy(&[
                    "environment-allowed-1",
                    "environment-allowed-2",
                ]));
                let result = tools.invoke_call(request).await.expect("invoke tool");
                assert_eq!(result.status, ToolCallStatus::Succeeded);
                let output: serde_json::Value = serde_json::from_str(
                    &blobs
                        .read_text(&visible_tool_result_ref(&result))
                        .await
                        .expect("model-visible output"),
                )
                .expect("decode output");
                let definition =
                    tools::environment::control::environment_control_tool_definitions(true)
                        .unwrap()
                        .into_iter()
                        .find(|definition| definition.name.as_str() == tool_name)
                        .unwrap();
                jsonschema::validator_for(&definition.output_schema.unwrap())
                    .unwrap()
                    .validate(&output)
                    .expect("actual environment output matches its advertised schema");
                let view = if tool_name == "environment_read" {
                    &output
                } else {
                    &output["environments"][0]
                };
                assert_eq!(view["status"], expected_status);
                assert!(view.get("provider_id").is_none(), "{tool_name}: {view}");
                assert!(view.get("observed_at_ms").is_none(), "{tool_name}: {view}");
                assert!(view.get("platform").is_none(), "{tool_name}: {view}");
                assert!(view.get("capabilities").is_none(), "{tool_name}: {view}");
                match expected_message {
                    Some(message) => assert_eq!(view["status_message"], message),
                    None => assert!(view.get("status_message").is_none(), "{tool_name}: {view}"),
                }
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn environment_read_inspects_an_attached_machine_with_a_configured_directory() {
        use environment_protocol::jsonrpc;
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = crate::environments::gateway::EnvironmentGatewayClientConfig::new(
            format!("http://{}", listener.local_addr().unwrap()),
            "test",
        );
        let endpoint = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let message = socket.next().await.unwrap().unwrap();
            let jsonrpc::Message::Request(request) =
                jsonrpc::parse(message.to_text().unwrap()).unwrap()
            else {
                panic!("expected an initialize request");
            };
            assert_eq!(request.method, "initialize");
            let fixture: serde_json::Value = serde_json::from_str(include_str!(
                "../../../../environments/environment-protocol/fixtures/data/initialize.json"
            ))
            .unwrap();
            let response = jsonrpc::Response::success(request.id, &fixture["response"]);
            socket
                .send(Message::Text(response.to_text().into()))
                .await
                .unwrap();
            // Let the client close after it has read the observation.
            let _ = socket.next().await;
        });

        let blobs = Arc::new(InMemoryBlobStore::new());
        let registry = Arc::new(InMemoryEnvironmentRegistryStore::new());
        register_test_environment_provider(registry.as_ref(), "allowed").await;
        let target = "environment-allowed-2";
        open_test_environment(registry.as_ref(), target, "allowed", 10).await;
        let runtime = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()))
            .with_environment_resolver(test_resolver(registry))
            .with_environment_gateway(gateway);
        let args = br#"{"environment_id":"environment-allowed-2"}"#;
        blobs.put_bytes(args.to_vec()).await.unwrap();
        let mut request = per_call_request("environment_read", args, &[]);
        request.active_environment_id = Some(EnvironmentId::new("environment-allowed-1"));
        let mut policy = test_environment_policy(&["environment-allowed-1", target]);
        policy.environments[1].working_directory = Some("/project".into());
        request.environment_policy = Some(policy);
        let result = runtime.invoke_call(request).await.unwrap();
        assert_eq!(result.status, ToolCallStatus::Succeeded);
        let content = blobs
            .read_bytes(&visible_tool_result_ref(&result))
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&content).unwrap();
        assert_eq!(view["environment_id"], target);
        assert_eq!(view["active"], false);
        assert_eq!(view["working_directory"], "/project");
        assert_eq!(view["platform"]["defaultShell"], "bash");
        assert_eq!(view["capabilities"]["process"]["pty"], true);
        endpoint.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn short_environment_references_route_controls_to_canonical_ids() {
        let id = "environment_9288e327bf634829b5127c7a14809ce9";
        let handle = "env:9288e327bf63";
        let blobs = Arc::new(InMemoryBlobStore::new());
        let registry = Arc::new(InMemoryEnvironmentRegistryStore::new());
        register_test_environment_provider(registry.as_ref(), "allowed").await;
        open_test_environment(registry.as_ref(), id, "allowed", 10).await;
        let resolver = test_resolver(registry.clone());
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()))
            .with_environment_resolver(resolver);
        let policy = test_environment_policy(&[id]);
        for tool_name in ["environment_read", "environment_activate"] {
            for reference in [handle, id] {
                let args =
                    serde_json::to_vec(&serde_json::json!({"environment_id": reference})).unwrap();
                let mut request = per_call_request(tool_name, &args, &[]);
                request.environment_policy = Some(policy.clone());
                request.call.arguments_ref = blobs.put_bytes(args).await.unwrap();
                let result = tools.invoke_call(request).await.unwrap();
                assert_eq!(result.status, ToolCallStatus::Succeeded);
                let output: serde_json::Value = serde_json::from_slice(
                    &blobs
                        .read_bytes(result.output_ref.as_ref().unwrap())
                        .await
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(output["environment_id"], handle);
                if tool_name == "environment_activate" {
                    assert_eq!(
                        result.effects,
                        vec![harness::environment_activate_effect(&EnvironmentId::new(
                            id
                        ))]
                    );
                }
            }
        }
        let job = resolve_job_handle_arg(
            None,
            Some(&policy),
            JobHandleArg {
                environment_id: Some(handle.into()),
                job_id: JobId::new("build").unwrap(),
            },
        )
        .unwrap();
        assert_eq!(job.environment_id, id);
        let result = normalize_job_result(
            blobs.as_ref(),
            NormalizeJobResultInput {
                handle: Some(job),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(result.handle.unwrap().environment_id, handle);
        assert!(
            resolve_job_handle_arg(
                None,
                Some(&test_environment_policy(&["other"])),
                JobHandleArg {
                    environment_id: Some(handle.into()),
                    job_id: JobId::new("build").unwrap(),
                }
            )
            .is_err()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invoke_call_executes_one_environment_control_call() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let catalog = Arc::new(TestCatalog::default());
        let registry = Arc::new(InMemoryEnvironmentRegistryStore::new());
        register_test_environment_provider(registry.as_ref(), "allowed").await;
        open_test_environment(registry.as_ref(), "environment-allowed-1", "allowed", 10).await;
        let resolver = test_resolver(registry.clone());
        let tools = SessionTools::new(blobs.clone(), catalog).with_environment_resolver(resolver);
        let arguments_ref = blobs
            .put_bytes(br#"{}"#.to_vec())
            .await
            .expect("list arguments");
        let request = harness::ToolInvocationCallRequest {
            vfs_working_directory: None,
            session_id: SessionId::new("session-per-call-list"),
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
            batch_id: ToolBatchId::new(1),
            promise_id_base: 1,
            workspace_attachments: Vec::new(),
            active_environment_id: Some(EnvironmentId::new("environment-allowed-1")),
            environment_policy: Some(test_environment_policy(&[
                "environment-allowed-1",
                "environment-allowed-2",
            ])),
            subagents_policy: None,
            code_mode_policy: None,
            call: harness::ToolInvocationRequest {
                builtin: Some(test_builtin_runtime()),
                call_id: ToolCallId::new("call-environment-list"),
                tool_id: Some(test_tool_id(ENVIRONMENT_LIST_TOOL_NAME)),
                tool_name: ToolName::new(ENVIRONMENT_LIST_TOOL_NAME),
                arguments_ref,
                workflow_tool: None,
                promise_control: None,
                remote_mcp: None,
            },
            sibling_tool_ids: Vec::new(),
            execution: harness::ToolExecutionSpec::default(),
        };

        let result = tools.invoke_call(request).await.expect("invoke call");

        assert_eq!(result.status, ToolCallStatus::Succeeded);
        let output: serde_json::Value = serde_json::from_slice(
            &blobs
                .read_bytes(result.output_ref.as_ref().expect("output"))
                .await
                .expect("read output"),
        )
        .expect("decode output");
        assert_eq!(
            output["environments"][0]["environment_id"],
            "environment-allowed-1"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn per_call_environment_tool_reports_not_ready_instead_of_running() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let catalog = Arc::new(TestCatalog::default());
        let registry = Arc::new(InMemoryEnvironmentRegistryStore::new());
        register_test_environment_provider(registry.as_ref(), "allowed").await;
        // Created but never observed: the environment is still provisioning.
        registry
            .create_environment(test_create_environment(
                "environment-pending",
                "allowed",
                10,
            ))
            .await
            .expect("create environment");
        let resolver = test_resolver(registry.clone());
        let tools = SessionTools::new(blobs.clone(), catalog).with_environment_resolver(resolver);
        let arguments_ref = blobs
            .put_bytes(br#"{"path":"README.md"}"#.to_vec())
            .await
            .expect("read_file arguments");
        let request = harness::ToolInvocationCallRequest {
            vfs_working_directory: None,
            session_id: SessionId::new("session-per-call-not-ready"),
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
            batch_id: ToolBatchId::new(1),
            promise_id_base: 1,
            workspace_attachments: Vec::new(),
            active_environment_id: Some(EnvironmentId::new("environment-pending")),
            environment_policy: Some(test_environment_policy(&["environment-pending"])),
            subagents_policy: None,
            code_mode_policy: None,
            call: harness::ToolInvocationRequest {
                builtin: Some(test_builtin_runtime()),
                call_id: ToolCallId::new("call-read-file"),
                tool_id: Some(test_tool_id("read_file")),
                tool_name: ToolName::new("read_file"),
                arguments_ref,
                workflow_tool: None,
                promise_control: None,
                remote_mcp: None,
            },
            sibling_tool_ids: Vec::new(),
            execution: harness::ToolExecutionSpec::default(),
        };

        // Hosted per-call path: the call does not run and reports not-ready.
        for name in ["vfs_materialize", "vfs_capture"] {
            let mut transfer = request.clone();
            transfer.call.tool_id = Some(test_tool_id(name));
            transfer.call.tool_name = ToolName::new(name);
            assert!(matches!(
                tools.invoke_call_execution(transfer).await.unwrap(),
                ToolCallExecution::EnvironmentNotReady { .. }
            ));
        }
        let execution = tools
            .invoke_call_execution(request.clone())
            .await
            .expect("invoke call execution");
        assert!(matches!(
            execution,
            ToolCallExecution::EnvironmentNotReady {
                ref environment_id,
                reason: EnvironmentWaitReason::Provisioning,
                ..
            } if environment_id == "environment-pending"
        ));

        // The generic trait path degrades to an ordinary failed result.
        let result = tools.invoke_call(request).await.expect("invoke call");
        assert_eq!(result.status, harness::ToolCallStatus::Failed);

        // Once open, the gate no longer blocks (the route probe itself is
        // exercised by live tests).
        registry
            .open_environment(OpenEnvironment {
                environment_id: EnvironmentId::new("environment-pending"),
                daemon_build: test_daemon_build(),
                at_ms: 20,
            })
            .await
            .expect("open environment");
        let outcome = tools
            .await_environment_ready(
                &temporal_workflow::AwaitEnvironmentReadyActivityRequest {
                    session_id: SessionId::new("session-per-call-not-ready"),
                    environment_id: "environment-pending".to_owned(),
                    environment_policy: None,
                },
                tokio::time::Instant::now() + std::time::Duration::from_millis(50),
                || async {},
            )
            .await;
        // No gateway on this runtime, so the probe fails and the bounded wait
        // times out rather than returning a false Ready.
        assert!(matches!(
            outcome,
            temporal_workflow::AwaitEnvironmentReadyActivityResult::TimedOut { .. }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn await_environment_ready_fails_fast_on_a_failed_environment() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let registry = Arc::new(InMemoryEnvironmentRegistryStore::new());
        register_test_environment_provider(registry.as_ref(), "allowed").await;
        open_test_environment(registry.as_ref(), "environment-failed", "allowed", 10).await;
        registry
            .fail_environment(environments::FailEnvironment {
                environment_id: EnvironmentId::new("environment-failed"),
                message: "no capacity".to_owned(),
                daemon_build: None,
                at_ms: 11,
            })
            .await
            .expect("fail environment");
        let resolver = test_resolver(registry.clone());
        let tools = SessionTools::new(blobs, Arc::new(TestCatalog::default()))
            .with_environment_resolver(resolver);
        let outcome = tools
            .await_environment_ready(
                &temporal_workflow::AwaitEnvironmentReadyActivityRequest {
                    session_id: SessionId::new("session-failed"),
                    environment_id: "environment-failed".to_owned(),
                    environment_policy: None,
                },
                tokio::time::Instant::now() + std::time::Duration::from_secs(30),
                || async {},
            )
            .await;
        assert!(matches!(
            outcome,
            temporal_workflow::AwaitEnvironmentReadyActivityResult::Failed { message }
                if message.contains("no capacity")
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invoke_call_rejects_batch_unit_tools() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
        let arguments_ref = blobs
            .put_bytes(br#"{}"#.to_vec())
            .await
            .expect("await arguments");
        let request = harness::ToolInvocationCallRequest {
            vfs_working_directory: None,
            session_id: SessionId::new("session-per-call-await"),
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
            batch_id: ToolBatchId::new(1),
            promise_id_base: 1,
            workspace_attachments: Vec::new(),
            active_environment_id: None,
            environment_policy: None,
            subagents_policy: None,
            code_mode_policy: None,
            call: harness::ToolInvocationRequest {
                builtin: Some(test_builtin_runtime()),
                call_id: ToolCallId::new("call-await"),
                tool_id: Some(test_tool_id(AWAIT_TOOL_NAME)),
                tool_name: ToolName::new(AWAIT_TOOL_NAME),
                arguments_ref,
                workflow_tool: None,
                promise_control: None,
                remote_mcp: None,
            },
            sibling_tool_ids: Vec::new(),
            execution: harness::ToolExecutionSpec::default(),
        };

        let result = tools.invoke_call(request).await.expect("invoke call");

        assert_eq!(result.status, ToolCallStatus::Failed);
        let error = blobs
            .read_text(result.error_ref.as_ref().expect("error ref"))
            .await
            .expect("error text");
        assert!(error.contains("batch-unit execution"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn environment_list_shows_attachments_with_live_registry_state() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let catalog = Arc::new(TestCatalog::default());
        let registry = Arc::new(InMemoryEnvironmentRegistryStore::new());
        register_test_environment_provider(registry.as_ref(), "allowed").await;
        register_test_environment_provider(registry.as_ref(), "denied").await;
        open_test_environment(registry.as_ref(), "environment-allowed-1", "allowed", 10).await;
        open_test_environment(registry.as_ref(), "environment-denied", "denied", 10).await;
        let resolver = test_resolver(registry.clone());
        let tools = SessionTools::new(blobs.clone(), catalog).with_environment_resolver(resolver);
        let arguments_ref = blobs
            .put_bytes(br#"{}"#.to_vec())
            .await
            .expect("list arguments");
        let request = ToolInvocationBatchRequest {
            vfs_working_directory: None,
            session_id: SessionId::new("session-environment-list"),
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
            batch_id: ToolBatchId::new(1),
            promise_id_base: 1,
            active_environment_id: Some(EnvironmentId::new("environment-allowed-1")),
            environment_policy: Some(test_environment_policy(&[
                "environment-allowed-1",
                "environment-allowed-2",
            ])),
            subagents_policy: None,
            code_mode_policy: None,
            workspace_attachments: Vec::new(),
            calls: vec![harness::ToolInvocationRequest {
                builtin: Some(test_builtin_runtime()),
                call_id: ToolCallId::new("call-environment-list"),
                tool_id: Some(test_tool_id(ENVIRONMENT_LIST_TOOL_NAME)),
                tool_name: ToolName::new(ENVIRONMENT_LIST_TOOL_NAME),
                arguments_ref,
                workflow_tool: None,
                promise_control: None,
                remote_mcp: None,
            }],
        };

        let first = invoke_each(&tools, request.clone()).await;
        let first_output: serde_json::Value = serde_json::from_slice(
            &blobs
                .read_bytes(first[0].output_ref.as_ref().expect("first output"))
                .await
                .expect("read first output"),
        )
        .expect("decode first output");
        let first_environments = first_output["environments"]
            .as_array()
            .expect("first environments");
        // Every attachment is listed, never an unattached registry record;
        // a missing record shows as unknown status rather than vanishing.
        assert_eq!(first_environments.len(), 2);
        assert_eq!(
            first_environments[0]["environment_id"],
            "environment-allowed-1"
        );
        assert_eq!(first_environments[0]["active"], true);
        assert_eq!(first_environments[0]["access"], "read, edit, exec, jobs");
        assert_eq!(first_environments[0]["status"], "ready");
        assert_eq!(
            first_environments[1]["environment_id"],
            "environment-allowed-2"
        );
        assert_eq!(first_environments[1]["status"], serde_json::Value::Null);
        assert!(
            !first_environments
                .iter()
                .any(|environment| environment["environment_id"] == "environment-denied")
        );

        open_test_environment(registry.as_ref(), "environment-allowed-2", "allowed", 20).await;
        let second = invoke_each(&tools, request).await;
        let second_output: serde_json::Value = serde_json::from_slice(
            &blobs
                .read_bytes(second[0].output_ref.as_ref().expect("second output"))
                .await
                .expect("read second output"),
        )
        .expect("decode second output");
        let second_environments = second_output["environments"]
            .as_array()
            .expect("second environments");
        assert_eq!(second_environments.len(), 2);
        assert_eq!(second_environments[1]["status"], "ready");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn vfs_relative_paths_use_only_the_configured_directory() {
        for (cwd, succeeds) in [(None, false), (Some("/workspace"), true)] {
            let (blobs, tools, session_id, attachments) =
                session_tools_with_readme_attachment().await;
            let mut request = per_call_request("vfs_read_file", br#"{"path":"README.md"}"#, &[]);
            request.session_id = session_id;
            request.workspace_attachments = attachments;
            request.vfs_working_directory = cwd.map(String::from);
            request.call.arguments_ref = blobs
                .put_bytes(br#"{"path":"README.md"}"#.to_vec())
                .await
                .unwrap();
            let result = tools.invoke_call(request).await.unwrap();
            assert_eq!(result.status == ToolCallStatus::Succeeded, succeeds);
            if succeeds {
                assert!(
                    blobs
                        .read_text(result.output_ref.as_ref().unwrap())
                        .await
                        .unwrap()
                        .contains("hello")
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_tools_read_vfs_workspace_attachment() {
        let (blobs, tools, session_id, workspace_attachments) =
            session_tools_with_readme_attachment().await;
        let arguments_ref = blobs
            .put_bytes(br#"{"path":"README.md","offset":1,"limit":10}"#.to_vec())
            .await
            .expect("arguments");

        let result = invoke_each(
            &tools,
            ToolInvocationBatchRequest {
                vfs_working_directory: Some("/workspace".into()),
                session_id,
                run_id: RunId::new(1),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 1,
                active_environment_id: None,
                environment_policy: None,
                subagents_policy: None,
                code_mode_policy: None,
                workspace_attachments,
                calls: vec![harness::ToolInvocationRequest {
                    builtin: Some(test_builtin_runtime()),
                    call_id: ToolCallId::new("call_1"),
                    tool_id: Some(test_tool_id("vfs_read_file")),
                    tool_name: ToolName::new("vfs_read_file"),
                    arguments_ref,
                    workflow_tool: None,
                    promise_control: None,
                    remote_mcp: None,
                }],
            },
        )
        .await;

        assert_eq!(result[0].status, ToolCallStatus::Succeeded);
        let output = blobs
            .read_text(result[0].output_ref.as_ref().expect("output ref"))
            .await
            .expect("output");
        assert!(output.contains("hello"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_tools_accept_claude_style_vfs_read_tool() {
        let (blobs, tools, session_id, workspace_attachments) =
            session_tools_with_readme_attachment().await;
        let arguments_ref = blobs
            .put_bytes(br#"{"file_path":"README.md","offset":1,"limit":10}"#.to_vec())
            .await
            .expect("arguments");

        let result = invoke_each(
            &tools,
            ToolInvocationBatchRequest {
                vfs_working_directory: Some("/workspace".into()),
                session_id,
                run_id: RunId::new(1),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 1,
                active_environment_id: None,
                environment_policy: None,
                subagents_policy: None,
                code_mode_policy: None,
                workspace_attachments,
                calls: vec![harness::ToolInvocationRequest {
                    builtin: Some(harness::BuiltinToolCallRuntime {
                        spec: harness::BuiltinToolSpec::default(),
                        model: harness::ModelSelection {
                            api_kind: ProviderApiKind::AnthropicMessages,
                            provider_id: "anthropic".into(),
                            model: "claude-test".into(),
                        },
                    }),
                    call_id: ToolCallId::new("call_1"),
                    tool_id: Some(test_tool_id("VfsRead")),
                    tool_name: ToolName::new("VfsRead"),
                    arguments_ref,
                    workflow_tool: None,
                    promise_control: None,
                    remote_mcp: None,
                }],
            },
        )
        .await;

        assert_eq!(result[0].status, ToolCallStatus::Succeeded);
        let output = blobs
            .read_text(result[0].output_ref.as_ref().expect("output ref"))
            .await
            .expect("output");
        assert!(output.contains("hello"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_tools_route_vfs_file_tools_and_environment_process_tools_separately() {
        let (blobs, tools, session_id, workspace_attachments) =
            session_tools_with_readme_attachment().await;
        let process = Arc::new(RecordingProcessExecutor::default());
        let tools = tools.with_environment(test_environment(blobs.clone(), process.clone()));
        let read_args = blobs
            .put_bytes(br#"{"path":"README.md","offset":1,"limit":10}"#.to_vec())
            .await
            .expect("read arguments");
        let process_args = blobs
            .put_bytes(br#"{"argv":["echo","hello"]}"#.to_vec())
            .await
            .expect("process arguments");

        let result = invoke_each(
            &tools,
            ToolInvocationBatchRequest {
                vfs_working_directory: Some("/workspace".into()),
                session_id,
                run_id: RunId::new(1),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 1,
                active_environment_id: Some(EnvironmentId::new("test")),
                environment_policy: Some(test_environment_policy(&["test"])),
                subagents_policy: None,
                code_mode_policy: None,
                workspace_attachments,
                calls: vec![
                    harness::ToolInvocationRequest {
                        builtin: Some(test_builtin_runtime()),
                        call_id: ToolCallId::new("call_read"),
                        tool_id: Some(test_tool_id("vfs_read_file")),
                        tool_name: ToolName::new("vfs_read_file"),
                        arguments_ref: read_args,
                        workflow_tool: None,
                        promise_control: None,
                        remote_mcp: None,
                    },
                    harness::ToolInvocationRequest {
                        builtin: Some(test_builtin_runtime()),
                        call_id: ToolCallId::new("call_process"),
                        // The canonical surface takes argv; `exec_command` is
                        // the Codex-like shape and takes a shell string.
                        tool_id: Some(test_tool_id("run_process")),
                        tool_name: ToolName::new("run_process"),
                        arguments_ref: process_args,
                        workflow_tool: None,
                        promise_control: None,
                        remote_mcp: None,
                    },
                ],
            },
        )
        .await;

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].status, ToolCallStatus::Succeeded);
        if result[1].status != ToolCallStatus::Succeeded {
            let error = blobs
                .read_text(result[1].error_ref.as_ref().expect("process error"))
                .await
                .expect("process error text");
            panic!("process tool failed: {error}");
        }
        let read_output = blobs
            .read_text(result[0].output_ref.as_ref().expect("read output"))
            .await
            .expect("read output text");
        assert!(read_output.contains("hello"));
        let process_visible_ref = visible_tool_result_ref(&result[1]);
        let process_visible = blobs
            .read_text(&process_visible_ref)
            .await
            .expect("process visible text");
        assert!(process_visible.contains("process ok"));
        let requests = process.requests.lock().expect("process lock");
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].argv,
            vec!["echo".to_owned(), "hello".to_owned()]
        );
        assert_eq!(requests[0].cwd, Some(FsPath::new("/workspace").unwrap()));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn await_defers_with_its_workflow_tool_siblings_completed() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let sessions = InMemorySessionStore::new();
        let (session_id, binding) = workflow_tool_session(blobs.as_ref(), &sessions).await;
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
        let wait_args = blobs
            .put_bytes(br#"{"promises":["promise_1"]}"#.to_vec())
            .await
            .expect("await args");
        let workflow_args = blobs
            .put_bytes(br#"{"status":"complete"}"#.to_vec())
            .await
            .expect("workflow args");

        let result = tools
            .invoke_batch(batch_request_of(
                session_id,
                vec![
                    await_call("call_wait", wait_args),
                    workflow_call("call_report", &binding, workflow_args),
                ],
            ))
            .await
            .expect("invoke");

        let ToolBatchOutcome::Parked {
            batch_id,
            call_id,
            completed_results,
            spec,
        } = result
        else {
            panic!("expected parked mixed await batch");
        };
        assert_eq!(batch_id, ToolBatchId::new(1));
        assert_eq!(call_id, ToolCallId::new("call_wait"));
        assert_eq!(spec.promise_ids, vec![harness::PromiseId::new("promise_1")]);
        assert_eq!(completed_results.len(), 1);
        assert_eq!(completed_results[0].call_id, ToolCallId::new("call_report"));
        assert_eq!(completed_results[0].status, ToolCallStatus::Succeeded);
        assert_eq!(
            completed_results[0].effects[0].kind,
            harness::WORKFLOW_TOOL_INVOKE_EFFECT_KIND
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_malformed_await_fails_alone_and_keeps_the_spawn_beside_it() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let binding = subagent_binding(&blobs, SubagentToolKind::Delegate).await;
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
        let mut request = agent_run_batch(
            &blobs,
            &binding,
            br#"{"agent":"reviewer","input":"review this change"}"#,
            Some(subagents_policy(&["reviewer"], Default::default())),
        )
        .await;
        request.calls[0].tool_name = ToolName::new(SubagentToolKind::Delegate.tool_name());
        // `timeout` instead of `timeout_ms`: the argument structs deny unknown fields.
        let wait_args = blobs
            .put_bytes(br#"{"promises":["promise_1"],"timeout":5}"#.to_vec())
            .await
            .unwrap();
        request.calls.push(await_call("call_wait", wait_args));

        let results = tools
            .invoke_batch(request)
            .await
            .expect("a parse failure is not a batch failure")
            .completed_result()
            .expect("nothing to wait for")
            .results;

        assert_eq!(results[0].status, ToolCallStatus::Succeeded);
        assert_eq!(
            results[0].effects[0].kind,
            harness::WORKFLOW_TOOL_INVOKE_EFFECT_KIND
        );
        assert_eq!(results[1].call_id, ToolCallId::new("call_wait"));
        assert_eq!(results[1].status, ToolCallStatus::Failed);
        assert!(
            failure_text(blobs.as_ref(), &results[1])
                .await
                .contains("invalid JSON tool arguments")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_await_whose_arguments_cannot_be_read_keeps_its_workflow_tool_sibling() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let sessions = InMemorySessionStore::new();
        let (session_id, binding) = workflow_tool_session(blobs.as_ref(), &sessions).await;
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
        let workflow_args = blobs
            .put_bytes(br#"{"status":"complete"}"#.to_vec())
            .await
            .unwrap();

        let results = tools
            .invoke_batch(batch_request_of(
                session_id,
                vec![
                    workflow_call("call_report", &binding, workflow_args),
                    await_call("call_wait", BlobRef::from_bytes(b"never stored")),
                ],
            ))
            .await
            .expect("the finished sibling survives")
            .completed_result()
            .expect("nothing to wait for")
            .results;

        assert_eq!(results[0].status, ToolCallStatus::Succeeded);
        assert_eq!(
            results[0].effects[0].kind,
            harness::WORKFLOW_TOOL_INVOKE_EFFECT_KIND
        );
        assert_eq!(results[1].status, ToolCallStatus::Failed);
        assert!(
            failure_text(blobs.as_ref(), &results[1])
                .await
                .contains("read tool arguments")
        );
    }

    // Calls that commit together are checked one by one: a call whose arguments
    // are not one JSON object fails with what the model sent, and its sibling runs.
    #[tokio::test(flavor = "current_thread")]
    async fn batch_calls_whose_arguments_are_not_an_object_fail_alone() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let sessions = InMemorySessionStore::new();
        let (session_id, binding) = workflow_tool_session(blobs.as_ref(), &sessions).await;
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
        let valid = blobs
            .put_bytes(br#"{"status":"complete"}"#.to_vec())
            .await
            .unwrap();
        let cut_off = blobs.put_bytes(br#"{"status":"#.to_vec()).await.unwrap();
        let array = blobs.put_bytes(b"[]".to_vec()).await.unwrap();

        let results = tools
            .invoke_batch(batch_request_of(
                session_id,
                vec![
                    workflow_call("call_cut_off", &binding, cut_off),
                    workflow_call("call_report", &binding, valid),
                    await_call("call_wait", array),
                ],
            ))
            .await
            .expect("dispatch")
            .completed_result()
            .expect("nothing to wait for")
            .results;

        assert_eq!(results[0].call_id.as_str(), "call_cut_off");
        let text = failure_text(blobs.as_ref(), &results[0]).await;
        assert!(text.contains("not valid JSON"), "{text}");
        assert!(text.contains(r#"Arguments received: {"status":"#), "{text}");
        assert_eq!(results[1].status, ToolCallStatus::Succeeded);
        assert_eq!(
            results[1].effects[0].kind,
            harness::WORKFLOW_TOOL_INVOKE_EFFECT_KIND
        );
        assert_eq!(results[2].call_id.as_str(), "call_wait");
        let text = failure_text(blobs.as_ref(), &results[2]).await;
        assert!(text.contains("these are a JSON array"), "{text}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn malformed_arguments_are_the_calls_own_failure_on_every_route() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let registry = Arc::new(InMemoryEnvironmentRegistryStore::new());
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()))
            .with_environment_resolver(test_resolver(registry));
        let malformed = blobs
            .put_bytes(br#"{"unexpected_field":true}"#.to_vec())
            .await
            .unwrap();
        for tool in [
            ::tools::concurrency::SLEEP_TOOL_NAME,
            ::tools::concurrency::CANCEL_TOOL_NAME,
            ::tools::concurrency::DETACH_TOOL_NAME,
            ENVIRONMENT_LIST_TOOL_NAME,
            "job_read",
        ] {
            let mut request = per_call_request(tool, b"{}", &[]);
            request.call.arguments_ref = malformed.clone();
            request.environment_policy = Some(test_environment_policy(&[]));
            let result = tools
                .invoke_call(request)
                .await
                .unwrap_or_else(|error| panic!("{tool} returned an error: {error}"));
            assert_eq!(result.status, ToolCallStatus::Failed, "{tool}");
            assert!(
                failure_text(blobs.as_ref(), &result)
                    .await
                    .contains("invalid JSON tool arguments"),
                "{tool}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn arguments_the_store_cannot_read_stay_an_error() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()));
        let mut request = per_call_request(::tools::concurrency::SLEEP_TOOL_NAME, b"{}", &[]);
        request.call.arguments_ref = BlobRef::from_bytes(b"never stored");
        assert!(tools.invoke_call(request).await.is_err());
    }

    /// The per-call summary of a call's siblings covers every pending call,
    /// including the ones that wait for the batch activity, so the selection rule
    /// cannot be escaped by adding a workflow tool to the batch.
    #[tokio::test(flavor = "current_thread")]
    async fn two_selections_beside_a_workflow_tool_both_fail_with_no_effect() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let sessions = InMemorySessionStore::new();
        let (session_id, binding) = workflow_tool_session(blobs.as_ref(), &sessions).await;
        let registry = Arc::new(InMemoryEnvironmentRegistryStore::new());
        let tools = SessionTools::new(blobs.clone(), Arc::new(TestCatalog::default()))
            .with_environment_resolver(test_resolver(registry));
        let args = |id: &str| {
            let blobs = blobs.clone();
            let bytes = serde_json::to_vec(&serde_json::json!({ "environment_id": id })).unwrap();
            async move { blobs.put_bytes(bytes).await.unwrap() }
        };
        let selection = |call_id: &str, arguments_ref: BlobRef| harness::ToolInvocationRequest {
            builtin: None,
            call_id: ToolCallId::new(call_id),
            tool_id: Some(ToolId::new("environment.activate")),
            tool_name: ToolName::new("environment_activate"),
            arguments_ref,
            workflow_tool: None,
            promise_control: None,
            remote_mcp: None,
        };
        let workflow_args = blobs
            .put_bytes(br#"{"status":"complete"}"#.to_vec())
            .await
            .unwrap();
        let mut batch = batch_request_of(
            session_id,
            vec![
                selection("call_a", args("environment-a").await),
                selection("call_b", args("environment-b").await),
                workflow_call("call_report", &binding, workflow_args),
            ],
        );
        batch.environment_policy =
            Some(test_environment_policy(&["environment-a", "environment-b"]));

        for index in [0, 1] {
            let result = tools
                .invoke_call(batch.call_request(index, Default::default()).unwrap())
                .await
                .expect("selection result");
            assert_eq!(result.status, ToolCallStatus::Failed);
            assert!(result.effects.is_empty());
            assert!(
                blobs
                    .read_text(result.error_ref.as_ref().unwrap())
                    .await
                    .unwrap()
                    .contains("cannot share a batch")
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn await_defers_without_session_store() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let catalog = Arc::new(TestCatalog::default());
        let sessions = Arc::new(InMemorySessionStore::new());
        let parent = SessionId::new("parent_no_fleet_await");
        sessions
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: parent.clone(),
                display_name_source: None,
                display_name: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create parent");
        sessions
            .append(harness::storage::AppendSessionEvents {
                session_id: parent.clone(),
                expected_head: None,
                events: vec![
                    harness::CoreAgentCodec
                        .encode_uncommitted(&harness::UncommittedCoreAgentEvent {
                            observed_at_ms: 3,
                            joins: Default::default(),
                            event: harness::CoreAgentEvent::Promise(
                                harness::PromiseEvent::Created {
                                    promise: harness::Promise {
                                        promise_id: harness::PromiseId::new("promise_1"),
                                        source: harness::PromiseSource::Timer {
                                            fire_at_ms: 60_000,
                                        },
                                        scope: harness::PromiseScope::Session,
                                        ownership: harness::PromiseOwnership::Model,
                                        status: harness::PromiseStatus::Pending,
                                        payload_ref: None,
                                        error_ref: None,
                                        deadline_at_ms: None,
                                    },
                                },
                            ),
                        })
                        .expect("encode promise"),
                ],
            })
            .await
            .expect("append promise");
        let tools = SessionTools::new(blobs.clone(), catalog.clone());
        let wait_args = blobs
            .put_bytes(br#"{"promises":["promise_1"]}"#.to_vec())
            .await
            .expect("await args");

        let result = tools
            .invoke_batch(ToolInvocationBatchRequest {
                vfs_working_directory: None,
                session_id: parent,
                run_id: RunId::new(9),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 1,
                active_environment_id: None,
                environment_policy: None,
                subagents_policy: None,
                code_mode_policy: None,
                workspace_attachments: Vec::new(),
                calls: vec![harness::ToolInvocationRequest {
                    builtin: Some(test_builtin_runtime()),
                    call_id: ToolCallId::new("call_wait"),
                    tool_id: Some(test_tool_id(::tools::concurrency::AWAIT_TOOL_NAME)),
                    tool_name: ToolName::new(::tools::concurrency::AWAIT_TOOL_NAME),
                    arguments_ref: wait_args,
                    workflow_tool: None,
                    promise_control: None,
                    remote_mcp: None,
                }],
            })
            .await
            .expect("invoke");

        let ToolBatchOutcome::Parked {
            call_id,
            completed_results,
            spec,
            ..
        } = result
        else {
            panic!("expected parked await batch");
        };
        assert_eq!(call_id, ToolCallId::new("call_wait"));
        assert!(completed_results.is_empty());
        assert_eq!(spec.promise_ids, vec![harness::PromiseId::new("promise_1")]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_uses_supplied_runtime_without_session_store() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let catalog = Arc::new(TestCatalog::default());
        let parent = SessionId::new("parent_no_fleet_cancel");
        let tools = SessionTools::new(blobs.clone(), catalog.clone());
        let cancel_args = blobs
            .put_bytes(br#"{"promises":["promise_1"]}"#.to_vec())
            .await
            .expect("cancel args");

        let result = invoke_each(
            &tools,
            ToolInvocationBatchRequest {
                vfs_working_directory: None,
                session_id: parent,
                run_id: RunId::new(9),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 1,
                active_environment_id: None,
                environment_policy: None,
                subagents_policy: None,
                code_mode_policy: None,
                workspace_attachments: Vec::new(),
                calls: vec![harness::ToolInvocationRequest {
                    builtin: Some(test_builtin_runtime()),
                    call_id: ToolCallId::new("call_cancel"),
                    tool_id: Some(test_tool_id(::tools::concurrency::CANCEL_TOOL_NAME)),
                    tool_name: ToolName::new(::tools::concurrency::CANCEL_TOOL_NAME),
                    arguments_ref: cancel_args,
                    workflow_tool: None,
                    promise_control: Some(harness::PromiseControlCallRuntime::v1(vec![
                        harness::PromiseControlRuntime {
                            promise_id: harness::PromiseId::new("promise_1"),
                            state: harness::PromiseControlStateRuntime::Known {
                                ownership: harness::PromiseOwnership::Model,
                                scope: harness::PromiseScope::Session,
                                promise_status: harness::PromiseStatus::Pending,
                            },
                        },
                    ])),
                    remote_mcp: None,
                }],
            },
        )
        .await;

        assert_eq!(result[0].status, ToolCallStatus::Succeeded);
        assert_eq!(result[0].effects.len(), 1);
        assert_eq!(
            result[0].effects[0].kind,
            harness::PROMISE_CANCEL_EFFECT_KIND
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn detach_uses_supplied_runtime_without_session_store() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let catalog = Arc::new(TestCatalog::default());
        let parent = SessionId::new("parent_no_fleet_detach");
        let tools = SessionTools::new(blobs.clone(), catalog.clone());
        let detach_args = blobs
            .put_bytes(br#"{"promises":["promise_1"]}"#.to_vec())
            .await
            .expect("detach args");

        let result = invoke_each(
            &tools,
            ToolInvocationBatchRequest {
                vfs_working_directory: None,
                session_id: parent,
                run_id: RunId::new(1),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 1,
                active_environment_id: None,
                environment_policy: None,
                subagents_policy: None,
                code_mode_policy: None,
                workspace_attachments: Vec::new(),
                calls: vec![harness::ToolInvocationRequest {
                    builtin: Some(test_builtin_runtime()),
                    call_id: ToolCallId::new("call_detach"),
                    tool_id: Some(test_tool_id(::tools::concurrency::DETACH_TOOL_NAME)),
                    tool_name: ToolName::new(::tools::concurrency::DETACH_TOOL_NAME),
                    arguments_ref: detach_args,
                    workflow_tool: None,
                    promise_control: Some(harness::PromiseControlCallRuntime::v1(vec![
                        harness::PromiseControlRuntime {
                            promise_id: harness::PromiseId::new("promise_1"),
                            state: harness::PromiseControlStateRuntime::Known {
                                ownership: harness::PromiseOwnership::Model,
                                scope: harness::PromiseScope::Run {
                                    run_id: RunId::new(1),
                                },
                                promise_status: harness::PromiseStatus::Pending,
                            },
                        },
                    ])),
                    remote_mcp: None,
                }],
            },
        )
        .await;

        if result[0].status != ToolCallStatus::Succeeded {
            let error = if let Some(error_ref) = result[0].error_ref.as_ref() {
                blobs.read_text(error_ref).await.expect("read error")
            } else {
                String::new()
            };
            panic!("detach failed: {error}");
        }
        assert_eq!(result[0].effects.len(), 1);
        assert_eq!(
            result[0].effects[0].kind,
            harness::PROMISE_DETACH_EFFECT_KIND
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sleep_emits_timer_promise_effects_numbered_from_the_batch_base() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let catalog = Arc::new(TestCatalog::default());
        let tools = SessionTools::new(blobs.clone(), catalog);
        let sleep_args = blobs
            .put_bytes(br#"{"ms":50}"#.to_vec())
            .await
            .expect("sleep args");
        let sleep_call = |id: &str| harness::ToolInvocationRequest {
            builtin: Some(test_builtin_runtime()),
            call_id: ToolCallId::new(id),
            tool_id: Some(test_tool_id(::tools::concurrency::SLEEP_TOOL_NAME)),
            tool_name: ToolName::new(::tools::concurrency::SLEEP_TOOL_NAME),
            arguments_ref: sleep_args.clone(),
            workflow_tool: None,
            promise_control: None,
            remote_mcp: None,
        };

        let result = invoke_each(
            &tools,
            ToolInvocationBatchRequest {
                vfs_working_directory: None,
                session_id: SessionId::new("session_sleep"),
                run_id: RunId::new(9),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 5,
                active_environment_id: None,
                environment_policy: None,
                subagents_policy: None,
                code_mode_policy: None,
                workspace_attachments: Vec::new(),
                calls: vec![sleep_call("call_sleep_a"), sleep_call("call_sleep_b")],
            },
        )
        .await;

        // Two promise-creating calls in one batch draw disjoint ids from the
        // harness's base, and the model-visible text names the same handle.
        let mut minted = Vec::new();
        for (index, call_result) in result.iter().enumerate() {
            assert_eq!(call_result.status, ToolCallStatus::Succeeded);
            assert_eq!(call_result.effects.len(), 1);
            let effect = &call_result.effects[0];
            assert_eq!(effect.kind, harness::PROMISE_CREATE_EFFECT_KIND);
            assert_eq!(effect.data.get("source"), Some(&"timer".to_owned()));
            assert!(effect.data.contains_key("fire_at_ms"));
            let promise_id = effect.data.get("promise_id").expect("promise id");
            assert_eq!(promise_id, &format!("promise_{}", 5 + index));
            let visible = blobs
                .read_text(call_result.output_ref.as_ref().expect("output"))
                .await
                .expect("output text");
            assert!(visible.contains(promise_id.as_str()), "{visible}");
            minted.push(promise_id.clone());
        }
        assert_eq!(minted, vec!["promise_5", "promise_6"]);
    }

    #[test]
    fn job_handles_default_to_the_active_environment() {
        let active = EnvironmentId::new("environment_active");
        let resolved = resolve_job_handle_arg(
            Some(&active),
            Some(&test_environment_policy(&[
                "environment_active",
                "environment_other",
            ])),
            JobHandleArg {
                environment_id: None,
                job_id: JobId::new("build").unwrap(),
            },
        )
        .expect("defaults to the active environment");
        assert_eq!(resolved.environment_id, "environment_active");
        assert_eq!(resolved.job_id.as_str(), "build");

        let explicit = resolve_job_handle_arg(
            Some(&active),
            Some(&test_environment_policy(&[
                "environment_active",
                "environment_other",
            ])),
            JobHandleArg {
                environment_id: Some("environment_other".to_owned()),
                job_id: JobId::new("build").unwrap(),
            },
        )
        .expect("explicit environment wins");
        assert_eq!(explicit.environment_id, "environment_other");

        assert!(
            resolve_job_handle_arg(
                None,
                None,
                JobHandleArg {
                    environment_id: None,
                    job_id: JobId::new("build").unwrap(),
                },
            )
            .is_err(),
            "no active environment and no explicit id is a tool error"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_tools_fail_vfs_tool_without_workspace_attachments() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let catalog = Arc::new(TestCatalog::default());
        let tools = SessionTools::new(blobs.clone(), catalog);
        let arguments_ref = BlobRef::from_bytes(b"{}");

        let result = invoke_each(
            &tools,
            ToolInvocationBatchRequest {
                vfs_working_directory: None,
                session_id: SessionId::new("session_1"),
                run_id: RunId::new(1),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 1,
                active_environment_id: None,
                environment_policy: None,
                subagents_policy: None,
                code_mode_policy: None,
                workspace_attachments: Vec::new(),
                calls: vec![harness::ToolInvocationRequest {
                    builtin: Some(test_builtin_runtime()),
                    call_id: ToolCallId::new("call_1"),
                    tool_id: Some(test_tool_id("vfs_read_file")),
                    tool_name: ToolName::new("vfs_read_file"),
                    arguments_ref,
                    workflow_tool: None,
                    promise_control: None,
                    remote_mcp: None,
                }],
            },
        )
        .await;

        assert_eq!(result[0].status, ToolCallStatus::Failed);
        let error = blobs
            .read_text(result[0].error_ref.as_ref().expect("error ref"))
            .await
            .expect("error");
        assert!(error.contains("no_vfs_workspace_attachments"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn web_fetch_runs_without_filesystem_domains() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let catalog = Arc::new(TestCatalog::default());
        let tools = SessionTools::new(blobs.clone(), catalog);
        let arguments_ref = blobs
            .put_bytes(br#"{"url":"http://127.0.0.1:1/","max_chars":1000}"#.to_vec())
            .await
            .expect("arguments");

        let result = invoke_each(
            &tools,
            ToolInvocationBatchRequest {
                vfs_working_directory: None,
                session_id: SessionId::new("session_1"),
                run_id: RunId::new(1),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 1,
                active_environment_id: None,
                environment_policy: None,
                subagents_policy: None,
                code_mode_policy: None,
                workspace_attachments: Vec::new(),
                calls: vec![harness::ToolInvocationRequest {
                    builtin: Some(test_builtin_runtime()),
                    call_id: ToolCallId::new("call_1"),
                    tool_id: Some(test_tool_id("web_fetch")),
                    tool_name: ToolName::new("web_fetch"),
                    arguments_ref,
                    workflow_tool: None,
                    promise_control: None,
                    remote_mcp: None,
                }],
            },
        )
        .await;

        assert_eq!(result[0].status, ToolCallStatus::Failed);
        let error = blobs
            .read_text(result[0].error_ref.as_ref().expect("error ref"))
            .await
            .expect("error");
        assert!(error.contains("non-public"));
        assert!(!error.contains("no_vfs_workspace_attachments"));
    }
}
