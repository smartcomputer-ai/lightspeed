//! Inline tool invocation runtime for CoreAgent tool calls.

use std::sync::Arc;

use async_trait::async_trait;
use harness::{
    CoreAgentIoError, CoreAgentTools, ToolBatchOutcome, ToolCallStatus, ToolInvocationBatchRequest,
    ToolInvocationBatchResult, ToolInvocationRequest, ToolInvocationResult, ToolName,
    storage::{BlobGraphStore, BlobStore, collect_blob_refs, record_contains_edges},
};
use serde_json::Value;

use crate::{
    blobs::BlobTool,
    builtin::{BuiltinTool, BuiltinToolContext, BuiltinToolDomain},
    content::ContentResolver,
    environment::{CommandCall, EnvironmentToolContext, process::ProcessError},
    error::{ToolError, ToolResult},
    fs::{FsError, FsToolContext},
    limits::{ToolLimits, projected},
    runtime::{ToolBinding, ToolCatalog, ToolInvocationOutput, ToolRuntime},
    web::fetch::{WEB_FETCH_LOGICAL_ID, invoke_web_fetch},
};

#[derive(Clone)]
pub struct InlineToolRuntime {
    vfs: Option<FsToolContext>,
    vfs_attachments: Vec<vfs::ResolvedWorkspaceAttachment>,
    environment: Option<EnvironmentToolContext>,
    catalog: ToolCatalog,
    blobs: Arc<dyn BlobStore>,
    blob_graph: Option<Arc<dyn BlobGraphStore>>,
    content_resolver: ContentResolver,
    call_scope: Option<String>,
    /// The first promise that calls of this scope may create, one for each call.
    promise_id_base: Option<u64>,
    /// The command the call continues, already looked up from its promise.
    command: Option<CommandCall>,
    limits: ToolLimits,
}

impl InlineToolRuntime {
    pub fn with_vfs_filesystem(ctx: FsToolContext, catalog: ToolCatalog) -> Self {
        let blobs = ctx.blobs.clone();
        let limits = ctx.limits;
        Self::with_contexts_and_blob_store(Some(ctx), None, blobs, limits, catalog)
    }

    pub fn with_environment(ctx: EnvironmentToolContext, catalog: ToolCatalog) -> Self {
        let blobs = ctx.blobs.clone();
        let limits = ctx.limits;
        Self::with_contexts_and_blob_store(None, Some(ctx), blobs, limits, catalog)
    }

    pub fn with_contexts_and_blob_store(
        vfs: Option<FsToolContext>,
        environment: Option<EnvironmentToolContext>,
        blobs: Arc<dyn BlobStore>,
        limits: ToolLimits,
        catalog: ToolCatalog,
    ) -> Self {
        Self {
            vfs,
            vfs_attachments: Vec::new(),
            environment,
            catalog,
            content_resolver: ContentResolver::new(blobs.clone()),
            blobs,
            blob_graph: None,
            call_scope: None,
            promise_id_base: None,
            command: None,
            limits,
        }
    }

    /// Provider call IDs can repeat in later turns; the names of commands must not.
    pub fn with_call_scope(mut self, request: &ToolInvocationBatchRequest) -> Self {
        self.call_scope = Some(request.call_scope());
        self.promise_id_base = Some(request.promise_id_base);
        self
    }

    /// Continue this command instead of starting one.
    pub fn with_command(mut self, command: CommandCall) -> Self {
        self.command = Some(command);
        self
    }

    fn operation_id(
        &self,
        call: &ToolInvocationRequest,
        environment: &EnvironmentToolContext,
    ) -> String {
        let scope = self
            .call_scope
            .as_deref()
            .or(environment.session_id.as_deref())
            .unwrap_or("local");
        harness::tool_operation_id(scope, call)
    }

    pub fn with_blob_graph(mut self, graph: Arc<dyn BlobGraphStore>) -> Self {
        self.blob_graph = Some(graph.clone());
        let resolver = self.content_resolver.clone().with_blob_graph(graph);
        self.with_content_resolver(resolver)
    }

    /// Recorded aliases are descriptive facts, not a blob access allowlist.
    pub fn with_content_resolver(mut self, resolver: ContentResolver) -> Self {
        if let Some(ctx) = &mut self.vfs {
            *ctx = ctx.clone().with_content_resolver(resolver.clone());
        }
        if let Some(ctx) = self
            .environment
            .as_mut()
            .and_then(|ctx| ctx.filesystem.as_mut())
        {
            *ctx = ctx.clone().with_content_resolver(resolver.clone());
        }
        self.content_resolver = resolver;
        self
    }

    /// Origin metadata from the same mounts used to construct the VFS filesystem.
    pub fn with_vfs_attachments(
        mut self,
        attachments: Vec<vfs::ResolvedWorkspaceAttachment>,
    ) -> Self {
        self.vfs_attachments = attachments;
        self
    }

    pub fn vfs_context(&self) -> Option<&crate::fs::FsToolContext> {
        self.vfs.as_ref()
    }

    pub fn environment_context(&self) -> Option<&EnvironmentToolContext> {
        self.environment.as_ref()
    }

    pub fn catalog(&self) -> &ToolCatalog {
        &self.catalog
    }

    pub async fn invoke_call(
        &self,
        call: &ToolInvocationRequest,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let mut runtime = self.clone();
        if let Some(environment) = runtime.environment.as_mut() {
            let operation_id = self.operation_id(call, environment);
            // Without its command looked up, a continuing call names it as the machine
            // does. It never gets a name of its own.
            let continues = call
                .tool_id
                .as_ref()
                .is_some_and(|id| id.as_str() == harness::CONTINUE_PROCESS_TOOL_ID);
            environment.command = match (&self.command, self.promise_id_base) {
                (Some(command), _) => Some(command.clone()),
                (None, Some(promise)) if !continues => Some(CommandCall {
                    process_id: harness::command_process_id(&operation_id),
                    promise_id: harness::PromiseId::from_number(promise),
                }),
                (None, _) => None,
            };
            environment.operation_id = Some(operation_id);
        }
        runtime.invoke_prepared_call(call).await
    }

    async fn invoke_prepared_call(
        &self,
        call: &ToolInvocationRequest,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let binding = match self.resolve_binding(call) {
            Ok(binding) => binding,
            Err(error) => return self.failed_result_without_context(call, error).await,
        };
        if is_context_free(&binding.logical_id) {
            let arguments = match self.read_arguments_from_blobs(call).await {
                Ok(arguments) => arguments,
                Err(error) => return self.failed_result_without_context(call, error).await,
            };
            return match self
                .invoke_json_with_binding(None, &binding, &call.tool_name, arguments)
                .await
            {
                Ok(output) => self.succeeded_result_without_context(call, output).await,
                Err(error) => self.failed_result_without_context(call, error).await,
            };
        }

        let ctx = match self.resolve_call_context(&binding) {
            Ok(ctx) => ctx,
            Err(error) => return self.target_error_result(call, error).await,
        };
        ctx.drain_tool_effects();
        let arguments = match self.read_arguments(ctx, call).await {
            Ok(arguments) => arguments,
            Err(error) => return self.failed_result(ctx, call, error).await,
        };

        match self
            .invoke_json_with_binding(Some(ctx), &binding, &call.tool_name, arguments)
            .await
        {
            Ok(output) => self.succeeded_result(ctx, call, output).await,
            Err(ToolError::Process(ProcessError::ConnectionLost { message })) => {
                Err(CoreAgentIoError::Retryable {
                    message: format!("the connection to the environment was lost: {message}"),
                    retry_after: None,
                })
            }
            // Nothing was started. Whoever repeats the call looks at the folders first.
            Err(ToolError::Process(error @ ProcessError::FoldersNotReady { .. })) => {
                Err(CoreAgentIoError::Retryable {
                    message: error.to_string(),
                    retry_after: None,
                })
            }
            Err(ToolError::Filesystem(error @ FsError::ConnectionLost { .. }))
                if self.changes_nothing(&binding) =>
            {
                Err(CoreAgentIoError::Retryable {
                    message: error.to_string(),
                    retry_after: None,
                })
            }
            Err(error) => self.failed_result(ctx, call, error).await,
        }
    }

