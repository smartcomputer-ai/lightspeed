//! Code-role activities. Session authority stays behind the generic code-tool
//! protocol; these activities consume only the invocation's pinned CAS context.

use std::{sync::Arc, time::Duration};

use harness::{
    BlobRef, PromiseResolution,
    storage::{BlobStore, BlobStoreError, record_contains_edges},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use temporal_workflow::{
    ACTIVITY_CODE_FINALIZE, ACTIVITY_CODE_PREPARE, ACTIVITY_CODE_RUN, CodeExecutionDescriptor,
    CodeExecutionInterruption, CodeExecutionLimits, CodeExecutionTerminal,
    CodeFinalizeActivityRequest, CodePrepareActivityRequest, CodePrepareActivityResult,
    CodeRunActivityResult, CodeToolClient, CodeToolRejectionKind, CodeToolScopeReport,
    CodeToolScopeReportRequest, OpenCodeToolScopeRequest, WorkflowToolStartArgs,
};
use temporalio_macros::activities;
use temporalio_sdk::{
    ApplicationFailure,
    activities::{ActivityContext, ActivityError},
};
use tokio::sync::Semaphore;
use tools::code::{
    CODE_EXECUTE_WORKFLOW_SEMANTIC_TYPE, CODE_EXECUTE_WORKFLOW_TOOL_ID, CodeExecutionContextV1,
};
use tools::content::StoredContent;

use super::universes::WorkerUniverses;
use crate::{
    code::{Cancellation, CodeRunReport, CodeRunner, CodeToolCatalog, read_bounded},
    gateway::GatewayAgentApi,
    universe::UniverseRuntime,
};

const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
const PREPARE_TIMEOUT: Duration = Duration::from_secs(45);
const PINNED_CONTEXT_MAX_BYTES: u64 = 1024 * 1024;
const REPORT_MAX_BYTES: u64 = 64 * 1024 * 1024;

pub struct CodeWorkerActivities {
    universes: WorkerUniverses,
    /// Shared across all universes, including when this role shares a process.
    capacity: Arc<Semaphore>,
}

impl CodeWorkerActivities {
    pub fn for_universe(
        universe_id: uuid::Uuid,
        api: Arc<GatewayAgentApi>,
        max_concurrent_executions: usize,
    ) -> anyhow::Result<Self> {
        Self::new(
            WorkerUniverses::Fixed { universe_id, api },
            max_concurrent_executions,
        )
    }

    pub fn with_runtime(
        runtime: Arc<UniverseRuntime>,
        max_concurrent_executions: usize,
    ) -> anyhow::Result<Self> {
        Self::new(WorkerUniverses::Runtime(runtime), max_concurrent_executions)
    }

    fn new(universes: WorkerUniverses, capacity: usize) -> anyhow::Result<Self> {
        anyhow::ensure!(
            capacity > 0 && capacity <= Semaphore::MAX_PERMITS,
            "code interpreter capacity must be positive and representable"
        );
        Ok(Self {
            universes,
            capacity: Arc::new(Semaphore::new(capacity)),
        })
    }

    fn runner(&self, api: &GatewayAgentApi) -> CodeRunner {
        CodeRunner::with_shared_capacity(
            api.temporal_client().clone(),
            api.store().clone(),
            self.capacity.clone(),
            CLEANUP_TIMEOUT,
        )
    }
}

#[activities]
impl CodeWorkerActivities {
    #[activity(name = ACTIVITY_CODE_PREPARE)]
    pub async fn code_prepare(
        self: Arc<Self>,
        ctx: ActivityContext,
        request: CodePrepareActivityRequest,
    ) -> Result<CodePrepareActivityResult, ActivityError> {
        require_activity_owner(&ctx, request.start.universe_id, &request.start.execution_id)?;
        let work = async {
            let api = self.universes.api_for(request.start.universe_id).await?;
            let result = tokio::time::timeout(PREPARE_TIMEOUT, prepare(&api, &request.start))
                .await
                .map_err(|_| retryable("code preparation timed out"))?;
            match result {
                Ok(descriptor) => Ok(CodePrepareActivityResult::Prepared { descriptor }),
                Err(PreparationError::Invalid(message)) => {
                    let error_ref = api
                        .store()
                        .put_bytes(message.into_bytes())
                        .await
                        .map_err(retryable)?;
                    Ok(CodePrepareActivityResult::Rejected { error_ref })
                }
                Err(error) => Err(retryable(error)),
            }
        };
        tokio::pin!(work);
        let heartbeat = heartbeat(&ctx);
        tokio::pin!(heartbeat);
        tokio::select! {
            result = &mut work => result,
            () = &mut heartbeat => unreachable!("heartbeats run until activity exits"),
            () = ctx.cancelled() => Err(ActivityError::cancelled()),
        }
    }

    #[activity(name = ACTIVITY_CODE_RUN)]
    pub async fn code_run(
        self: Arc<Self>,
        ctx: ActivityContext,
        descriptor: CodeExecutionDescriptor,
    ) -> Result<CodeRunActivityResult, ActivityError> {
        // Never replay source after a worker failure, even if an incorrectly
        // configured caller supplies a retry policy.
        validate_attempt(ctx.info().attempt)?;
        descriptor.validate().map_err(non_retryable)?;
        let (universe_id, _) =
            temporal_workflow::split_workflow_id(&descriptor.session_workflow_id)
                .ok_or_else(|| non_retryable("invalid parent session identity"))?;
        require_activity_owner(&ctx, universe_id, &descriptor.execution_id)?;
        let cancellation = Cancellation::default();
        let work = async {
            let api = self.universes.api_for(universe_id).await?;
            let runner = self.runner(&api);
            let report = runner
                .run_once(descriptor.clone(), cancellation.clone())
                .await
                .map_err(non_retryable)?;
            let succeeded = report.execution.error.is_none() && report.cleanup_error.is_none();
            let report_ref = store_run_report(api.store().as_ref(), &descriptor, &report).await?;
            Ok(CodeRunActivityResult {
                report_ref,
                succeeded,
            })
        };
        tokio::pin!(work);
        let heartbeats = heartbeat(&ctx);
        tokio::pin!(heartbeats);
        let mut cancellation_received = false;
        loop {
            tokio::select! {
                result = &mut work => return result,
                () = &mut heartbeats => unreachable!("heartbeats run until activity exits"),
                () = ctx.cancelled(), if !cancellation_received => {
                    cancellation_received = true;
                    cancellation.cancel();
                    // Continue heartbeating through cleanup and report storage.
                    // The workflow retains this receipt but records cancellation.
                }
            }
        }
    }

    #[activity(name = ACTIVITY_CODE_FINALIZE)]
    pub async fn code_finalize(
        self: Arc<Self>,
        ctx: ActivityContext,
        request: CodeFinalizeActivityRequest,
    ) -> Result<PromiseResolution, ActivityError> {
        require_activity_owner(&ctx, request.start.universe_id, &request.start.execution_id)?;
        let work = async {
            let api = self.universes.api_for(request.start.universe_id).await?;
            let runner = self.runner(&api);
            finalize(&api, &runner, request).await
        };
        tokio::pin!(work);
        let heartbeats = heartbeat(&ctx);
        tokio::pin!(heartbeats);
        tokio::select! {
            result = &mut work => result,
            () = &mut heartbeats => unreachable!("heartbeats run until activity exits"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum PreparationError {
    #[error("invalid code execution admission: {0}")]
    Invalid(String),
    #[error(transparent)]
    Blob(#[from] BlobStoreError),
    #[error("code scope transport failed: {0}")]
    Transport(String),
}

fn validate_start(start: &WorkflowToolStartArgs) -> Result<(), PreparationError> {
    if start.execution_id.is_empty()
        || start.universe_id != start.invocation.session_universe_id
        || start.holder_workflow_id
            != temporal_workflow::compose_workflow_id(
                start.universe_id,
                &start.invocation.session_id,
            )
        || start.invocation.workflow_tool_id.as_str() != CODE_EXECUTE_WORKFLOW_TOOL_ID
        || start.invocation.semantic_type != CODE_EXECUTE_WORKFLOW_SEMANTIC_TYPE
        || start.invocation.schema_revision != 1
    {
        return Err(PreparationError::Invalid(
            "workflow invocation identity or tool type does not match code execution".into(),
        ));
    }
    Ok(())
}

async fn pinned_context(
    blobs: &dyn BlobStore,
    start: &WorkflowToolStartArgs,
) -> Result<CodeExecutionContextV1, PreparationError> {
    validate_start(start)?;
    let reference = start
        .invocation
        .execution_context_ref
        .as_ref()
        .ok_or_else(|| PreparationError::Invalid("missing pinned execution context".into()))?;
    let bytes = read_bounded(blobs, reference, PINNED_CONTEXT_MAX_BYTES)
        .await
        .map_err(preparation_blob_error)?;
    let context: CodeExecutionContextV1 = serde_json::from_slice(&bytes)
        .map_err(|error| PreparationError::Invalid(error.to_string()))?;
    if context.version != CodeExecutionContextV1::VERSION
        || context.parent_session_id != start.invocation.session_id.as_str()
        || context.parent_run_id != start.invocation.run_id.as_u64()
    {
        return Err(PreparationError::Invalid(
            "pinned execution context identity mismatch".into(),
        ));
    }
    context
        .validate()
        .map_err(|error| PreparationError::Invalid(error.to_string()))?;
    execution_limits(&context)?
        .validate()
        .map_err(|error| PreparationError::Invalid(error.to_string()))?;
    Ok(context)
}

fn preparation_blob_error(error: codemode::HostError) -> PreparationError {
    if error.kind == "storage" {
        PreparationError::Transport(error.message)
    } else {
        PreparationError::Invalid(error.message)
    }
}

fn execution_limits(
    context: &CodeExecutionContextV1,
) -> Result<CodeExecutionLimits, PreparationError> {
    // Both public configurations are JSON records, kept independent of the JS
    // engine. This boundary rejects missing or unknown admitted budget fields.
    serde_json::from_value(
        serde_json::to_value(context.limits)
            .map_err(|error| PreparationError::Invalid(error.to_string()))?,
    )
    .map_err(|error| PreparationError::Invalid(error.to_string()))
}

fn scope_request(
    start: &WorkflowToolStartArgs,
    context: &CodeExecutionContextV1,
) -> OpenCodeToolScopeRequest {
    OpenCodeToolScopeRequest {
        execution_id: start.execution_id.clone(),
        parent_invocation_id: start.invocation.invocation_id.clone(),
        allowed_tools: None,
        max_calls: context.limits.max_tool_calls,
        max_in_flight: context.limits.max_outstanding_tool_calls,
    }
}

async fn prepare(
    api: &GatewayAgentApi,
    start: &WorkflowToolStartArgs,
) -> Result<CodeExecutionDescriptor, PreparationError> {
    let blobs = api.store().as_ref();
    let context = pinned_context(blobs, start).await?;
    let limits = execution_limits(&context)?;
    // Verify source exists, is bounded and immutable before opening admission.
    let source = read_bounded(blobs, &context.source_ref, limits.max_source_bytes)
        .await
        .map_err(preparation_blob_error)?;
    std::str::from_utf8(&source).map_err(|error| PreparationError::Invalid(error.to_string()))?;
    let code_tools = CodeToolClient::new(
        api.temporal_client().clone(),
        start.holder_workflow_id.clone(),
    );
    let scope = code_tools
        .open_scope(scope_request(start, &context), Default::default())
        .await
        .map_err(|error| PreparationError::Transport(error.to_string()))?
        .map_err(|error| PreparationError::Invalid(error.to_string()))?;
    if scope.closed || !scope.calls.is_empty() {
        return Err(PreparationError::Invalid(
            "code scope is closed or already executed".into(),
        ));
    }
    let catalog = serde_json::to_vec(&CodeToolCatalog::from_scope(&scope))
        .map_err(|error| PreparationError::Invalid(error.to_string()))?;
    if catalog.len() as u64 > limits.max_catalog_bytes {
        return Err(PreparationError::Invalid(
            "admitted tool catalog exceeds its byte budget".into(),
        ));
    }
    let catalog_ref = blobs.put_bytes(catalog).await?;
    Ok(CodeExecutionDescriptor {
        execution_id: start.execution_id.clone(),
        session_workflow_id: start.holder_workflow_id.clone(),
        source_ref: context.source_ref,
        args_ref: context.args_ref,
        catalog_ref,
        limits,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DetailedCodeReport {
    version: u32,
    execution_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    descriptor: Option<CodeExecutionDescriptor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution: Option<codemode::ExecutionReport>,
    scope: Option<CodeToolScopeReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    interruption: Option<CodeExecutionInterruption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cleanup_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    report_unavailable: Option<String>,
}

async fn store_run_report(
    store: &store_pg::PgStore,
    descriptor: &CodeExecutionDescriptor,
    report: &CodeRunReport,
) -> Result<BlobRef, ActivityError> {
    store_report(
        store,
        &DetailedCodeReport {
            version: 1,
            execution_id: descriptor.execution_id.clone(),
            descriptor: Some(descriptor.clone()),
            execution: Some(report.execution.clone()),
            scope: report.scope.clone(),
            interruption: None,
            cleanup_error: report.cleanup_error.clone(),
            report_unavailable: None,
        },
    )
    .await
}

async fn store_report(
    store: &store_pg::PgStore,
    report: &DetailedCodeReport,
) -> Result<BlobRef, ActivityError> {
    let bytes = serde_json::to_vec(report).map_err(retryable)?;
    let reference = store.put_bytes(bytes).await.map_err(retryable)?;
    record_contains_edges(Some(store), &reference, report_children(report))
        .await
        .map_err(retryable)?;
    Ok(reference)
}

fn report_children(report: &DetailedCodeReport) -> Vec<BlobRef> {
    let mut children = Vec::new();
    if let Some(descriptor) = &report.descriptor {
        children.extend([
            descriptor.source_ref.clone(),
            descriptor.catalog_ref.clone(),
        ]);
        children.extend(descriptor.args_ref.clone());
    }
    if let Some(scope) = &report.scope {
        for call in scope.calls.values() {
            children.extend(call.output_ref.iter().cloned());
            children.extend(call.error_ref.iter().cloned());
            children.extend(call.media.iter().map(|media| media.content_ref.clone()));
        }
    }
    children
}

async fn finalize(
    api: &GatewayAgentApi,
    runner: &CodeRunner,
    request: CodeFinalizeActivityRequest,
) -> Result<PromiseResolution, ActivityError> {
    let start = &request.start;
    validate_start(start).map_err(non_retryable)?;
    let stored_result = match &request.terminal {
        CodeExecutionTerminal::Completed { result } => Some(result),
        CodeExecutionTerminal::Interrupted { result, .. } => result.as_ref(),
        CodeExecutionTerminal::Rejected { .. } => None,
    };
    let mut report = DetailedCodeReport {
        version: 1,
        execution_id: start.execution_id.clone(),
        descriptor: request.descriptor.clone(),
        execution: None,
        scope: None,
        interruption: None,
        cleanup_error: None,
        report_unavailable: None,
    };
    if let Some(result) = stored_result {
        let load = async {
            let bytes = read_bounded(api.store().as_ref(), &result.report_ref, REPORT_MAX_BYTES)
                .await
                .map_err(|error| error.message)?;
            let loaded: DetailedCodeReport =
                serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
            if loaded.version != 1
                || loaded.execution_id != start.execution_id
                || loaded.descriptor != request.descriptor
            {
                return Err("code report identity mismatch".to_owned());
            }
            Ok::<_, String>(loaded)
        };
        match tokio::time::timeout(Duration::from_secs(5), load).await {
            Ok(Ok(loaded)) => report = loaded,
            Ok(Err(error)) => {
                report.report_unavailable = Some(error);
                report.interruption = Some(CodeExecutionInterruption::ActivityFailed);
            }
            Err(_) => {
                report.report_unavailable =
                    Some("code report could not be loaded before deadline".into());
                report.interruption = Some(CodeExecutionInterruption::ActivityFailed);
            }
        }
    }
    if let CodeExecutionTerminal::Interrupted { reason, .. } = &request.terminal {
        report.interruption = Some(*reason);
    }
    let code_tools = CodeToolClient::new(
        api.temporal_client().clone(),
        start.holder_workflow_id.clone(),
    );
    let establish = async {
        // Closing an existing scope does not depend on reading the report or
        // pinned context successfully. Those artifacts can be unavailable after
        // a worker or storage failure while already admitted effects still run.
        let queried = code_tools
            .report(
                CodeToolScopeReportRequest {
                    execution_id: start.execution_id.clone(),
                },
                Default::default(),
            )
            .await
            .map_err(|error| error.to_string())?;
        match queried {
            Ok(scope) => return Ok::<_, String>(Some(scope)),
            Err(error) if error.kind == CodeToolRejectionKind::UnknownScope => {}
            Err(error) => return Err(error.to_string()),
        }
        // With a lost prepare receipt, establish the same scope then close it.
        // A delayed prepare can never reopen this closed admission boundary.
        let context = match pinned_context(api.store().as_ref(), start).await {
            Ok(context) => context,
            Err(PreparationError::Invalid(_)) => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        let opened = code_tools
            .open_scope(scope_request(start, &context), Default::default())
            .await
            .map_err(|error| error.to_string())?;
        match opened {
            Ok(scope) => Ok(Some(scope)),
            // The holder no longer admits this parent, so a delayed prepare
            // cannot create a scope either.
            Err(error)
                if matches!(
                    error.kind,
                    CodeToolRejectionKind::SessionNotReady | CodeToolRejectionKind::UnknownScope
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error.to_string()),
        }
    };
    match tokio::time::timeout(Duration::from_secs(5), establish).await {
        Ok(Ok(Some(scope))) => report.scope = Some(scope),
        Ok(Ok(None)) => {}
        Ok(Err(error)) => {
            report.cleanup_error = Some(format!("could not establish cleanup scope: {error}"))
        }
        Err(_) => {
            report.cleanup_error = Some("could not establish cleanup scope before deadline".into())
        }
    }
    // Even if the initial query or context load failed, try closing by identity.
    // A last known scope snapshot remains useful if this second RPC also fails.
    if report.scope.as_ref().is_some_and(|scope| {
        scope.closed && scope.calls.values().all(|call| call.status.is_terminal())
    }) {
        // Closed terminal snapshots cannot gain later calls. They remain valid
        // even after the session prunes the scope in a later run.
        report.cleanup_error = None;
    } else if report.scope.is_some() || report.cleanup_error.is_some() {
        let (scope, error) = runner
            .cleanup(&code_tools, &start.execution_id, report.scope.take())
            .await;
        report.scope = scope;
        report.cleanup_error = error;
    }
    // Admission failures retain an ordinary failed promise. Its JSON diagnostic
    // still names the durable cleanup report when scope preparation ran partly.
    if let CodeExecutionTerminal::Rejected { error_ref } = request.terminal {
        let report_ref = store_report(api.store().as_ref(), &report).await?;
        let error_bytes = read_bounded(api.store().as_ref(), &error_ref, PINNED_CONTEXT_MAX_BYTES)
            .await
            .map_err(|error| retryable(error.message))?;
        let diagnostic = serde_json::json!({
            "status": "rejected", "error": String::from_utf8_lossy(&error_bytes), "report_ref": report_reference(&report_ref),
        });
        let reference = api
            .store()
            .put_bytes(serde_json::to_vec(&diagnostic).map_err(retryable)?)
            .await
            .map_err(retryable)?;
        record_contains_edges(Some(api.store().as_ref()), &reference, [report_ref])
            .await
            .map_err(retryable)?;
        return Ok(PromiseResolution::Failed {
            error_ref: Some(reference),
            summary: None,
        });
    }
    let report_ref = store_report(api.store().as_ref(), &report).await?;
    let selected = prepare_code_output(api.store().as_ref(), &report).await?;
    let children: Vec<_> = std::iter::once(report_ref.clone())
        .chain(selected.media.iter().map(|media| media.blob_ref.clone()))
        .collect();
    let model = model_report_with_output(&report, &report_ref, selected);
    let payload_ref = api
        .store()
        .put_bytes(serde_json::to_vec(&model).map_err(retryable)?)
        .await
        .map_err(retryable)?;
    record_contains_edges(Some(api.store().as_ref()), &payload_ref, children)
        .await
        .map_err(retryable)?;
    Ok(PromiseResolution::Resolved {
        payload_ref: Some(payload_ref),
        summary: None,
    })
}

fn report_reference(report_ref: &BlobRef) -> String {
    harness::content_refs::written_ref(report_ref, Some("report.json"), None)
}

#[derive(Debug, Default)]
struct PreparedCodeOutput {
    output: Vec<Value>,
    media: Vec<StoredContent>,
    errors: Vec<CodeOutputError>,
}

#[derive(Debug, Serialize)]
struct CodeOutputError {
    selection_index: usize,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<String>,
    message: String,
}

#[derive(Debug, thiserror::Error)]
enum CodeOutputAdmissionError {
    #[error("{0}")]
    Invalid(String),
    #[error("selected content is unavailable: {0}")]
    Blob(#[from] BlobStoreError),
}

/// Only private interpreter selections promote a completed ordinary tool's
/// media. Text and return values are never interpreted as media, even when their JSON
/// has an identical shape.
async fn prepare_code_output(
    blobs: &dyn BlobStore,
    report: &DetailedCodeReport,
) -> Result<PreparedCodeOutput, ActivityError> {
    let Some(execution) = &report.execution else {
        // Scope recovery can establish effects, but cannot reconstruct which
        // outputs the script selected if its interpreter receipt was lost.
        return Ok(PreparedCodeOutput::default());
    };
    if execution.selections.is_empty() {
        return Ok(PreparedCodeOutput {
            output: execution.output.clone(),
            ..Default::default()
        });
    }
    let mut prepared = PreparedCodeOutput::default();
    let mut media_remaining = harness::media::MAX_TOOL_MEDIA_ITEMS;
    for (selection_index, selection) in execution.selections.iter().enumerate() {
        let request_id = match selection {
            codemode::OutputSelection::Text { index } => {
                match execution.output.get(*index) {
                    Some(value) => prepared.output.push(value.clone()),
                    None => prepared.errors.push(CodeOutputError {
                        selection_index,
                        kind: "text",
                        request_id: None,
                        message: "selected text is missing from the interpreter receipt".into(),
                    }),
                }
                continue;
            }
            codemode::OutputSelection::Media { request_id } => request_id,
        };
        let admit = async {
            let scope = report
                .scope
                .as_ref()
                .filter(|scope| scope.execution_id == report.execution_id)
                .ok_or_else(|| {
                    CodeOutputAdmissionError::Invalid(
                        "authoritative code-tool scope is unavailable".into(),
                    )
                })?;
            let call = scope
                .calls
                .get(request_id)
                .filter(|call| call.request_id == *request_id)
                .ok_or_else(|| {
                    CodeOutputAdmissionError::Invalid(
                        "selected tool request is missing from the authoritative scope".into(),
                    )
                })?;
            if call.status != temporal_workflow::CodeToolCallOutcomeStatus::Succeeded {
                return Err(CodeOutputAdmissionError::Invalid(
                    "selected tool request did not succeed".into(),
                ));
            }
            let [media] = &call.media[..] else {
                return Err(CodeOutputAdmissionError::Invalid(
                    "selected tool request loaded no media".into(),
                ));
            };
            if media_remaining == 0 {
                return Err(CodeOutputAdmissionError::Invalid(
                    "selected media exceeds the limit of one result".into(),
                ));
            }
            let media = admit_selected_media(blobs, media).await?;
            media_remaining -= 1;
            Ok(media)
        }
        .await;
        match admit {
            Ok(media) => {
                prepared
                    .output
                    .push(serde_json::to_value(media.descriptor()).expect("a result serializes"));
                prepared.media.push(media);
            }
            // Finalization is retryable and consumes an existing runner receipt;
            // recovering storage here never reruns the script or its effects.
            Err(CodeOutputAdmissionError::Blob(error @ BlobStoreError::Store { .. })) => {
                return Err(retryable(error));
            }
            Err(error) => prepared.errors.push(CodeOutputError {
                selection_index,
                kind: "media",
                request_id: Some(request_id.clone()),
                message: error.to_string(),
            }),
        }
    }
    Ok(prepared)
}

async fn admit_selected_media(
    blobs: &dyn BlobStore,
    media: &harness::media::MediaDescriptor,
) -> Result<StoredContent, CodeOutputAdmissionError> {
    // Stays stored until the result keeps it. The adapter of joined results looks at the
    // bytes when it shows them.
    let lengths = blobs
        .retain_blobs(std::slice::from_ref(&media.content_ref))
        .await?;
    harness::media::admit_tool_media(Some(&media.media_type), lengths[0]).map_err(|error| {
        CodeOutputAdmissionError::Invalid(format!("selected media cannot be presented: {error}"))
    })?;
    Ok(StoredContent {
        blob_ref: media.content_ref.clone(),
        byte_len: lengths[0],
        name: media.name.clone(),
        media_type: Some(media.media_type.clone()),
    })
}

fn model_report_with_output(
    report: &DetailedCodeReport,
    report_ref: &BlobRef,
    selected: PreparedCodeOutput,
) -> Value {
    let mut model = model_report(report, report_ref);
    model["output"] = Value::Array(selected.output);
    if !selected.media.is_empty() {
        model["media"] = selected
            .media
            .iter()
            .map(StoredContent::reference)
            .collect();
    }
    if !selected.errors.is_empty() {
        if model["status"] == "succeeded" {
            model["status"] = Value::String("failed".into());
        }
        model["output_errors"] =
            serde_json::to_value(selected.errors).expect("output errors serialize");
    }
    model
}

fn model_report(report: &DetailedCodeReport, report_ref: &BlobRef) -> Value {
    let status = match report.interruption {
        Some(
            CodeExecutionInterruption::HolderCancelled
            | CodeExecutionInterruption::WorkflowCancelled,
        ) => "cancelled",
        Some(_) => "interrupted",
        None if report
            .execution
            .as_ref()
            .is_some_and(|execution| execution.error.is_none())
            && report.cleanup_error.is_none() =>
        {
            "succeeded"
        }
        None => "failed",
    };
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    if let Some(scope) = &report.scope {
        for call in scope.calls.values() {
            let status = match call.status {
                temporal_workflow::CodeToolCallOutcomeStatus::Succeeded => "succeeded",
                temporal_workflow::CodeToolCallOutcomeStatus::Failed => "failed",
                temporal_workflow::CodeToolCallOutcomeStatus::Cancelled => "cancelled",
                temporal_workflow::CodeToolCallOutcomeStatus::Unavailable => "unavailable",
                temporal_workflow::CodeToolCallOutcomeStatus::Pending
                | temporal_workflow::CodeToolCallOutcomeStatus::Waiting => "pending",
            };
            *counts.entry(status).or_default() += 1;
        }
    }
    let mut model = serde_json::json!({
        "status": status,
        "output_available": report.execution.is_some(),
        "calls": counts,
        "output": report.execution.as_ref().map(|execution| &execution.output).cloned().unwrap_or_default(),
        "return_value": report.execution.as_ref().and_then(|execution| execution.return_value.as_ref()),
        "error": report.execution.as_ref().and_then(|execution| execution.error.as_ref()),
        "interruption": report.interruption,
        "cleanup_error": report.cleanup_error,
        "report_unavailable": report.report_unavailable,
        "report_ref": report_reference(report_ref),
    });
    if let Some(descriptor) = &report.descriptor {
        model["script_ref"] = Value::String(harness::content_refs::written_ref(
            &descriptor.source_ref,
            Some("script.js"),
            None,
        ));
    }
    model
}

fn require_activity_owner(
    ctx: &ActivityContext,
    universe_id: uuid::Uuid,
    execution_id: &str,
) -> Result<(), ActivityError> {
    if ctx.info().workflow_id.as_deref()
        != Some(
            temporal_workflow::compose_workflow_tool_execution_id(universe_id, execution_id)
                .as_str(),
        )
    {
        return Err(non_retryable("code activity workflow identity mismatch"));
    }
    Ok(())
}

fn validate_attempt(attempt: u32) -> Result<(), ActivityError> {
    if attempt != 1 {
        return Err(non_retryable(
            "JavaScript execution cannot be retried; prior effect outcomes may be unknown",
        ));
    }
    Ok(())
}

async fn heartbeat(ctx: &ActivityContext) {
    let mut ticks =
        tokio::time::interval(temporal_workflow::ACTIVITY_CANCELLATION_HEARTBEAT_INTERVAL);
    loop {
        ticks.tick().await;
        ctx.record_heartbeat(())
            .await
            .expect("unit heartbeat serializes");
    }
}

fn retryable(error: impl std::fmt::Display) -> ActivityError {
    ActivityError::application(ApplicationFailure::new(anyhow::anyhow!(error.to_string())))
}

fn non_retryable(error: impl std::fmt::Display) -> ActivityError {
    ActivityError::application(ApplicationFailure::non_retryable(anyhow::anyhow!(
        error.to_string()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output_report(
        output: Vec<Value>,
        selections: Vec<codemode::OutputSelection>,
        calls: Vec<temporal_workflow::CodeToolCallOutcome>,
    ) -> DetailedCodeReport {
        DetailedCodeReport {
            version: 1,
            execution_id: "code-output-test".into(),
            descriptor: None,
            execution: Some(codemode::ExecutionReport {
                output,
                selections,
                return_value: None,
                error: None,
                pending_request_ids: Vec::new(),
                metrics: Default::default(),
            }),
            scope: Some(CodeToolScopeReport {
                execution_id: "code-output-test".into(),
                closed: true,
                bindings: Default::default(),
                calls: calls
                    .into_iter()
                    .map(|call| (call.request_id.clone(), call))
                    .collect(),
            }),
            interruption: None,
            cleanup_error: None,
            report_unavailable: None,
        }
    }

    fn admitted_call(
        request_id: &str,
        media: harness::media::MediaDescriptor,
    ) -> temporal_workflow::CodeToolCallOutcome {
        temporal_workflow::CodeToolCallOutcome {
            request_id: request_id.into(),
            call_id: harness::ToolCallId::new(format!("tool-{request_id}")),
            status: temporal_workflow::CodeToolCallOutcomeStatus::Succeeded,
            output_ref: Some(BlobRef::from_bytes(request_id.as_bytes())),
            error_ref: None,
            media: vec![media],
        }
    }

    async fn image(blobs: &dyn BlobStore, name: &str) -> harness::media::MediaDescriptor {
        let reference = blobs
            .put_bytes(format!("image {name}").into_bytes())
            .await
            .unwrap();
        harness::media::MediaDescriptor::new(reference, "image/png", Some(name)).unwrap()
    }

    fn reference(media: &harness::media::MediaDescriptor) -> String {
        harness::content_refs::written_ref(&media.content_ref, media.name.as_deref(), None)
    }

    fn shown(selected: &PreparedCodeOutput) -> Vec<String> {
        selected
            .media
            .iter()
            .map(StoredContent::reference)
            .collect()
    }

    /// A scope's bindings that arrive after this worker stopped waiting have no reader.
    #[test]
    fn the_session_stops_preparing_a_scope_before_preparation_stops_waiting_for_it() {
        assert!(temporal_workflow::CODE_TOOL_PREPARE_SCOPE_SCHEDULE_TO_CLOSE < PREPARE_TIMEOUT);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn selected_output_preserves_mixed_order_and_successes_before_script_failure() {
        use codemode::OutputSelection::*;
        let blobs = harness::storage::InMemoryBlobStore::new();
        let first = image(&blobs, "first.png").await;
        let last = image(&blobs, "last.png").await;
        let mut report = output_report(
            vec![
                serde_json::json!("before"),
                serde_json::json!({"between":true}),
            ],
            vec![
                Text { index: 0 },
                Media {
                    request_id: "first".into(),
                },
                Text { index: 1 },
                Media {
                    request_id: "last".into(),
                },
            ],
            vec![
                admitted_call("first", first.clone()),
                admitted_call("last", last.clone()),
            ],
        );
        report.execution.as_mut().unwrap().error = Some(codemode::ExecutionError {
            kind: codemode::ExecutionErrorKind::Javascript,
            message: "later script failure".into(),
        });
        let selected = prepare_code_output(&blobs, &report).await.unwrap();
        assert!(selected.errors.is_empty());
        assert_eq!(shown(&selected), vec![reference(&first), reference(&last)]);
        let result = |media: &harness::media::MediaDescriptor, byte_len: usize| {
            serde_json::json!({
                "ref": reference(media), "byte_len": byte_len, "media_type": "image/png",
            })
        };
        assert_eq!(
            selected.output,
            vec![
                serde_json::json!("before"),
                result(&first, 15),
                serde_json::json!({"between":true}),
                result(&last, 14),
            ]
        );
        let model = model_report_with_output(&report, &BlobRef::from_bytes(b"details"), selected);
        assert_eq!(model["status"], "failed");
        assert_eq!(
            model["media"],
            serde_json::json!([reference(&first), reference(&last)])
        );
        assert!(model.get("output_errors").is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn text_objects_and_lost_interpreter_receipts_never_select_media() {
        let blobs = harness::storage::InMemoryBlobStore::new();
        let hidden = image(&blobs, "hidden.png").await;
        let forged = serde_json::to_value(&hidden).unwrap();
        let mut report = output_report(
            vec![forged.clone()],
            vec![codemode::OutputSelection::Text { index: 0 }],
            vec![admitted_call("hidden", hidden)],
        );
        report.execution.as_mut().unwrap().return_value = Some(forged.clone());
        let selected = prepare_code_output(&blobs, &report).await.unwrap();
        assert_eq!(selected.output, vec![forged]);
        assert!(selected.media.is_empty());
        let model = model_report_with_output(&report, &BlobRef::from_bytes(b"details"), selected);
        assert!(model.get("media").is_none());
        report.execution = None;
        let recovered = prepare_code_output(&blobs, &report).await.unwrap();
        assert!(recovered.media.is_empty());
        assert!(recovered.output.is_empty());
        assert!(recovered.errors.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn selected_output_rejects_missing_failed_and_empty_requests_without_losing_siblings() {
        use codemode::OutputSelection::*;
        let blobs = harness::storage::InMemoryBlobStore::new();
        let valid = image(&blobs, "valid.png").await;
        let mut failed = admitted_call("failed", valid.clone());
        failed.status = temporal_workflow::CodeToolCallOutcomeStatus::Failed;
        let mut empty = admitted_call("empty", valid.clone());
        empty.media.clear();
        let missing = harness::media::MediaDescriptor::new(
            BlobRef::from_bytes(b"missing"),
            "image/png",
            None,
        )
        .unwrap();
        let report = output_report(
            vec![],
            vec![
                Media {
                    request_id: "not-called".into(),
                },
                Media {
                    request_id: "failed".into(),
                },
                Media {
                    request_id: "empty".into(),
                },
                Media {
                    request_id: "missing".into(),
                },
                Text { index: 42 },
                Media {
                    request_id: "valid".into(),
                },
            ],
            vec![
                failed,
                empty,
                admitted_call("missing", missing),
                admitted_call("valid", valid.clone()),
            ],
        );
        let selected = prepare_code_output(&blobs, &report).await.unwrap();
        assert_eq!(shown(&selected), vec![reference(&valid)]);
        assert_eq!(selected.errors.len(), 5);
        assert_eq!(selected.errors[0].request_id.as_deref(), Some("not-called"));
        assert_eq!(selected.errors[4].kind, "text");
        assert_eq!(selected.errors[4].selection_index, 4);
        let model = model_report_with_output(&report, &BlobRef::from_bytes(b"details"), selected);
        assert_eq!(model["status"], "failed");
        assert_eq!(model["output_errors"].as_array().unwrap().len(), 5);
        assert_eq!(model["output"].as_array().unwrap().len(), 1);
        jsonschema::validate(&tools::code::code_execution_output_schema(), &model)
            .expect("compact output and diagnostics match the model-facing schema");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn selected_output_retries_store_failures_but_reports_missing_content_per_selection() {
        struct FailingOnceStore {
            inner: harness::storage::InMemoryBlobStore,
            reference: BlobRef,
            retain: bool,
            error: BlobStoreError,
            failed: std::sync::atomic::AtomicBool,
        }
        impl FailingOnceStore {
            fn check(&self, reference: &BlobRef, retain: bool) -> Result<(), BlobStoreError> {
                if self.reference == *reference
                    && self.retain == retain
                    && !self.failed.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(self.error.clone());
                }
                Ok(())
            }
        }
        #[async_trait::async_trait]
        impl BlobStore for FailingOnceStore {
            async fn put_bytes(&self, bytes: Vec<u8>) -> Result<BlobRef, BlobStoreError> {
                self.inner.put_bytes(bytes).await
            }
            async fn read_bytes(&self, reference: &BlobRef) -> Result<Vec<u8>, BlobStoreError> {
                self.inner.read_bytes(reference).await
            }
            async fn has_blob(&self, reference: &BlobRef) -> Result<bool, BlobStoreError> {
                self.inner.has_blob(reference).await
            }
            async fn stat_blob(
                &self,
                reference: &BlobRef,
            ) -> Result<harness::storage::BlobInfo, BlobStoreError> {
                self.check(reference, false)?;
                self.inner.stat_blob(reference).await
            }
            async fn retain_blob(&self, reference: &BlobRef) -> Result<(), BlobStoreError> {
                self.check(reference, true)?;
                self.inner.retain_blob(reference).await
            }
        }

        for retain in [false, true] {
            for missing in [false, true] {
                let inner = harness::storage::InMemoryBlobStore::new();
                let before = image(&inner, "before.png").await;
                let affected = image(&inner, "affected.png").await;
                let after = image(&inner, "after.png").await;
                let affected_ref = affected.content_ref.clone();
                let blobs = FailingOnceStore {
                    inner,
                    reference: affected_ref.clone(),
                    retain,
                    error: if missing {
                        BlobStoreError::NotFound {
                            blob_ref: affected_ref,
                        }
                    } else {
                        BlobStoreError::Store {
                            message: "temporary storage outage".into(),
                        }
                    },
                    failed: Default::default(),
                };
                let report = output_report(
                    vec![],
                    ["before", "affected", "after"]
                        .into_iter()
                        .map(|request_id| codemode::OutputSelection::Media {
                            request_id: request_id.into(),
                        })
                        .collect(),
                    vec![
                        admitted_call("before", before.clone()),
                        admitted_call("affected", affected.clone()),
                        admitted_call("after", after.clone()),
                    ],
                );
                let first = prepare_code_output(&blobs, &report).await;
                if missing {
                    let partial = first.expect("missing content produces a partial result");
                    assert_eq!(shown(&partial), vec![reference(&before), reference(&after)]);
                    assert_eq!(partial.errors.len(), 1);
                    assert_eq!(partial.errors[0].request_id.as_deref(), Some("affected"));
                    assert_eq!(partial.errors[0].selection_index, 1);
                    let model = model_report_with_output(
                        &report,
                        &BlobRef::from_bytes(b"details"),
                        partial,
                    );
                    assert_eq!(model["status"], "failed");
                } else {
                    let ActivityError::Application(error) =
                        first.expect_err("storage failure must retry finalization")
                    else {
                        panic!("expected application failure");
                    };
                    assert!(!error.is_non_retryable());
                    let retried = prepare_code_output(&blobs, &report).await.unwrap();
                    assert!(retried.errors.is_empty());
                    assert_eq!(
                        shown(&retried),
                        [before, affected, after]
                            .iter()
                            .map(reference)
                            .collect::<Vec<_>>()
                    );
                    let model = model_report_with_output(
                        &report,
                        &BlobRef::from_bytes(b"details"),
                        retried,
                    );
                    assert_eq!(model["status"], "succeeded");
                }
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn selected_output_shows_only_so_much_media() {
        let blobs = harness::storage::InMemoryBlobStore::new();
        let media = image(&blobs, "image.png").await;
        let selections = std::iter::repeat_n(
            codemode::OutputSelection::Media {
                request_id: "media".into(),
            },
            harness::media::MAX_TOOL_MEDIA_ITEMS + 1,
        )
        .collect();
        let report = output_report(vec![], selections, vec![admitted_call("media", media)]);
        let selected = prepare_code_output(&blobs, &report).await.unwrap();
        assert_eq!(selected.media.len(), harness::media::MAX_TOOL_MEDIA_ITEMS);
        assert_eq!(selected.errors.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn historical_text_receipts_keep_the_compact_output_contract() {
        let blobs = harness::storage::InMemoryBlobStore::new();
        let report = output_report(
            vec![serde_json::json!("legacy"), serde_json::json!({"value":42})],
            vec![],
            vec![],
        );
        let encoded = serde_json::to_value(&report).unwrap();
        assert!(encoded["execution"].get("selections").is_none());
        let restored: DetailedCodeReport = serde_json::from_value(encoded).unwrap();
        let selected = prepare_code_output(&blobs, &restored).await.unwrap();
        let reference = BlobRef::from_bytes(b"details");
        assert_eq!(
            model_report_with_output(&restored, &reference, selected),
            model_report(&restored, &reference)
        );
    }

    #[test]
    fn run_activity_defensively_rejects_source_retries() {
        validate_attempt(1).expect("first attempt");
        for attempt in [0, 2, 10] {
            let ActivityError::Application(error) =
                validate_attempt(attempt).expect_err("retry denied")
            else {
                panic!("expected application failure");
            };
            assert!(error.is_non_retryable());
        }
    }

    #[test]
    fn model_report_preserves_output_and_reports_unknown_interruption() {
        let report = DetailedCodeReport {
            version: 1,
            execution_id: "code-test".into(),
            descriptor: None,
            execution: Some(codemode::ExecutionReport {
                output: vec![serde_json::json!({"saved": true})],
                selections: Vec::new(),
                return_value: None,
                error: None,
                pending_request_ids: vec!["call-2".into()],
                metrics: Default::default(),
            }),
            scope: None,
            interruption: Some(CodeExecutionInterruption::ActivityTimedOut),
            cleanup_error: Some("pending effects have unknown outcomes".into()),
            report_unavailable: None,
        };
        let value = model_report(&report, &BlobRef::from_bytes(b"details"));
        assert_eq!(value["status"], "interrupted");
        assert_eq!(value["output"], serde_json::json!([{"saved": true}]));
        assert_eq!(value["output_available"], true);
        assert_eq!(value["interruption"], "activity_timed_out");
        assert!(value.get("scope").is_none());
    }

    #[test]
    fn a_failed_run_still_names_its_script_and_keeps_it_with_its_args() {
        let source_ref = BlobRef::from_bytes(b"throw 1;");
        let args_ref = BlobRef::from_bytes(b"[1]");
        let catalog_ref = BlobRef::from_bytes(b"[]");
        let mut report = output_report(vec![], vec![], vec![]);
        let reference = BlobRef::from_bytes(b"details");
        assert!(
            model_report(&report, &reference)
                .get("script_ref")
                .is_none()
        );
        report.execution = None;
        report.interruption = Some(CodeExecutionInterruption::ActivityTimedOut);
        report.descriptor = Some(CodeExecutionDescriptor {
            execution_id: report.execution_id.clone(),
            session_workflow_id: "session".into(),
            source_ref: source_ref.clone(),
            args_ref: Some(args_ref.clone()),
            catalog_ref: catalog_ref.clone(),
            limits: serde_json::from_value(
                serde_json::to_value(harness::CodeModeLimits::default()).unwrap(),
            )
            .unwrap(),
        });
        assert_eq!(
            model_report(&report, &reference)["script_ref"],
            harness::content_refs::written_ref(&source_ref, Some("script.js"), None)
        );
        assert_eq!(
            report_children(&report),
            vec![source_ref, catalog_ref, args_ref]
        );
    }

    #[test]
    fn detailed_report_tracks_result_and_attachment_blobs() {
        let output_ref = BlobRef::from_bytes(b"tool output");
        let error_ref = BlobRef::from_bytes(b"tool error");
        let image_ref = BlobRef::from_bytes(b"image");
        let report = DetailedCodeReport {
            version: 1,
            execution_id: "code-test".into(),
            descriptor: None,
            execution: None,
            scope: Some(CodeToolScopeReport {
                execution_id: "code-test".into(),
                closed: true,
                bindings: Default::default(),
                calls: [(
                    "call-1".into(),
                    temporal_workflow::CodeToolCallOutcome {
                        request_id: "call-1".into(),
                        call_id: harness::ToolCallId::new("tool-call-1"),
                        status: temporal_workflow::CodeToolCallOutcomeStatus::Failed,
                        output_ref: Some(output_ref.clone()),
                        error_ref: Some(error_ref.clone()),
                        media: vec![
                            harness::media::MediaDescriptor::new(
                                image_ref.clone(),
                                "image/png",
                                None,
                            )
                            .unwrap(),
                        ],
                    },
                )]
                .into(),
            }),
            interruption: None,
            cleanup_error: None,
            report_unavailable: None,
        };
        assert_eq!(
            report_children(&report),
            vec![output_ref, error_ref, image_ref]
        );
        let model = model_report(&report, &BlobRef::from_bytes(b"details"));
        assert_eq!(model["calls"]["failed"], 1);
        assert_eq!(model["output_available"], false);
        assert_eq!(model["output"], serde_json::json!([]));
    }
    #[test]
    fn activity_names_match_workflow_contract() {
        assert_eq!(
            CodeWorkerActivities::code_prepare.name(),
            temporal_workflow::WorkflowActivities::code_prepare.name()
        );
        assert_eq!(
            CodeWorkerActivities::code_run.name(),
            temporal_workflow::WorkflowActivities::code_run.name()
        );
        assert_eq!(
            CodeWorkerActivities::code_finalize.name(),
            temporal_workflow::WorkflowActivities::code_finalize.name()
        );
    }
}