    fn changes_nothing(&self, binding: &ToolBinding) -> bool {
        BuiltinTool::from_binding(
            &binding.logical_id,
            binding.adapter_id.as_deref(),
            binding.tool_name.as_str(),
        )
        .is_some_and(|tool| tool.is_filesystem_operation() && tool.execution_spec().retry_safe)
    }

    fn resolve_binding(&self, call: &ToolInvocationRequest) -> ToolResult<ToolBinding> {
        let builtin = call
            .builtin
            .as_ref()
            .ok_or_else(|| ToolError::InvalidRequest {
                message: "built-in call is missing its admitted settings and turn model".to_owned(),
            })?;
        let id = call
            .tool_id
            .as_ref()
            .ok_or_else(|| ToolError::InvalidRequest {
                message: "built-in call is missing its admitted identity".to_owned(),
            })?;
        crate::definitions::resolve_call_binding(
            id,
            &builtin.spec,
            &crate::runtime::ToolTarget::from(&builtin.model),
            &call.tool_name,
        )
    }

    fn resolve_call_context(&self, binding: &ToolBinding) -> ToolResult<BuiltinToolContext<'_>> {
        let tool = BuiltinTool::from_binding(
            &binding.logical_id,
            binding.adapter_id.as_deref(),
            binding.tool_name.as_str(),
        )
        .ok_or_else(|| ToolError::UnsupportedCapability {
            message: format!("unsupported tool binding: {}", binding.logical_id),
        })?;
        match tool.domain() {
            BuiltinToolDomain::Vfs => self
                .vfs
                .as_ref()
                .map(|filesystem| BuiltinToolContext::Vfs {
                    filesystem,
                    attachments: &self.vfs_attachments,
                })
                .ok_or_else(|| ToolError::InvalidRequest {
                    message: "no_vfs_workspace_attachments".to_owned(),
                }),
            BuiltinToolDomain::Environment => {
                let ctx = self
                    .environment
                    .as_ref()
                    .ok_or_else(|| ToolError::InvalidRequest {
                        message: "no_environment".to_owned(),
                    })?;
                if tool.is_filesystem_operation()
                    && tool.requires_write()
                    && ctx
                        .filesystem
                        .as_ref()
                        .is_some_and(|filesystem| filesystem.fs.access_policy().is_read_only())
                {
                    return Err(ToolError::UnsupportedCapability {
                        message: "environment_filesystem_read_only".to_owned(),
                    });
                }
                Ok(BuiltinToolContext::Environment(ctx))
            }
        }
    }

    async fn read_arguments(
        &self,
        ctx: BuiltinToolContext<'_>,
        call: &ToolInvocationRequest,
    ) -> ToolResult<Value> {
        let bytes = ctx.blobs().read_bytes(&call.arguments_ref).await?;
        object_arguments(&bytes)
    }

    async fn read_arguments_from_blobs(&self, call: &ToolInvocationRequest) -> ToolResult<Value> {
        let bytes = self.blobs.read_bytes(&call.arguments_ref).await?;
        object_arguments(&bytes)
    }

    async fn succeeded_result(
        &self,
        ctx: BuiltinToolContext<'_>,
        call: &ToolInvocationRequest,
        output: ToolInvocationOutput,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let output_bytes = serde_json::to_vec(&output.output_json)
            .map_err(|error| io_error(format!("failed to encode tool output: {error}")))?;
        let output_ref = self.put_blob(ctx, output_bytes).await?;
        self.record_output_edges(&output_ref, &output.output_json)
            .await?;
        let visible = output.model_visible_text.into_bytes();
        let projection = projected(visible, ctx.limits().max_model_visible_output_bytes);
        let model_visible_ref = self.put_blob(ctx, projection.bytes).await?;

        let mut effects = output.effects;
        effects.extend(ctx.drain_tool_effects());

        Ok(ToolInvocationResult {
            duration_ms: None,
            output_bytes: Some(projection.output_bytes),
            truncated: projection.truncated,
            call_id: call.call_id.clone(),
            status: ToolCallStatus::Succeeded,
            output_ref: Some(output_ref),
            model_visible_context_entries: model_visible_entries(
                &call.call_id,
                model_visible_ref,
                &output.attachments,
            ),
            attachments: output.attachments,
            error_ref: None,
            effects,
        })
    }

    async fn failed_result(
        &self,
        ctx: BuiltinToolContext<'_>,
        call: &ToolInvocationRequest,
        error: ToolError,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let projection = projected(
            format!("{error}").into_bytes(),
            ctx.limits().max_model_visible_output_bytes,
        );
        let error_ref = self.put_blob(ctx, projection.bytes).await?;

        Ok(ToolInvocationResult {
            duration_ms: None,
            output_bytes: Some(projection.output_bytes),
            truncated: projection.truncated,
            call_id: call.call_id.clone(),
            status: ToolCallStatus::Failed,
            attachments: Vec::new(),
            output_ref: None,
            model_visible_context_entries: vec![ToolInvocationResult::tool_result_context_entry(
                &call.call_id,
                ToolCallStatus::Failed,
                error_ref.clone(),
            )],
            error_ref: Some(error_ref),
            effects: ctx.drain_tool_effects(),
        })
    }

    async fn succeeded_result_without_context(
        &self,
        call: &ToolInvocationRequest,
        output: ToolInvocationOutput,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let output_bytes = serde_json::to_vec(&output.output_json)
            .map_err(|error| io_error(format!("failed to encode tool output: {error}")))?;
        let output_ref = self.put_blob_bytes(output_bytes).await?;
        self.record_output_edges(&output_ref, &output.output_json)
            .await?;
        let projection = projected(
            output.model_visible_text.into_bytes(),
            self.limits.max_model_visible_output_bytes,
        );
        let model_visible_ref = self.put_blob_bytes(projection.bytes).await?;

        Ok(ToolInvocationResult {
            duration_ms: None,
            output_bytes: Some(projection.output_bytes),
            truncated: projection.truncated,
            call_id: call.call_id.clone(),
            status: ToolCallStatus::Succeeded,
            output_ref: Some(output_ref),
            model_visible_context_entries: model_visible_entries(
                &call.call_id,
                model_visible_ref,
                &output.attachments,
            ),
            attachments: output.attachments,
            error_ref: None,
            effects: output.effects,
        })
    }

    async fn failed_result_without_context(
        &self,
        call: &ToolInvocationRequest,
        error: ToolError,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let projection = projected(
            error.to_string().into_bytes(),
            self.limits.max_model_visible_output_bytes,
        );
        let error_ref = self.put_blob_bytes(projection.bytes).await?;

        Ok(ToolInvocationResult {
            duration_ms: None,
            output_bytes: Some(projection.output_bytes),
            truncated: projection.truncated,
            call_id: call.call_id.clone(),
            status: ToolCallStatus::Failed,
            attachments: Vec::new(),
            output_ref: None,
            model_visible_context_entries: vec![ToolInvocationResult::tool_result_context_entry(
                &call.call_id,
                ToolCallStatus::Failed,
                error_ref.clone(),
            )],
            error_ref: Some(error_ref),
            effects: Vec::new(),
        })
    }

    async fn target_error_result(
        &self,
        call: &ToolInvocationRequest,
        error: ToolError,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        self.failed_result_without_context(call, error).await
    }

    async fn put_blob(
        &self,
        ctx: BuiltinToolContext<'_>,
        bytes: Vec<u8>,
    ) -> Result<harness::BlobRef, CoreAgentIoError> {
        ctx.blobs()
            .put_bytes(bytes)
            .await
            .map_err(|error| io_error(format!("failed to write tool blob: {error}")))
    }

    async fn put_blob_bytes(&self, bytes: Vec<u8>) -> Result<harness::BlobRef, CoreAgentIoError> {
        self.blobs
            .put_bytes(bytes)
            .await
            .map_err(|error| io_error(format!("failed to write tool blob: {error}")))
    }

    async fn record_output_edges(
        &self,
        output_ref: &harness::BlobRef,
        output: &Value,
    ) -> Result<(), CoreAgentIoError> {
        let Some(graph) = self.blob_graph.as_deref() else {
            return Ok(());
        };
        let mut children = Vec::new();
        for child in collect_blob_refs(output) {
            // A read can return arbitrary JSON containing hashes that do not
            // name stored content. Only existing content forms retention edges.
            match self.blobs.retain_blob(&child).await {
                Ok(()) => children.push(child),
                Err(harness::storage::BlobStoreError::NotFound { .. }) => {}
                Err(error) => return Err(io_error(error.to_string())),
            }
        }
        record_contains_edges(Some(graph), output_ref, children)
            .await
            .map_err(|error| io_error(format!("failed to retain tool output content: {error}")))
    }

    async fn invoke_json_with_binding(
        &self,
        ctx: Option<BuiltinToolContext<'_>>,
        binding: &ToolBinding,
        tool_name: &ToolName,
        arguments: Value,
    ) -> ToolResult<ToolInvocationOutput> {
        if binding.logical_id == WEB_FETCH_LOGICAL_ID {
            return invoke_web_fetch(self.blobs.as_ref(), arguments).await;
        }
        if let Some(tool) = BlobTool::from_logical_id(&binding.logical_id) {
            return tool.invoke_json(&self.content_resolver, arguments).await;
        }
        let builtin_tool = BuiltinTool::from_binding(
            &binding.logical_id,
            binding.adapter_id.as_deref(),
            binding.tool_name.as_str(),
        )
        .ok_or_else(|| ToolError::UnsupportedCapability {
            message: format!("unsupported tool binding: {}", binding.logical_id),
        })?;
        let ctx = ctx.ok_or_else(|| ToolError::InvalidRequest {
            message: format!("tool {tool_name} requires its filesystem domain context"),
        })?;
        builtin_tool.invoke_json(ctx, arguments).await
    }
}

#[async_trait]
impl ToolRuntime for InlineToolRuntime {
    async fn invoke_json(
        &self,
        tool_name: &ToolName,
        arguments: Value,
    ) -> ToolResult<ToolInvocationOutput> {
        let binding =
            self.catalog
                .get(tool_name)
                .ok_or_else(|| ToolError::UnsupportedCapability {
                    message: format!("unknown tool: {tool_name}"),
                })?;
        if is_context_free(&binding.logical_id) {
            return self
                .invoke_json_with_binding(None, binding, tool_name, arguments)
                .await;
        }
        let ctx = self.resolve_call_context(binding)?;
        ctx.drain_tool_effects();
        let mut output = self
            .invoke_json_with_binding(Some(ctx), binding, tool_name, arguments)
            .await?;
        output.effects.extend(ctx.drain_tool_effects());
        Ok(output)
    }
}

/// A call's arguments, refused before any tool sees them unless they are one
/// JSON object.
fn object_arguments(bytes: &[u8]) -> ToolResult<Value> {
    match serde_json::from_slice(bytes) {
        Ok(arguments @ Value::Object(_)) => Ok(arguments),
        _ => Err(ToolError::InvalidRequest {
            message: crate::arguments::malformed_arguments_message(bytes).unwrap_or_default(),
        }),
    }
}

fn is_context_free(logical_id: &str) -> bool {
    logical_id == WEB_FETCH_LOGICAL_ID || BlobTool::from_logical_id(logical_id).is_some()
}

#[async_trait]
impl CoreAgentTools for InlineToolRuntime {
    async fn invoke_batch(
        &self,
        request: ToolInvocationBatchRequest,
    ) -> Result<ToolBatchOutcome, CoreAgentIoError> {
        let runtime = self.clone().with_call_scope(&request);
        let mut results = Vec::with_capacity(request.calls.len());
        for (index, call) in request.calls.iter().enumerate() {
            let mut runtime = runtime.clone();
            runtime.promise_id_base = Some(request.promise_id_base + index as u64);
            results.push(runtime.invoke_call(call).await?);
        }
        Ok(ToolBatchOutcome::completed(ToolInvocationBatchResult {
            run_id: request.run_id,
            turn_id: request.turn_id,
            batch_id: request.batch_id,
            results,
        }))
    }
}

/// The tool result entry followed by one media entry per admitted asset, in
/// the order the visible text announces them.
fn model_visible_entries(
    call_id: &harness::ToolCallId,
    model_visible_ref: harness::BlobRef,
    attachments: &[crate::attachments::Attachment],
) -> Vec<harness::ContextEntryInput> {
    let mut entries = Vec::with_capacity(1 + attachments.len());
    entries.push(ToolInvocationResult::tool_result_context_entry(
        call_id,
        ToolCallStatus::Succeeded,
        model_visible_ref,
    ));
    entries.extend(
        attachments
            .iter()
            .filter_map(crate::attachments::Attachment::context_entry),
    );
    entries
}

fn io_error(message: impl Into<String>) -> CoreAgentIoError {
    CoreAgentIoError::Failed {
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use harness::ToolId;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use harness::{
        BlobRef, ContextEntryKind, RunId, SessionId, ToolBatchId, ToolCallId,
        ToolInvocationRequest, ToolInvocationResult, ToolName, TurnId,
        storage::{BlobStore, InMemoryBlobStore},
    };
    use serde_json::json;

    use super::*;
    use crate::builtin::BuiltinToolOperation;
    use crate::environment::EnvironmentToolContext;
    use crate::environment::process::{
        ContinueProcessRequest, ProcessError, ProcessExecResult, ProcessExecutor, ProcessHandle,
        ProcessOutput, ProcessRequest, ProcessSignal, ProcessStatus, StreamOutput,
    };
    use crate::fs::{FileSystem, FsPath, InMemoryFileSystem};
    use crate::runtime::{ToolCatalog, ToolTarget};
    use crate::toolset::{
        BuiltinToolPresentation, BuiltinToolsetConfig, FilesystemToolsetConfig, ToolsetConfig,
        register_toolset,
    };

    #[derive(Default)]
    struct RecordingProcessExecutor {
        requests: Mutex<Vec<ProcessRequest>>,
        continues: Mutex<Vec<ContinueProcessRequest>>,
        /// What the next call fails with.
        failure: Mutex<Option<ProcessError>>,
    }

    #[async_trait]
    impl ProcessExecutor for RecordingProcessExecutor {
        async fn run_process(&self, request: ProcessRequest) -> ProcessExecResult<ProcessOutput> {
            if let Some(failure) = self.failure.lock().expect("lock").take() {
                return Err(failure);
            }
            let running = request.yield_ms == Some(0);
            self.requests.lock().expect("lock").push(request);
            Ok(ProcessOutput {
                status: if running {
                    ProcessStatus::Running
                } else {
                    ProcessStatus::Succeeded
                },
                handle: running.then(|| ProcessHandle::new("proc-1")),
                pid: Some(42),
                exit_code: (!running).then_some(0),
                failure: None,
                stdout: StreamOutput {
                    bytes: b"ok".to_vec(),
                    omitted_at: None,
                },
                stderr: StreamOutput::default(),
                omitted_bytes: 0,
                leftover_processes: Vec::new(),
                missing_variables: Vec::new(),
                workspace_notices: Vec::new(),
            })
        }

        async fn continue_process(
            &self,
            request: ContinueProcessRequest,
        ) -> ProcessExecResult<ProcessOutput> {
            if let Some(failure) = self.failure.lock().expect("lock").take() {
                return Err(failure);
            }
            let killed = request.signal == Some(ProcessSignal::Kill);
            self.continues.lock().expect("lock").push(request);
            Ok(ProcessOutput {
                status: if killed {
                    ProcessStatus::Killed
                } else {
                    ProcessStatus::Succeeded
                },
                handle: None,
                pid: Some(42),
                exit_code: (!killed).then_some(0),
                failure: None,
                stdout: StreamOutput {
                    bytes: b"more".to_vec(),
                    omitted_at: None,
                },
                stderr: StreamOutput::default(),
                omitted_bytes: 0,
                leftover_processes: Vec::new(),
                missing_variables: Vec::new(),
                workspace_notices: Vec::new(),
            })
        }
    }

    fn call(arguments_ref: BlobRef, tool_name: &str) -> ToolInvocationRequest {
        ToolInvocationRequest {
            builtin: Some(harness::BuiltinToolCallRuntime {
                spec: harness::BuiltinToolSpec {
                    settings: json!({"presentation": "canonical"}),
                },
                model: harness::ModelSelection {
                    api_kind: harness::ProviderApiKind::OpenAiResponses,
                    provider_id: "openai".to_owned(),
                    model: "test-model".to_owned(),
                },
            }),
            call_id: ToolCallId::new("call-1"),
            tool_id: Some(ToolId::new(match tool_name {
                "read_file" => "vfs.read_file",
                "web_fetch" => "web.fetch",
                "exec_command" => "env.run_process",
                "write_stdin" => "env.continue_process",
                _ => panic!("unknown test tool {tool_name}"),
            })),
            tool_name: ToolName::new(tool_name),
            arguments_ref,
            workflow_tool: None,
            promise_control: None,
            remote_mcp: None,
            commands: Vec::new(),
        }
    }

    fn batch_request(call: ToolInvocationRequest) -> ToolInvocationBatchRequest {
        ToolInvocationBatchRequest {
            session_id: SessionId::new("session-a"),
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
            batch_id: ToolBatchId::new(1),
            promise_id_base: 1,
            environment: None,
            environment_use: None,
            agents_policy: None,
            universe_policy: None,
            code_mode_policy: None,
            workspace_attachments: Vec::new(),
            calls: vec![call],
        }
    }

    fn workspace_catalog(api_kind: harness::ProviderApiKind) -> ToolCatalog {
        let target = ToolTarget::api_kind(api_kind);
        ToolCatalog::from_registrations(
            &register_toolset(&ToolsetConfig::workspace())
                .expect("toolset")
                .tools,
            &target,
        )
        .expect("catalog")
    }

    fn catalog_for_operations_with_presentation(
        api_kind: harness::ProviderApiKind,
        presentation: BuiltinToolPresentation,
        operations: impl IntoIterator<Item = BuiltinToolOperation>,
    ) -> ToolCatalog {
        let target = ToolTarget::api_kind(api_kind);
        let mut config = ToolsetConfig::empty();
        config.builtin = crate::toolset::BuiltinToolsetConfig::from_operations(operations);
        config.builtin.presentation = presentation;
        ToolCatalog::from_registrations(&register_toolset(&config).expect("toolset").tools, &target)
            .expect("catalog")
    }

    fn fs_context(fs: impl FileSystem + 'static, blobs: Arc<dyn BlobStore>) -> FsToolContext {
        FsToolContext::new(Arc::new(fs), blobs)
    }

    fn runtime_with_vfs(
        fs: impl FileSystem + 'static,
        blobs: Arc<dyn BlobStore>,
        catalog: ToolCatalog,
    ) -> InlineToolRuntime {
        InlineToolRuntime::with_vfs_filesystem(fs_context(fs, blobs), catalog)
    }

    fn web_fetch_catalog() -> ToolCatalog {
        let target = ToolTarget::api_kind(harness::ProviderApiKind::OpenAiResponses);
        let mut config = ToolsetConfig::empty();
        config.web.fetch = true;
        ToolCatalog::from_registrations(&register_toolset(&config).expect("toolset").tools, &target)
            .expect("catalog")
    }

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

    #[tokio::test(flavor = "current_thread")]
    async fn inline_runtime_maps_tool_name_to_builtin_operation() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let fs = InMemoryFileSystem::full_access();
        fs.write_file(&FsPath::new("/file.txt").expect("path"), b"hello".to_vec())
            .await
            .expect("write file");
        let catalog = workspace_catalog(harness::ProviderApiKind::OpenAiResponses);
        let runtime = runtime_with_vfs(fs, blobs.clone(), catalog);

        let output = runtime
            .invoke_json(
                &ToolName::new("read_file"),
                json!({ "path": "/file.txt", "offset": null, "limit": null }),
            )
            .await
            .expect("invoke tool");

        assert!(output.model_visible_text.contains("hello"));
        assert_eq!(output.output_json["text"], "hello");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn inline_runtime_maps_claude_code_like_tool_arguments() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let fs = InMemoryFileSystem::full_access();
        fs.write_file(&FsPath::new("/file.txt").expect("path"), b"hello".to_vec())
            .await
            .expect("write file");
        let target = ToolTarget::api_kind(harness::ProviderApiKind::AnthropicMessages);
        let mut config = ToolsetConfig::empty();
        config.builtin = BuiltinToolsetConfig {
            presentation: BuiltinToolPresentation::ClaudeCodeLike,
            vfs: FilesystemToolsetConfig {
                read_file: true,
                ..FilesystemToolsetConfig::disabled()
            },
            ..BuiltinToolsetConfig::disabled()
        };
        let catalog = ToolCatalog::from_registrations(
            &register_toolset(&config).expect("toolset").tools,
            &target,
        )
        .expect("catalog");
        let runtime = runtime_with_vfs(fs, blobs, catalog);

        let output = runtime
            .invoke_json(
                &ToolName::new("Read"),
                json!({ "file_path": "/file.txt", "offset": null, "limit": null }),
            )
            .await
            .expect("invoke tool");

        assert!(output.model_visible_text.contains("hello"));
        assert_eq!(output.output_json["text"], "hello");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_file_tool_works_on_the_machine_or_in_the_workspaces() {
        let blobs: Arc<dyn BlobStore> = Arc::new(InMemoryBlobStore::new());
        let vfs = InMemoryFileSystem::full_access();
        let environment = InMemoryFileSystem::full_access();
        let path = FsPath::new("/same.txt").expect("path");
        for (fs, content) in [(&vfs, "vfs"), (&environment, "environment")] {
            fs.write_file(&path, content.as_bytes().to_vec())
                .await
                .expect("write");
        }
        let environment = EnvironmentToolContext::new(None, blobs.clone())
            .with_environment_id("environment-a")
            .with_filesystem(fs_context(environment, blobs.clone()));
        let mut machine = ToolsetConfig::empty();
        machine.builtin.environment = crate::toolset::EnvironmentToolsetConfig::basic();
        for (config, expected) in [
            (ToolsetConfig::workspace(), "vfs"),
            (machine, "environment"),
        ] {
            let target = ToolTarget::api_kind(harness::ProviderApiKind::OpenAiResponses);
            let tools = register_toolset(&config).expect("toolset").tools;
            let runtime = InlineToolRuntime::with_contexts_and_blob_store(
                Some(fs_context(vfs.clone(), blobs.clone())),
                Some(environment.clone()),
                blobs.clone(),
                ToolLimits::default(),
                ToolCatalog::from_registrations(&tools, &target).expect("catalog"),
            );
            let output = runtime
                .invoke_json(
                    &ToolName::new("read_file"),
                    json!({ "path": "/same.txt", "offset": null, "limit": null }),
                )
                .await
                .expect("read");
            assert_eq!(output.output_json["text"], expected);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn environment_filesystem_failures_distinguish_missing_and_read_only() {
        let blobs: Arc<dyn BlobStore> = Arc::new(InMemoryBlobStore::new());
        let catalog = catalog_for_operations_with_presentation(
            harness::ProviderApiKind::OpenAiResponses,
            BuiltinToolPresentation::Canonical,
            [BuiltinToolOperation::WriteFile],
        );
        let arguments = json!({ "path": "/file.txt", "content": "new" });

        let unavailable = InlineToolRuntime::with_environment(
            EnvironmentToolContext::new(None, blobs.clone()).with_environment_id("environment-a"),
            catalog.clone(),
        )
        .invoke_json(&ToolName::new("write_file"), arguments.clone())
        .await
        .expect_err("missing filesystem");
        assert!(
            unavailable
                .to_string()
                .contains("environment_filesystem_unavailable")
        );

        let read_only = InMemoryFileSystem::new(crate::fs::FileAccessPolicy::FullReadOnly);
        let read_only = InlineToolRuntime::with_environment(
            EnvironmentToolContext::new(None, blobs.clone())
                .with_environment_id("environment-a")
                .with_filesystem(fs_context(read_only, blobs)),
            catalog,
        )
        .invoke_json(&ToolName::new("write_file"), arguments)
        .await
        .expect_err("read-only filesystem");
        assert!(
            read_only
                .to_string()
                .contains("environment_filesystem_read_only")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn core_tools_reads_arguments_and_writes_result_blobs() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let fs = InMemoryFileSystem::full_access();
        fs.write_file(&FsPath::new("/file.txt").expect("path"), b"hello".to_vec())
            .await
            .expect("write file");
        let catalog = workspace_catalog(harness::ProviderApiKind::OpenAiResponses);
        let runtime = runtime_with_vfs(fs, blobs.clone(), catalog);
        let args_ref = blobs
            .put_bytes(br#"{"path":"/file.txt","offset":null,"limit":null}"#.to_vec())
            .await
            .expect("write args");

        let result = runtime
            .invoke_batch(batch_request(call(args_ref, "read_file")))
            .await
            .expect("invoke batch")
            .completed_result()
            .expect("completed batch")
            .single_result()
            .expect("single result");

        assert_eq!(result.status, ToolCallStatus::Succeeded);
        let visible_ref = visible_tool_result_ref(&result);
        let visible = blobs.read_text(&visible_ref).await.expect("visible text");
        assert!(visible.contains("hello"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reading_an_image_hands_it_to_the_model_as_a_media_entry() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let fs = InMemoryFileSystem::full_access();
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&[9u8; 64]);
        fs.write_file(&FsPath::new("/render.png").expect("path"), png.clone())
            .await
            .expect("write file");
        let catalog = workspace_catalog(harness::ProviderApiKind::OpenAiResponses);
        let runtime = runtime_with_vfs(fs, blobs.clone(), catalog);
        let args_ref = blobs
            .put_bytes(br#"{"path":"/render.png","offset":null,"limit":null}"#.to_vec())
            .await
            .expect("write args");

        let result = runtime
            .invoke_batch(batch_request(call(args_ref, "read_file")))
            .await
            .expect("invoke batch")
            .completed_result()
            .expect("completed batch")
            .single_result()
            .expect("single result");

        assert_eq!(result.status, ToolCallStatus::Succeeded);
        let entries = &result.model_visible_context_entries;
        assert_eq!(entries.len(), 2, "result then its media: {entries:?}");
        let visible = blobs
            .read_text(&entries[0].content.content_ref)
            .await
            .expect("visible text");
        let handle = harness::media::media_handle(&BlobRef::from_bytes(&png));
        assert!(visible.contains(&handle), "{visible}");
        assert!(visible.contains("render.png"), "{visible}");
        let media = &entries[1];
        assert!(matches!(
            media.kind,
            ContextEntryKind::Message {
                role: harness::ContextMessageRole::User
            }
        ));
        assert_eq!(media.content.media_type.as_deref(), Some("image/png"));
        assert_eq!(media.preview.as_deref(), Some("[image: render.png]"));
        assert_eq!(
            blobs
                .read_bytes(&media.content.content_ref)
                .await
                .expect("bytes"),
            png
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn core_tools_invokes_batch_and_writes_result_blobs() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let fs = InMemoryFileSystem::full_access();
        fs.write_file(&FsPath::new("/file.txt").expect("path"), b"hello".to_vec())
            .await
            .expect("write file");
        let catalog = workspace_catalog(harness::ProviderApiKind::OpenAiResponses);
        let runtime = runtime_with_vfs(fs, blobs.clone(), catalog);
        let args_ref = blobs
            .put_bytes(br#"{"path":"/file.txt","offset":null,"limit":null}"#.to_vec())
            .await
            .expect("write args");

        let result = CoreAgentTools::invoke_batch(
            &runtime,
            ToolInvocationBatchRequest {
                session_id: SessionId::new("session-a"),
                run_id: RunId::new(1),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 1,
                environment: None,
                environment_use: None,
                agents_policy: None,
                universe_policy: None,
                code_mode_policy: None,
                workspace_attachments: Vec::new(),
                calls: vec![call(args_ref, "read_file")],
            },
        )
        .await
        .expect("invoke batch")
        .completed_result()
        .expect("completed batch");

        assert_eq!(result.results.len(), 1);
        assert_eq!(result.results[0].status, ToolCallStatus::Succeeded);
        let visible_ref = visible_tool_result_ref(&result.results[0]);
        let visible = blobs.read_text(&visible_ref).await.expect("visible text");
        assert!(visible.contains("hello"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn web_fetch_does_not_require_a_filesystem_domain() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let runtime = InlineToolRuntime::with_contexts_and_blob_store(
            None,
            None,
            blobs.clone(),
            ToolLimits::default(),
            web_fetch_catalog(),
        );
        let args_ref = blobs
            .put_bytes(br#"{"url":"http://127.0.0.1:1/","max_chars":1000}"#.to_vec())
            .await
            .expect("write args");

        let result = runtime
            .invoke_batch(batch_request(call(args_ref, "web_fetch")))
            .await
            .expect("invoke batch")
            .completed_result()
            .expect("completed batch")
            .single_result()
            .expect("single result");

        assert_eq!(result.status, ToolCallStatus::Failed);
        let error_ref = result.error_ref.expect("error ref");
        let error = blobs.read_text(&error_ref).await.expect("error text");
        assert!(error.contains("non-public"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn core_tools_routes_process_tools_to_the_environment() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let process = Arc::new(RecordingProcessExecutor::default());
        let process_ctx: Arc<dyn ProcessExecutor> = process.clone();
        let env_ctx = EnvironmentToolContext::new(Some(process_ctx), blobs.clone());
        let catalog = catalog_for_operations_with_presentation(
            harness::ProviderApiKind::OpenAiResponses,
            BuiltinToolPresentation::Canonical,
            [BuiltinToolOperation::RunProcess],
        );
        let runtime = InlineToolRuntime::with_environment(env_ctx, catalog);
        let args_ref = blobs
            .put_bytes(br#"{"cmd":"echo hello"}"#.to_vec())
            .await
            .expect("write args");

        let result = runtime
            .invoke_batch(batch_request(call(args_ref, "exec_command")))
            .await
            .expect("invoke batch")
            .completed_result()
            .expect("completed batch")
            .single_result()
            .expect("single result");

        assert_eq!(result.status, ToolCallStatus::Succeeded);
        let visible_ref = visible_tool_result_ref(&result);
        let visible = blobs.read_text(&visible_ref).await.expect("visible text");
        assert!(visible.contains("Process exited with code 0\nOutput:\nok"));
        let requests = process.requests.lock().expect("lock");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].argv, ["bash", "-lc", "echo hello"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn claude_code_like_process_tools_dispatch_by_variant() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let process = Arc::new(RecordingProcessExecutor::default());
        let process_ctx: Arc<dyn ProcessExecutor> = process.clone();
        let env_ctx = EnvironmentToolContext::new(Some(process_ctx), blobs.clone());
        let catalog = catalog_for_operations_with_presentation(
            harness::ProviderApiKind::AnthropicMessages,
            BuiltinToolPresentation::ProviderDefault,
            [
                BuiltinToolOperation::RunProcess,
                BuiltinToolOperation::ContinueProcess,
            ],
        );
        let runtime = InlineToolRuntime::with_environment(env_ctx, catalog);

        let started = runtime
            .invoke_json(
                &ToolName::new("Bash"),
                json!({ "command": "sleep 5", "run_in_background": true }),
            )
            .await
            .expect("Bash");
        assert!(
            started
                .model_visible_text
                .contains("Command running in background with ID: proc-1")
        );
        assert!(started.model_visible_text.contains("BashOutput"));
        assert!(started.model_visible_text.contains("KillShell"));

        let read = runtime
            .invoke_json(&ToolName::new("BashOutput"), json!({ "bash_id": "proc-1" }))
            .await
            .expect("BashOutput");
        assert!(read.model_visible_text.contains("[exited with code 0]"));

        let killed = runtime
            .invoke_json(&ToolName::new("KillShell"), json!({ "shell_id": "proc-1" }))
            .await
            .expect("KillShell");
        assert!(killed.model_visible_text.ends_with("[killed]"));

        let requests = process.requests.lock().expect("lock");
        assert_eq!(requests[0].yield_ms, Some(0));
        assert_eq!(requests[0].timeout_ms, None);
        let continues = process.continues.lock().expect("lock");
        assert_eq!(continues.len(), 2);
        assert_eq!(continues[0].signal, None);
        assert_eq!(continues[1].signal, Some(ProcessSignal::Kill));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shell_execution_and_polling_are_the_responses_and_completions_defaults() {
        for api_kind in [
            harness::ProviderApiKind::OpenAiResponses,
            harness::ProviderApiKind::OpenAiCompletions,
        ] {
            let blobs = Arc::new(InMemoryBlobStore::new());
            let process = Arc::new(RecordingProcessExecutor::default());
            let process_ctx: Arc<dyn ProcessExecutor> = process.clone();
            let env_ctx = EnvironmentToolContext::new(Some(process_ctx), blobs.clone());
            let catalog = catalog_for_operations_with_presentation(
                api_kind,
                BuiltinToolPresentation::ProviderDefault,
                [
                    BuiltinToolOperation::RunProcess,
                    BuiltinToolOperation::ContinueProcess,
                ],
            );
            let runtime = InlineToolRuntime::with_environment(env_ctx, catalog);

            let output = runtime
                .invoke_json(
                    &ToolName::new("exec_command"),
                    json!({ "cmd": "echo hi", "yield_time_ms": 250 }),
                )
                .await
                .expect("exec_command");
            assert!(output.model_visible_text.starts_with("Wall time: "));
            assert!(
                output
                    .model_visible_text
                    .contains("Process exited with code 0\nOutput:\nok")
            );
            {
                let requests = process.requests.lock().expect("lock");
                assert_eq!(requests[0].argv, ["bash", "-lc", "echo hi"]);
                assert_eq!(requests[0].yield_ms, Some(250));
                assert_eq!(requests[0].timeout_ms, None);
            }

            let polled = runtime
                .invoke_json(
                    &ToolName::new("write_stdin"),
                    json!({ "promise": "proc-1", "chars": "" }),
                )
                .await
                .expect("write_stdin");
            assert!(
                polled
                    .model_visible_text
                    .contains("Process exited with code 0")
            );
            let continues = process.continues.lock().expect("lock");
            assert_eq!(continues[0].input, None);
            assert_eq!(continues[0].wait_ms, Some(60_000));
        }
    }

    /// A runtime whose environment runs commands with `process`, for calls that
    /// bring their own tool settings.
    fn command_runtime(
        process: &Arc<RecordingProcessExecutor>,
        blobs: &Arc<InMemoryBlobStore>,
    ) -> InlineToolRuntime {
        InlineToolRuntime::with_environment(
            EnvironmentToolContext::new(Some(process.clone()), blobs.clone())
                .with_environment_id("env-1"),
            ToolCatalog::new(),
        )
    }

    async fn command_call(
        blobs: &InMemoryBlobStore,
        call_id: &str,
        tool_name: &str,
        arguments: Value,
    ) -> ToolInvocationRequest {
        let arguments_ref = blobs
            .put_bytes(serde_json::to_vec(&arguments).unwrap())
            .await
            .unwrap();
        ToolInvocationRequest {
            call_id: ToolCallId::new(call_id),
            ..call(arguments_ref, tool_name)
        }
    }

    async fn completed(
        runtime: &InlineToolRuntime,
        request: ToolInvocationBatchRequest,
    ) -> Vec<ToolInvocationResult> {
        runtime
            .invoke_batch(request)
            .await
            .expect("invoke batch")
            .completed_result()
            .expect("completed batch")
            .results
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_repeated_start_names_the_same_command_and_every_other_call_a_new_one() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let process = Arc::new(RecordingProcessExecutor::default());
        let runtime = command_runtime(&process, &blobs);
        let mut request = batch_request(
            command_call(&blobs, "call-1", "exec_command", json!({"cmd": "make"})).await,
        );
        request
            .calls
            .push(command_call(&blobs, "call-2", "exec_command", json!({"cmd": "make"})).await);
        let mut next_turn = request.clone();
        next_turn.turn_id = TurnId::new(2);

        for request in [request.clone(), request, next_turn] {
            completed(&runtime, request).await;
        }

        let requests = process.requests.lock().unwrap();
        let ids = requests
            .iter()
            .map(|request| request.process_id.clone().expect("a chosen name"))
            .collect::<Vec<_>>();
        for id in &ids {
            let digits = id.strip_prefix("cmd-").expect("prefix");
            assert_eq!(digits.len(), 32, "{id}");
            assert!(digits.bytes().all(|byte| byte.is_ascii_hexdigit()), "{id}");
        }
        assert_eq!(
            ids[0..2],
            ids[2..4],
            "a repeated attempt finds its commands"
        );
        let distinct = ids.iter().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            distinct.len(),
            4,
            "the same text in another call or turn is another command: {ids:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn every_command_left_running_gets_the_promise_of_its_call() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let process = Arc::new(RecordingProcessExecutor::default());
        let runtime = command_runtime(&process, &blobs);
        let mut request = batch_request(
            command_call(
                &blobs,
                "call-1",
                "exec_command",
                json!({"cmd": "npm run dev", "yield_time_ms": 0}),
            )
            .await,
        );
        for (call_id, arguments) in [
            ("call-2", json!({"cmd": "true"})),
            ("call-3", json!({"cmd": "npm test", "yield_time_ms": 0})),
        ] {
            request
                .calls
                .push(command_call(&blobs, call_id, "exec_command", arguments).await);
        }
        request.promise_id_base = 7;

        let results = completed(&runtime, request).await;
        assert!(results[1].effects.is_empty(), "it finished in time");
        let requests = process.requests.lock().unwrap().clone();
        for (index, promise, command) in [(0, 7, "npm run dev"), (2, 9, "npm test")] {
            let promise_id = harness::PromiseId::from_number(promise);
            assert_eq!(
                results[index].effects,
                [harness::promise_create_effect(
                    &promise_id,
                    &harness::PromiseSource::Process {
                        environment_id: harness::EnvironmentId::new("env-1"),
                        process_id: requests[index].process_id.clone().unwrap(),
                        command: command.to_owned(),
                    },
                    None,
                )]
            );
            let visible = blobs
                .read_text(&visible_tool_result_ref(&results[index]))
                .await
                .unwrap();
            assert!(
                visible.contains(&format!("Process running as {promise_id}\n")),
                "{visible}"
            );
            assert!(
                !visible.contains("proc-1"),
                "the machine's name stays hidden: {visible}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_call_that_sees_the_end_of_a_command_settles_its_promise_with_its_own_result() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let process = Arc::new(RecordingProcessExecutor::default());
        let promise_id = harness::PromiseId::from_number(7);
        let runtime = command_runtime(&process, &blobs).with_command(CommandCall {
            process_id: "cmd-1".to_owned(),
            promise_id: promise_id.clone(),
        });
        let request = batch_request(
            command_call(
                &blobs,
                "call-1",
                "write_stdin",
                json!({"promise": "promise_7"}),
            )
            .await,
        );

        let result = completed(&runtime, request).await.remove(0);

        assert_eq!(
            process.continues.lock().unwrap()[0].handle,
            ProcessHandle::new("cmd-1"),
            "the machine only knows its own name of the command"
        );
        let output_ref = result.output_ref.clone().expect("stored output");
        assert_eq!(
            result.effects,
            [harness::promise_settle_effect(
                &promise_id,
                output_ref.clone(),
                "finished with exit code 0".to_owned(),
            )]
        );
        let payload = blobs.read_bytes(&output_ref).await.expect("payload");
        assert_eq!(
            crate::builtin::command_payload_text(&payload).as_deref(),
            Some("more\n[exited with code 0]"),
            "a later await shows the same result"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn errors_about_a_command_name_its_promise() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let process = Arc::new(RecordingProcessExecutor::default());
        let runtime = command_runtime(&process, &blobs).with_command(CommandCall {
            process_id: "cmd-1".to_owned(),
            promise_id: harness::PromiseId::from_number(7),
        });
        let handle = ProcessHandle::new("cmd-1");
        for failure in [
            ProcessError::UnknownHandle {
                handle: handle.clone(),
            },
            ProcessError::StdinClosed { handle },
        ] {
            *process.failure.lock().unwrap() = Some(failure);
            let arguments = json!({"promise": "promise_7", "chars": "y\n"});
            let request =
                batch_request(command_call(&blobs, "call-1", "write_stdin", arguments).await);
            let failed = completed(&runtime, request).await.remove(0);
            assert_eq!(failed.status, ToolCallStatus::Failed);
            let error = blobs
                .read_text(&failed.error_ref.expect("error"))
                .await
                .unwrap();
            assert!(error.contains("promise_7"), "{error}");
            assert!(!error.contains("cmd-1"), "{error}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_continuing_call_never_takes_the_name_of_a_new_command() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let process = Arc::new(RecordingProcessExecutor::default());
        let request = batch_request(
            command_call(
                &blobs,
                "call-1",
                "write_stdin",
                json!({"promise": "proc-1"}),
            )
            .await,
        );

        let result = completed(&command_runtime(&process, &blobs), request)
            .await
            .remove(0);

        assert_eq!(
            process.continues.lock().unwrap()[0].handle,
            ProcessHandle::new("proc-1")
        );
        assert!(result.effects.is_empty(), "there is no promise to settle");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_lost_connection_is_no_answer_for_the_model_and_a_failure_is() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let process = Arc::new(RecordingProcessExecutor::default());
        let runtime = command_runtime(&process, &blobs);
        for (tool_name, arguments) in [
            ("exec_command", json!({"cmd": "make"})),
            ("write_stdin", json!({"promise": "proc-1"})),
        ] {
            let request = batch_request(command_call(&blobs, "call-1", tool_name, arguments).await);
            for unanswered in [
                ProcessError::ConnectionLost {
                    message: "reset".to_owned(),
                },
                ProcessError::FoldersNotReady {
                    message: "it has to be filled".to_owned(),
                },
            ] {
                *process.failure.lock().unwrap() = Some(unanswered);
                assert!(matches!(
                    runtime.invoke_batch(request.clone()).await,
                    Err(CoreAgentIoError::Retryable { .. })
                ));
            }

            *process.failure.lock().unwrap() = Some(ProcessError::Failed {
                message: "no such directory".to_owned(),
            });
            let failed = completed(&runtime, request).await.remove(0);
            assert_eq!(failed.status, ToolCallStatus::Failed);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recorded_completions_patches_execute_in_their_original_filesystem_domain() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let vfs = InMemoryFileSystem::full_access();
        let environment = InMemoryFileSystem::full_access();
        let path = FsPath::new("/example.py").unwrap();
        for fs in [&vfs, &environment] {
            fs.write_file(&path, b"def greeting():\n    return \"Hello\"\n".to_vec())
                .await
                .unwrap();
        }
        let target = ToolTarget::api_kind(harness::ProviderApiKind::OpenAiCompletions);
        let description = BuiltinTool::environment_canonical(BuiltinToolOperation::ApplyPatch)
            .definition(&target, false)
            .unwrap()
            .description
            .unwrap();
        let example = description
            .split_once("Example patch text:\n")
            .unwrap()
            .1
            .split("\n\n")
            .next()
            .unwrap()
            .replace("src/example.py", "/example.py");
        let arguments_ref = blobs
            .put_bytes(serde_json::to_vec(&json!({"patch":example})).unwrap())
            .await
            .unwrap();
        let runtime = InlineToolRuntime::with_contexts_and_blob_store(
            Some(fs_context(vfs.clone(), blobs.clone())),
            Some(
                EnvironmentToolContext::new(None, blobs.clone())
                    .with_filesystem(fs_context(environment.clone(), blobs.clone())),
            ),
            blobs,
            ToolLimits::default(),
            ToolCatalog::new(),
        );
        for (id, name, fs) in [
            ("vfs.apply_patch", "apply_patch", &vfs),
            ("env.apply_patch", "apply_patch", &environment),
        ] {
            let mut request = call(arguments_ref.clone(), "exec_command");
            request.tool_id = Some(ToolId::new(id));
            request.tool_name = ToolName::new(name);
            let builtin = request.builtin.as_mut().unwrap();
            builtin.model.api_kind = harness::ProviderApiKind::OpenAiCompletions;
            builtin.spec.settings = json!({});
            let restored = serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
            let result = runtime.invoke_call(&restored).await.unwrap();
            assert_eq!(result.status, ToolCallStatus::Succeeded);
            assert_eq!(
                fs.read_file_text(&path).await.unwrap(),
                "def greeting():\n    return \"Hello, world!\"\n"
            );
            if id == "vfs.apply_patch" {
                assert_eq!(
                    environment.read_file_text(&path).await.unwrap(),
                    "def greeting():\n    return \"Hello\"\n"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn core_tools_fail_process_tools_without_an_environment() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let catalog = catalog_for_operations_with_presentation(
            harness::ProviderApiKind::OpenAiResponses,
            BuiltinToolPresentation::Canonical,
            [BuiltinToolOperation::RunProcess],
        );
        let runtime = InlineToolRuntime::with_contexts_and_blob_store(
            None,
            None,
            blobs.clone(),
            ToolLimits::default(),
            catalog,
        );
        let args_ref = blobs
            .put_bytes(br#"{"cmd":"echo hello"}"#.to_vec())
            .await
            .expect("write args");

        let result = runtime
            .invoke_batch(batch_request(call(args_ref, "exec_command")))
            .await
            .expect("invoke batch")
            .completed_result()
            .expect("completed batch")
            .single_result()
            .expect("single result");

        assert_eq!(result.status, ToolCallStatus::Failed);
        let error_ref = result.error_ref.expect("error ref");
        let error = blobs.read_text(&error_ref).await.expect("error text");
        assert!(error.contains("no_environment"));
    }
    #[tokio::test(flavor = "current_thread")]
    async fn serialized_calls_preserve_one_shot_policy_without_a_runtime_catalog() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let process = Arc::new(RecordingProcessExecutor::default());
        let runtime = InlineToolRuntime::with_environment(
            EnvironmentToolContext::new(Some(process.clone()), blobs.clone()),
            ToolCatalog::new(),
        );
        let arguments_ref = blobs
            .put_bytes(br#"{"cmd":"echo hello"}"#.to_vec())
            .await
            .unwrap();
        let mut good = call(arguments_ref, "exec_command");
        good.builtin.as_mut().unwrap().spec.settings = json!({"one_shot": true});
        let mut wrong_alias = good.clone();
        wrong_alias.call_id = ToolCallId::new("unadvertised-call");
        wrong_alias.tool_name = ToolName::new("Bash");
        let mut request = batch_request(good);
        request.calls.insert(0, wrong_alias);
        let serialized = serde_json::to_vec(&request).expect("serialize activity input");
        let restored = serde_json::from_slice(&serialized).expect("restore activity input");
        let result = runtime
            .invoke_batch(restored)
            .await
            .unwrap()
            .completed_result()
            .unwrap();
        assert_eq!(result.results[0].status, ToolCallStatus::Failed);
        assert_eq!(result.results[1].status, ToolCallStatus::Succeeded);
        let requests = process.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "unadvertised aliases cannot execute");
        assert_eq!(
            requests[0].yield_ms,
            Some(ToolLimits::default().max_process_timeout_ms),
            "one-shot calls use the bounded wait-to-exit ceiling, not the interactive yield"
        );
        assert_eq!(
            requests[0].timeout_ms,
            Some(ToolLimits::default().default_process_timeout_ms)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn serialized_continuations_preserve_the_original_poll_and_kill_variants() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let process = Arc::new(RecordingProcessExecutor::default());
        let runtime = InlineToolRuntime::with_environment(
            EnvironmentToolContext::new(Some(process.clone()), blobs.clone()),
            ToolCatalog::new(),
        );
        for (name, arguments) in [
            ("BashOutput", json!({"bash_id":"proc-1"})),
            ("KillShell", json!({"shell_id":"proc-1"})),
        ] {
            let arguments_ref = blobs
                .put_bytes(serde_json::to_vec(&arguments).unwrap())
                .await
                .unwrap();
            let mut request = call(arguments_ref, "write_stdin");
            request.tool_name = ToolName::new(name);
            request.builtin.as_mut().unwrap().model.api_kind =
                harness::ProviderApiKind::AnthropicMessages;
            request.builtin.as_mut().unwrap().spec.settings = json!({});
            let restored = serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
            let result = runtime.invoke_call(&restored).await.unwrap();
            assert_eq!(result.status, ToolCallStatus::Succeeded);
            let visible = blobs
                .read_text(&visible_tool_result_ref(&result))
                .await
                .unwrap();
            assert!(visible.ends_with(if name == "KillShell" {
                "[killed]"
            } else {
                "[exited with code 0]"
            }));
        }
        let requests = process.continues.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].signal, None);
        assert_eq!(requests[1].signal, Some(ProcessSignal::Kill));
    }
}
