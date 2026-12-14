//! `api` gateway for the Temporal-backed agent workflow.

mod agent_messages;
mod api_config;
pub(crate) mod authorization;
mod blobs;
mod bots_api;
pub(crate) mod credentials_api;
pub(super) use bots_api::bot_list_item;
mod catalogs;
mod common;
mod controller;
pub(crate) use crate::environments::lifecycle as environment_lifecycle;
pub(crate) use crate::environments::providers as environment_providers;
mod environments;
mod errors;
mod event_history;
mod external;
mod github_api;
mod input;
mod interactions;
mod mcp_api;
pub(crate) mod mcp_discovery;
mod model_defaults;
mod models_api;
mod oauth_api;
mod parse;
mod profiles;
mod pruned_runs;
mod request_headers;
mod transcriptions;
mod vault_contents;
pub(crate) use crate::environments::provider_controllers;
mod run_events;
mod session_jobs;
mod session_lifecycle;
pub(crate) mod session_preparation;
mod skills;
mod vfs_api;
mod workflow;

use api_config::harness_session_config_from_api;
#[cfg(test)]
use api_config::*;
use blobs::{compose_blob, has_blobs, put_blobs};
use catalogs::parse_client_context_key;
use common::now_ms;
use credentials_api::{
    api_credential_provider_kind, credential_create_draft, credential_put_draft, credential_view,
    map_credential_broker_error, map_credential_error, parse_credential_id,
    registry_credential_exposure, registry_credential_status_for_filter,
    require_retrievable_credential,
};
pub use environment_lifecycle::ReconcileFailureLog;
use environment_lifecycle::parse_registry_environment_id;
use environment_providers::map_environments_error;
use environments::{activate_environment_command, deactivate_environment_command};
pub(super) use errors::map_blob_read_error;
use errors::*;
use github_api::{
    credential_provider_create_draft, credential_provider_put_draft, credential_provider_view,
    declare_credential_provider, github_installation_credential_draft, github_installation_view,
    map_github_app_error, parse_credential_provider_id, select_github_installation,
};
use input::{context_entry_input_from_api, refuse_oversized_text, run_input_from_api};
use mcp_api::{
    map_mcp_error, mcp_server_view, own_vault_mcp_credential, parse_mcp_server_id,
    put_mcp_server_record,
};
use mcp_discovery::{HttpMcpToolDiscoverer, McpDiscoveryGate, McpToolDiscoverer};
pub(crate) use models_api::views::model_catalog_view;
pub(crate) use models_api::{FactsLookup, ModelDiscoveryCache, ModelDiscoveryService};
use oauth_api::{OAuthTokenSetDraft, default_oauth_provider_id, oauth_token_set_draft};
pub(super) use parse::parse_blob_ref;
use parse::*;
use provider_controllers::{ProviderControllerConnector, WebSocketProviderControllerConnector};
use request_headers::{
    request_header_vaults, request_headers_from_api, request_headers_view,
    validate_header_credential,
};
#[cfg(test)]
use skills::skill_list_response;
#[cfg(test)]
use tools::skills::SkillMetadata;
pub(crate) use vault_contents::universe_vault_views;
pub(super) use vfs_api::vfs_workspace_view;
use vfs_api::{commit_vfs_snapshot, read_vfs_snapshot};
pub(crate) use workflow::ExecutionLiveness;
use workflow::{check_command_status, session_execution_stopped_error};

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};

use api::*;
use api_projection::{
    CoreAgentProjector, ProjectRun, ProjectSession, api_kind_from_str, api_run_id, api_steering_id,
    core_run_status_to_api_status, decode_stored_entry, event_cursor, event_page_limit,
    map_session_store_error, parse_api_run_id, project_context_entry_inputs,
};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use credentials::{
    CredentialProviderStore, CredentialStore, CredentialTokenBroker, GitHubApiClient,
    HttpGitHubApiClient, HttpOAuthTokenClient, OAuthClientStore, OAuthTokenClient, SecretStore,
    TokenAudience,
};
use harness::{
    BlobRef, BoundWorkflowToolDispatch, CompactionPolicy, ContextEntry, ContextEntryInput,
    ContextEntryKey, ContextEntryKind, ContextMessageRole, CoreAgentCommand, CoreAgentStatus,
    DeclaredSessionWorkflowTools, FunctionToolSpec, ModelSelection, ProviderApiKind, RunConfig,
    RunId, RunStatus, SessionConfig, SessionId, SubmissionId, ToolChoice, ToolId, ToolKind,
    ToolParallelism, ToolSpec, WorkflowEndpointRef, WorkflowStartRef, WorkflowToolCompletion,
    WorkflowToolCompletionKeySource, WorkflowToolDeclaration, WorkflowToolDefinition,
    WorkflowToolId, WorkflowToolTarget,
    storage::{BlobStore, BlobStoreError, ReadSessionEvents, SessionStore},
};
use llm_clients::{anthropic::messages as anthropic, openai::responses as openai};
use mcp::McpRegistryStore;
use store_pg::PgStore;
use temporalio_client::WorkflowExecutionStatus;
use temporalio_client::{
    Client, WorkflowDescribeOptions, WorkflowHandle, WorkflowQueryOptions, WorkflowSignalOptions,
    WorkflowStartOptions, WorkflowTerminateOptions, errors::WorkflowInteractionError,
    errors::WorkflowQueryError, errors::WorkflowStartError,
};
use tools::{
    builtin::{BuiltinTool, BuiltinToolOperation},
    catalog::SKILL_CATALOG_CONTEXT_KEY,
    environment::jobs::{
        JOB_RUN_DEADLINE_AFTER_MS, JOB_RUN_WORKFLOW_SEMANTIC_TYPE, JOB_RUN_WORKFLOW_TOOL_ID,
        JOB_SUBMIT_WORKFLOW_SEMANTIC_TYPE, JOB_SUBMIT_WORKFLOW_TOOL_ID,
    },
    skills::{SkillCatalogSnapshot, SkillLocation},
    toolset::{
        ToolsetConfig, enable_concurrency_for_workflow_tools, register_toolset,
        register_workflow_tools,
    },
    web::search::WebSearchToolConfig,
    workflow_tool::{
        validate_workflow_tool_definition_documents, validate_workflow_tool_reply_schema,
    },
};
use vfs::{
    CompareAndSetVfsWorkspaceHead, CreateVfsWorkspaceRecord, VfsCatalogError, VfsSnapshotRecord,
    VfsSnapshotSource, VfsSnapshotStore, VfsWorkspaceId, VfsWorkspaceRecord, VfsWorkspaceStore,
};

use super::{
    AgentAdmission, AgentAdmissionFailure, AgentAdmissionFailureKind, AgentSessionArgs,
    AgentSessionStatus, AgentSessionWorkflow, DEFAULT_TASK_QUEUE, TemporalConnectionConfig,
    connect_temporal, pg_store_from_env,
};
use crate::credential_vaults::{
    CredentialReference, CredentialVaults, VaultDirectory, resolve_reference_vault,
};

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);
const DEFAULT_OPERATION_TIMEOUT: Duration = Duration::from_secs(90);
/// Server-side cap for `session/events/read` long-poll waits. Requests above
/// the cap are clamped, not rejected. The gateway HTTP request timeout must
/// stay above this cap.
const DEFAULT_EVENTS_WAIT_CAP: Duration = Duration::from_secs(30);
/// `session/list` page size when the request does not specify one.
const DEFAULT_SESSION_LIST_LIMIT: usize = 50;
/// Server-side cap for `session/list` page sizes; larger requests are clamped.
const MAX_SESSION_LIST_LIMIT: usize = 200;
const DEFAULT_RUN_SUMMARY_LIMIT: usize = 20;
const MAX_RUN_SUMMARY_LIMIT: usize = 100;
const MAX_RUN_DETAIL_LIMIT: usize = 512;
/// The most of a run's own events one `session/runs/read` projects, past its opening.
const MAX_RUN_DETAIL_EVENTS: usize = 20_000;
/// Resource bound for the opaque lifecycle-controller run terminal token.
const MAX_RUN_TERMINAL_NOTIFICATION_TOKEN_BYTES: usize = 512;

/// Default public base URL for the gateway's public listener (bot webhooks);
/// matches `DEFAULT_PUBLIC_BIND`. Hosted deployments must set the real public
/// URL.
pub const DEFAULT_PUBLIC_BASE_URL: &str = "http://127.0.0.1:18082";

/// Caller-supplied metadata on sessions and environments shares one validator
/// (bounds plus the reserved-prefix rule), so a session and the environment
/// it ran in accept the same keys.
pub(super) fn validate_caller_metadata(
    metadata: &BTreeMap<String, String>,
) -> Result<(), AgentApiError> {
    environment_protocol::metadata::validate_caller_metadata(metadata)
        .map_err(|error| AgentApiError::invalid_request(format!("invalid metadata: {error}")))
}

fn validate_delete_after_close_ms(value: Option<u64>) -> Result<(), AgentApiError> {
    if let Some(value) = value
        && !(1..=MAX_SESSION_DELETE_AFTER_CLOSE_MS).contains(&value)
    {
        return Err(AgentApiError::invalid_request(format!(
            "deleteAfterCloseMs must be 1..={MAX_SESSION_DELETE_AFTER_CLOSE_MS}"
        )));
    }
    Ok(())
}

fn session_retention_view(
    record: &harness::storage::SessionRecord,
    root: &harness::storage::SessionRecord,
) -> SessionRetentionView {
    SessionRetentionView {
        root_session_id: record.retention_root_session_id.as_str().to_owned(),
        delete_after_close_ms: root.delete_after_close_ms,
        delete_at_ms: root.delete_at_ms,
    }
}

pub(super) fn session_summary_view(
    record: harness::storage::SessionRecord,
    root: &harness::storage::SessionRecord,
    access: ResourceAccessSummary,
) -> SessionSummaryView {
    let retention = session_retention_view(&record, root);
    let activity = api_projection::record_activity(&record);
    SessionSummaryView {
        engine: external::engine_view(record.engine),
        revision: record.revision,
        details: api_projection::session_summary_details(&record.summary),
        access,
        id: record.session_id.as_str().to_owned(),
        display_name: record.display_name,
        metadata: record.metadata,
        lifecycle_status: match record.lifecycle_status {
            harness::storage::SessionLifecycleStatus::New => SessionLifecycleStatus::New,
            harness::storage::SessionLifecycleStatus::Open => SessionLifecycleStatus::Open,
            harness::storage::SessionLifecycleStatus::Closed => SessionLifecycleStatus::Closed,
        },
        activity,
        closed_at_ms: record.closed_at_ms,
        retention,
        lifecycle_controlled: record.lifecycle_controlled,
        origin: record
            .origin
            .as_ref()
            .map(api_projection::session_origin_to_api)
            .transpose()
            .ok()
            .flatten(),
        created_at_ms: record.created_at_ms,
        updated_at_ms: record.updated_at_ms,
    }
}

impl GatewayAgentApi {
    async fn close_one_session(
        &self,
        session_id: SessionId,
        force: bool,
    ) -> Result<SessionCloseResponse, AgentApiError> {
        let record = self.load_session_record(&session_id).await?;
        if record.engine == harness::storage::SessionEngine::External {
            return self.close_external_session(&record, force).await;
        }
        let loaded = self.load_core_state(record).await?;
        if loaded.state.lifecycle.status == CoreAgentStatus::Closed {
            return Ok(SessionCloseResponse {
                session: self.session_mutation_view_by_id(&session_id).await?,
            });
        }
        if !force {
            let correlation_token = self
                .submit_core_command(&session_id, CoreAgentCommand::CloseSession { force: false })
                .await?;
            self.wait_for_closed_session(&session_id, &correlation_token)
                .await?;
            let session = self.session_mutation_view_by_id(&session_id).await?;
            return Ok(SessionCloseResponse { session });
        }

        self.force_close_session(&session_id).await?;
        let session = self.session_mutation_view_by_id(&session_id).await?;
        Ok(SessionCloseResponse { session })
    }

    // Close each owner before enumerating its children. Admission rejects new
    // assignments once the owner closes. Traverse closed nodes too, so retrying
    // a partially completed close still reaches all descendants.
    async fn close_owned_children(&self, owner: SessionId) -> Result<(), AgentApiError> {
        const PAGE_SIZE: usize = 100;
        let mut first_error = None;
        let mut owners = vec![owner];
        while let Some(parent) = owners.pop() {
            let mut after = None;
            loop {
                let children = self
                    .store
                    .list_direct_child_ids(&parent, after.as_ref(), PAGE_SIZE)
                    .await
                    .map_err(map_session_store_error)?;
                let more = children.len() == PAGE_SIZE;
                after = children.last().cloned();
                for child in children {
                    if let Err(error) = self.close_one_session(child.clone(), true).await {
                        // A force-close can discard a reservation before its first event.
                        if error.kind != AgentApiErrorKind::NotFound
                            || self
                                .store
                                .load_session(&child)
                                .await
                                .map_err(map_session_store_error)?
                                .is_some()
                        {
                            // One unavailable controller should not keep its siblings running.
                            first_error.get_or_insert(error);
                        }
                    }
                    owners.push(child);
                }
                if !more {
                    break;
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// A summary for a single session, with its access looked up.
    async fn session_summary(
        &self,
        record: harness::storage::SessionRecord,
        root: &harness::storage::SessionRecord,
    ) -> Result<SessionSummaryView, AgentApiError> {
        let access = self
            .access_summary(&ResourceRef::Session(record.session_id.as_str().to_owned()))
            .await?;
        Ok(session_summary_view(record, root, access))
    }
}

/// Opaque `session/list` cursor: `{updated_at_ms}:{session_id}`. Session ids
/// cannot contain `:` at the first position of the numeric prefix, so
/// `split_once` is unambiguous.
fn encode_session_list_cursor(cursor: &harness::storage::SessionListCursor) -> String {
    format!("{}:{}", cursor.updated_at_ms, cursor.session_id)
}

fn decode_session_list_cursor(
    cursor: &str,
) -> Result<harness::storage::SessionListCursor, AgentApiError> {
    let invalid =
        || AgentApiError::invalid_request(format!("invalid session list cursor: {cursor}"));
    let (updated_at_ms, session_id) = cursor.split_once(':').ok_or_else(invalid)?;
    let updated_at_ms = updated_at_ms.parse::<u64>().map_err(|_| invalid())?;
    let session_id = SessionId::try_new(session_id).map_err(|_| invalid())?;
    Ok(harness::storage::SessionListCursor {
        updated_at_ms,
        session_id,
    })
}

enum ExistingRunSubmission {
    ReturnRun { run_id: RunId },
    Reject,
}

pub(super) enum ContextAppendWaitOutcome {
    Applied { entry: ContextEntryInput },
    Failed { failure: AgentAdmissionFailure },
}

fn existing_run_submission(
    state: &harness::CoreAgentState,
    submission_id: &SubmissionId,
    source: &harness::RunRequestSource,
    run_config: &RunConfig,
    notify_on_terminal: &[harness::RunTerminalNotifyIntent],
) -> Option<ExistingRunSubmission> {
    if let Some(active) = state
        .runs
        .active
        .as_ref()
        .filter(|run| run.submission_id.as_ref() == Some(submission_id))
    {
        return Some(
            if active.source.matches_request(source)
                && &active.run_config == run_config
                && active.notify_on_terminal == notify_on_terminal
            {
                ExistingRunSubmission::ReturnRun {
                    run_id: active.run_id,
                }
            } else {
                ExistingRunSubmission::Reject
            },
        );
    }
    if let Some(queued) = state
        .runs
        .queued
        .iter()
        .find(|run| run.submission_id.as_ref() == Some(submission_id))
    {
        if !queued.source.matches_request(source)
            || &queued.run_config != run_config
            || queued.notify_on_terminal != notify_on_terminal
        {
            return Some(ExistingRunSubmission::Reject);
        }
        return None;
    }
    if let Some(completed) = state
        .runs
        .finished
        .iter()
        .find(|run| run.submission_id.as_ref() == Some(submission_id))
    {
        let digest = harness::request_run_submission_digest(source, run_config, notify_on_terminal);
        return Some(if completed.submission_digest == digest {
            ExistingRunSubmission::ReturnRun {
                run_id: completed.run_id,
            }
        } else {
            ExistingRunSubmission::Reject
        });
    }
    None
}

fn duplicate_submission_error(submission_id: &SubmissionId) -> AgentApiError {
    AgentApiError::rejected(format!(
        "submission id {submission_id} was already used with a different command, input, or run config"
    ))
}

fn context_append_result(
    key: String,
    status: ContextAppendStatus,
    input: &ContextEntryInput,
) -> ContextAppendResult {
    let entry = project_context_entry_inputs(std::slice::from_ref(input))
        .into_iter()
        .next();
    ContextAppendResult {
        key,
        status,
        entry,
        failure: None,
    }
}

fn context_append_failed_result(
    key: String,
    failure: InputAdmissionFailureView,
) -> ContextAppendResult {
    ContextAppendResult {
        key,
        status: ContextAppendStatus::Failed,
        entry: None,
        failure: Some(failure),
    }
}

fn active_entry_input(entry: &ContextEntry) -> ContextEntryInput {
    ContextEntryInput {
        kind: entry.kind.clone(),
        content: entry.content.clone(),
        preview: entry.preview.clone(),
        origin: entry.origin.clone(),
        provenance_ref: entry.provenance_ref.clone(),
        token_estimate: entry.token_estimate.clone(),
    }
}

fn active_context_entry_matches_input(active: &ContextEntry, input: &ContextEntryInput) -> bool {
    active_entry_input(active) == *input
}

fn input_admission_failure_from_api_error(error: AgentApiError) -> InputAdmissionFailureView {
    let kind = match error.kind {
        AgentApiErrorKind::NotFound => InputAdmissionFailureKind::BlobMissing,
        _ => InputAdmissionFailureKind::UnsupportedMedia,
    };
    InputAdmissionFailureView {
        kind,
        message: error.message,
    }
}

/// The converted item as a replacement of `active`: the entry keeps its kind,
/// so only tool results and user messages qualify and a tool result takes
/// only text.
fn replacement_input(
    active: &harness::ContextEntry,
    mut input: harness::ContextEntryInput,
    item: &InputItem,
) -> Result<harness::ContextEntryInput, InputAdmissionFailureView> {
    let rejected = |message: &str| InputAdmissionFailureView {
        kind: InputAdmissionFailureKind::AdmissionRejected,
        message: message.to_owned(),
    };
    match &active.kind {
        ContextEntryKind::ToolResult { .. } if matches!(item, InputItem::Media { .. }) => {
            return Err(rejected("a tool result can only be replaced with text"));
        }
        ContextEntryKind::ToolResult { .. }
        | ContextEntryKind::Message {
            role: ContextMessageRole::User,
        } => {}
        _ => {
            return Err(rejected(
                "only tool results and user messages can be replaced",
            ));
        }
    }
    input.kind = active.kind.clone();
    input.origin = input.origin.or_else(|| active.origin.clone());
    // Keep the context's combined estimate known when the entry carried one.
    input.token_estimate = active.token_estimate.as_ref().map(|estimate| match item {
        InputItem::Text { text, .. } => harness::TokenEstimate {
            tokens: u32::try_from(text.trim().len().div_ceil(4)).unwrap_or(u32::MAX),
            quality: harness::TokenEstimateQuality::Estimated,
        },
        _ => estimate.clone(),
    });
    Ok(input)
}

fn input_admission_failure_from_workflow(
    failure: &AgentAdmissionFailure,
) -> InputAdmissionFailureView {
    let kind = match failure.kind {
        AgentAdmissionFailureKind::RejectedCommand => InputAdmissionFailureKind::AdmissionRejected,
    };
    InputAdmissionFailureView {
        kind,
        message: failure.message.clone(),
    }
}

pub struct GatewayAgentApiBuilder {
    client: Client,
    store: Arc<PgStore>,
    task_queue: String,
    bot_task_queue: String,
    code_task_queue: String,
    continue_as_new_history_threshold: Option<u32>,
    poll_interval: Duration,
    operation_timeout: Duration,
    events_wait_cap: Duration,
    public_base_url: String,
    oauth_token_client: Option<Arc<dyn OAuthTokenClient>>,
    github_api_client: Option<Arc<dyn GitHubApiClient>>,
    model_discovery_openai: Option<Arc<openai::Client>>,
    model_discovery_anthropic: Option<Arc<anthropic::Client>>,
    model_discovery_cache: Option<Arc<ModelDiscoveryCache>>,
    model_catalog: Option<Arc<llm_catalog::ModelCatalog>>,
    credential_vaults: Option<Arc<CredentialVaults>>,
    provider_controller_connector: Arc<dyn ProviderControllerConnector>,
    environment_gateway: crate::environments::gateway::EnvironmentGatewayClientConfig,
    environment_signals: Arc<crate::environments::signals::EnvironmentSignals>,
}

impl GatewayAgentApiBuilder {
    pub fn with_task_queue(mut self, task_queue: impl Into<String>) -> Self {
        self.task_queue = task_queue.into();
        self
    }

    /// Task queue of the `bots` worker role (bot controllers, trigger fires).
    pub fn with_bot_task_queue(mut self, task_queue: impl Into<String>) -> Self {
        self.bot_task_queue = task_queue.into();
        self
    }

    /// Task queue of the code worker role.
    pub fn with_code_task_queue(mut self, task_queue: impl Into<String>) -> Self {
        self.code_task_queue = task_queue.into();
        self
    }

    /// Externally reachable base URL of this gateway's public listener, used
    /// to build bot webhook URLs and the origins registrations come from.
    pub fn with_public_base_url(mut self, public_base_url: impl Into<String>) -> Self {
        self.public_base_url = public_base_url.into();
        self
    }

    /// Override the OAuth token-endpoint client that refreshes credentials.
    pub fn with_oauth_token_client(mut self, token_client: Arc<dyn OAuthTokenClient>) -> Self {
        self.oauth_token_client = Some(token_client);
        self
    }

    /// Override the GitHub REST client (tests).
    pub fn with_github_api_client(mut self, github_api_client: Arc<dyn GitHubApiClient>) -> Self {
        self.github_api_client = Some(github_api_client);
        self
    }

    /// Use deployment-shared LLM clients for direct provider model discovery.
    pub fn with_model_discovery_clients(
        mut self,
        openai: Arc<openai::Client>,
        anthropic: Arc<anthropic::Client>,
    ) -> Self {
        self.model_discovery_openai = Some(openai);
        self.model_discovery_anthropic = Some(anthropic);
        self
    }

    /// Use the deployment's credential vaults, so the gateway and the worker
    /// of a process share one broker per vault. By default the API builds
    /// its own over its store's pool and its OAuth and GitHub clients.
    pub fn with_credential_vaults(mut self, vaults: Arc<CredentialVaults>) -> Self {
        self.credential_vaults = Some(vaults);
        self
    }

    /// Share model listings with every universe of the process.
    pub(crate) fn with_model_discovery_cache(mut self, cache: Arc<ModelDiscoveryCache>) -> Self {
        self.model_discovery_cache = Some(cache);
        self
    }

    /// Use a model catalog with the deployment's files; the built-in data
    /// alone by default.
    pub fn with_model_catalog(mut self, catalog: Arc<llm_catalog::ModelCatalog>) -> Self {
        self.model_catalog = Some(catalog);
        self
    }

    pub fn with_environment_gateway(
        mut self,
        gateway: crate::environments::gateway::EnvironmentGatewayClientConfig,
    ) -> Self {
        self.environment_gateway = gateway;
        self
    }

    /// The process's environment signals; a fresh instance by default.
    pub fn with_environment_signals(
        mut self,
        signals: Arc<crate::environments::signals::EnvironmentSignals>,
    ) -> Self {
        self.environment_signals = signals;
        self
    }

    pub fn with_continue_as_new_history_threshold(mut self, threshold: u32) -> Self {
        self.continue_as_new_history_threshold = Some(threshold);
        self
    }

    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    pub fn with_operation_timeout(mut self, operation_timeout: Duration) -> Self {
        self.operation_timeout = operation_timeout;
        self
    }

    pub fn with_events_wait_cap(mut self, events_wait_cap: Duration) -> Self {
        self.events_wait_cap = events_wait_cap;
        self
    }

    pub fn build(self) -> GatewayAgentApi {
        let mcp_private_networks = crate::worker::mcp::McpPrivateNetworkPolicy::from_env()
            .expect("validate MCP environment configuration");
        let token_client = self.oauth_token_client.unwrap_or_else(|| {
            Arc::new(
                HttpOAuthTokenClient::new_with_mcp_http(Arc::new(
                    mcp_private_networks.oauth_http_client(),
                ))
                .expect("construct OAuth token endpoint HTTP client"),
            )
        });
        let mcp_tool_discoverer: Arc<dyn McpToolDiscoverer> =
            Arc::new(HttpMcpToolDiscoverer::new());
        let mcp_discovery_gate = Arc::new(McpDiscoveryGate::new(Duration::from_secs(2)));
        let github_api = self.github_api_client.unwrap_or_else(|| {
            Arc::new(HttpGitHubApiClient::new().expect("construct GitHub REST HTTP client"))
        });
        let vaults = self.credential_vaults.unwrap_or_else(|| {
            Arc::new(CredentialVaults::new(
                &self.store,
                token_client.clone(),
                github_api.clone(),
            ))
        });
        // The broker of the vault this API's credential methods address: the
        // universe's own vault, or a shared one for the vault-addressed
        // methods. Leases stay with it.
        let auth_token_broker = vaults.vault(self.store.config().vault_id).broker().clone();
        let discovery_openai = self.model_discovery_openai.unwrap_or_else(|| {
            Arc::new(
                openai::Client::new(openai::Config::from_env_transport())
                    .expect("construct OpenAI model discovery client"),
            )
        });
        let discovery_anthropic = self.model_discovery_anthropic.unwrap_or_else(|| {
            Arc::new(
                anthropic::Client::new(anthropic::Config::from_env_transport())
                    .expect("construct Anthropic model discovery client"),
            )
        });
        let model_discovery = ModelDiscoveryService::new(
            discovery_openai,
            discovery_anthropic,
            self.store.config().universe_id,
            vaults.clone(),
            self.model_discovery_cache
                .unwrap_or_else(ModelDiscoveryCache::shared),
            self.model_catalog
                .unwrap_or_else(llm_catalog::ModelCatalog::builtin),
        );
        GatewayAgentApi {
            client: self.client,
            store: self.store,
            task_queue: self.task_queue,
            bot_task_queue: self.bot_task_queue,
            code_task_queue: self.code_task_queue,
            continue_as_new_history_threshold: self.continue_as_new_history_threshold,
            poll_interval: self.poll_interval,
            operation_timeout: self.operation_timeout,
            events_wait_cap: self.events_wait_cap,
            public_base_url: self.public_base_url,
            auth_token_broker,
            mcp_tool_discoverer,
            mcp_private_networks,
            mcp_discovery_gate,
            github_api,
            vaults,
            model_discovery: Arc::new(model_discovery),
            provider_controller_connector: self.provider_controller_connector,
            environment_gateway: self.environment_gateway,
            environment_signals: self.environment_signals,
        }
    }
}

pub struct GatewayAgentApi {
    client: Client,
    store: Arc<PgStore>,
    task_queue: String,
    pub(crate) bot_task_queue: String,
    pub(crate) code_task_queue: String,
    continue_as_new_history_threshold: Option<u32>,
    poll_interval: Duration,
    operation_timeout: Duration,
    events_wait_cap: Duration,
    public_base_url: String,
    auth_token_broker: Arc<dyn CredentialTokenBroker>,
    mcp_tool_discoverer: Arc<dyn McpToolDiscoverer>,
    mcp_private_networks: crate::worker::mcp::McpPrivateNetworkPolicy,
    mcp_discovery_gate: Arc<McpDiscoveryGate>,
    github_api: Arc<dyn GitHubApiClient>,
    vaults: Arc<CredentialVaults>,
    model_discovery: Arc<ModelDiscoveryService>,
    provider_controller_connector: Arc<dyn ProviderControllerConnector>,
    pub(crate) environment_gateway: crate::environments::gateway::EnvironmentGatewayClientConfig,
    environment_signals: Arc<crate::environments::signals::EnvironmentSignals>,
}

impl GatewayAgentApi {
    /// Hosts and networks outbound requests may reach beyond the public
    /// internet. One policy for every outbound HTTP client in the process.
    pub(crate) fn private_networks(&self) -> &crate::worker::mcp::McpPrivateNetworkPolicy {
        &self.mcp_private_networks
    }

    /// The universe's one discovery cache, shared with run preparation.
    pub(crate) fn model_discovery(&self) -> Arc<ModelDiscoveryService> {
        self.model_discovery.clone()
    }

    pub fn builder(client: Client, store: Arc<PgStore>) -> GatewayAgentApiBuilder {
        let environment_gateway = crate::environments::gateway::EnvironmentGatewayClientConfig::new(
            format!("http://{}", super::DEFAULT_ENVIRONMENT_GATEWAY_BIND),
            format!("local-{}", uuid::Uuid::new_v4()),
        );
        GatewayAgentApiBuilder {
            client,
            store,
            task_queue: DEFAULT_TASK_QUEUE.to_owned(),
            bot_task_queue: temporal_workflow::bots::DEFAULT_BOTS_TASK_QUEUE.to_owned(),
            code_task_queue: crate::config::DEFAULT_CODE_TASK_QUEUE.to_owned(),
            continue_as_new_history_threshold: None,
            poll_interval: DEFAULT_POLL_INTERVAL,
            operation_timeout: DEFAULT_OPERATION_TIMEOUT,
            events_wait_cap: DEFAULT_EVENTS_WAIT_CAP,
            public_base_url: DEFAULT_PUBLIC_BASE_URL.to_owned(),
            oauth_token_client: None,
            github_api_client: None,
            model_discovery_openai: None,
            model_discovery_anthropic: None,
            model_discovery_cache: None,
            model_catalog: None,
            credential_vaults: None,
            provider_controller_connector: Arc::new(WebSocketProviderControllerConnector),
            environment_gateway,
            environment_signals: Arc::default(),
        }
    }

    pub(crate) fn store(&self) -> &Arc<PgStore> {
        &self.store
    }

    /// The vault the credential methods of this API address: the universe's
    /// own vault, or the shared vault a vault-addressed API is bound to.
    pub(crate) fn credential_vault_id(&self) -> uuid::Uuid {
        self.store.config().vault_id
    }

    /// Whether this API's credential methods address a shared vault.
    fn addresses_shared_vault(&self) -> bool {
        self.store.config().vault_id != self.store.config().universe_id
    }

    pub(crate) fn temporal_client(&self) -> &Client {
        &self.client
    }

    /// Task queue of the `bots` worker role.
    pub(crate) fn bot_task_queue(&self) -> &str {
        &self.bot_task_queue
    }

    pub fn new(client: Client, store: Arc<PgStore>) -> Self {
        Self::builder(client, store).build()
    }

    pub async fn from_env() -> anyhow::Result<Self> {
        let task_queue = crate::config::task_queue_from_env()?;
        let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
        let store = pg_store_from_env().await?;
        Ok(Self::builder(client, store)
            .with_task_queue(task_queue)
            .build())
    }

    fn allocate_submission_id(&self) -> SubmissionId {
        SubmissionId::new(format!("submit_{}", uuid::Uuid::new_v4().simple()))
    }

    /// Materialize the session's granted features into the provider-aware
    /// toolset. Absent feature = no tools: capability semantics need no
    /// effective-default resolution here.
    pub(crate) fn session_toolset_config(
        session_config: &SessionConfig,
        include_environment_tools: bool,
        include_job_read_tool: bool,
    ) -> ToolsetConfig {
        session_preparation::SessionPreparationService::session_toolset_config(
            session_config,
            include_environment_tools,
            include_job_read_tool,
        )
    }

    /// Sub-agent run start: identical to the public `session/runs/start`
    /// boundary except that the admitted `RunRequestCommand` carries the
    /// execution's cross-session notify-intent. Public callers can request
    /// only the single destination derived from the durable lifecycle
    /// controller.
    pub(crate) async fn start_run_for_subagent(
        &self,
        session_id: &SessionId,
        input: Vec<InputItem>,
        submission_id: SubmissionId,
        notify_on_terminal: Vec<harness::RunTerminalNotifyIntent>,
    ) -> Result<String, AgentApiError> {
        let response = self
            .start_run_internal(
                RunStartParams {
                    session_id: session_id.as_str().to_owned(),
                    source: RunStartSource::Input { items: input },
                    submission_id: Some(submission_id.as_str().to_owned()),
                    config: None,
                    notify_on_terminal: None,
                },
                Some(notify_on_terminal),
            )
            .await?;
        Ok(response.run.id)
    }

    async fn start_run_internal(
        &self,
        params: RunStartParams,
        assignment_notifications: Option<Vec<harness::RunTerminalNotifyIntent>>,
    ) -> Result<RunStartResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_RUNS_START,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let RunStartParams {
            session_id,
            source,
            submission_id,
            config,
            notify_on_terminal,
        } = params;
        let session_id = SessionId::try_new(session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        // The workflow refreshes prompts and catalogs immediately before idle
        // run admission. Scanning here too duplicates environment roundtrips
        // and cannot replace the authoritative refresh at that boundary.
        let record = self.load_session_record(&session_id).await?;
        if record.engine == harness::storage::SessionEngine::External {
            return self
                .start_external_run(
                    &record,
                    source,
                    submission_id,
                    config,
                    notify_on_terminal,
                    assignment_notifications,
                )
                .await;
        }
        let loaded = self.load_core_state(record).await?;
        let notify_on_terminal = run_terminal_notify_intents(
            loaded.state.workflow_tools.lifecycle_controller.as_ref(),
            notify_on_terminal,
            assignment_notifications.unwrap_or_default(),
        )?;
        let submission_id = match submission_id {
            Some(submission_id) => SubmissionId::try_new(submission_id).map_err(|error| {
                AgentApiError::invalid_request(format!("invalid submission id: {error}"))
            })?,
            None => self.allocate_submission_id(),
        };
        let session_config = loaded.state.lifecycle.config.as_ref().ok_or_else(|| {
            AgentApiError::invalid_request(format!("session is not open: {session_id}"))
        })?;
        let run_config = api_config::run_config_for_start(session_config, config)?;
        let RunStartSource::Input { items } = source;
        let input = run_input_from_api(self.store.as_ref(), &items).await?;
        let source = harness::RunRequestSource::Input { input };
        if let Some(existing) = existing_run_submission(
            &loaded.state,
            &submission_id,
            &source,
            &run_config,
            &notify_on_terminal,
        ) {
            return match existing {
                ExistingRunSubmission::ReturnRun { run_id } => {
                    let run = self.project_run_summary_by_id(&session_id, run_id).await?;
                    Ok(RunStartResponse { run })
                }
                ExistingRunSubmission::Reject => Err(duplicate_submission_error(&submission_id)),
            };
        }
        if loaded.state.lifecycle.status != CoreAgentStatus::Open {
            return Err(AgentApiError::rejected(format!(
                "session is not open: {session_id}"
            )));
        }
        self.admit_run_model(session_config, &run_config).await?;
        let harness::RunRequestSource::Input { input } = &source;
        self.refuse_input_that_cannot_fit(session_config, &run_config, input)
            .await?;
        let correlation_token = self
            .submit_core_command(
                &session_id,
                CoreAgentCommand::RequestRun(harness::RunRequestCommand {
                    notify_on_terminal,
                    requested_by: self.requested_by()?,
                    submission_id: Some(submission_id.clone()),
                    source,
                    run_config,
                    model_facts: Default::default(),
                }),
            )
            .await?;
        let run = self
            .wait_for_run_accepted(&session_id, &submission_id, &correlation_token)
            .await?;
        Ok(RunStartResponse { run })
    }

    /// The run's model and effort: a model the run names is admitted like a
    /// session's, with the effort the run will use (its own, else the
    /// session's); a run effort on the session's model must suit it.
    async fn admit_run_model(
        &self,
        config: &harness::SessionConfig,
        run_config: &harness::RunConfig,
    ) -> Result<(), AgentApiError> {
        match &run_config.model_override {
            Some(model) => {
                let effort = run_config
                    .reasoning_effort
                    .as_deref()
                    .or(config.generation.reasoning_effort.as_deref());
                self.admit_model(model, effort).await
            }
            None => {
                self.validate_model_effort(&config.model, run_config.reasoning_effort.as_deref())
                    .await
            }
        }
    }

    async fn refuse_input_that_cannot_fit(
        &self,
        config: &harness::SessionConfig,
        run_config: &harness::RunConfig,
        input: &[ContextEntryInput],
    ) -> Result<(), AgentApiError> {
        let model = run_config.model_override.as_ref().unwrap_or(&config.model);
        refuse_oversized_text(
            self.store.as_ref(),
            input,
            config,
            model,
            self.model_discovery.input_limit(model),
        )
        .await
    }

    fn projector(&self) -> CoreAgentProjector<'_> {
        CoreAgentProjector::new(self.store.as_ref())
    }

    async fn load_session_record(
        &self,
        session_id: &SessionId,
    ) -> Result<harness::storage::SessionRecord, AgentApiError> {
        self.store
            .load_session(session_id)
            .await
            .map_err(map_session_store_error)?
            .ok_or_else(|| AgentApiError::not_found(format!("session not found: {session_id}")))
    }

    async fn load_session_state(
        &self,
        session_id: &SessionId,
    ) -> Result<LoadedSession, AgentApiError> {
        self.load_core_state(self.load_session_record(session_id).await?)
            .await
    }

    async fn load_core_state(
        &self,
        record: harness::storage::SessionRecord,
    ) -> Result<LoadedSession, AgentApiError> {
        if record.engine == harness::storage::SessionEngine::External {
            return Err(AgentApiError::new(
                AgentApiErrorKind::SessionCapabilityUnavailable,
                "this control requires the core session engine",
            ));
        }
        let loaded =
            crate::checkpoint::load_reduction(self.store.as_ref(), self.store.as_ref(), &record)
                .await
                .map_err(|error| AgentApiError::internal(error.to_string()))?;
        if crate::checkpoint::checkpoint_due(&loaded)
            && let Err(error) = crate::checkpoint::write_checkpoint(
                self.store.as_ref(),
                self.store.as_ref(),
                &record,
                &loaded.reduced,
                record.updated_at_ms,
            )
            .await
        {
            tracing::warn!(session_id = %record.session_id, error = %error, "session checkpoint write failed after gateway replay");
        }
        Ok(LoadedSession {
            record,
            state: loaded.reduced.core_state,
        })
    }

    async fn load_retention_root(
        &self,
        record: &harness::storage::SessionRecord,
    ) -> Result<harness::storage::SessionRecord, AgentApiError> {
        if record.retention_root_session_id == record.session_id {
            return Ok(record.clone());
        }
        self.store
            .load_session(&record.retention_root_session_id)
            .await
            .map_err(map_session_store_error)?
            .ok_or_else(|| {
                AgentApiError::internal(format!(
                    "retention root {} is missing for session {}",
                    record.retention_root_session_id, record.session_id
                ))
            })
    }

    async fn project_session_by_id(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionView, AgentApiError> {
        self.project_session_page_by_id(session_id, DEFAULT_RUN_SUMMARY_LIMIT)
            .await
            .map(|(view, _, _)| view)
    }

    async fn project_session_page_by_id(
        &self,
        session_id: &SessionId,
        run_limit: usize,
    ) -> Result<(SessionView, Option<api::RunId>, bool), AgentApiError> {
        let record = self.load_session_record(session_id).await?;
        if record.engine == harness::storage::SessionEngine::External {
            return self.external_session_page(record, run_limit).await;
        }
        let loaded = self.load_core_state(record).await?;
        let retention_root = self.load_retention_root(&loaded.record).await?;
        let retention = session_retention_view(&loaded.record, &retention_root);
        let access = self
            .access_summary(&ResourceRef::Session(session_id.as_str().to_owned()))
            .await?;
        self.projector()
            .project_session(ProjectSession {
                session_id,
                state: &loaded.state,
                record: &loaded.record,
                retention: &retention,
                access: &access,
                run_limit,
                run_cursor: None,
            })
            .await
    }

    fn session_mutation_view(&self, loaded: &LoadedSession) -> SessionMutationView {
        SessionMutationView {
            id: loaded.record.session_id.as_str().to_owned(),
            lifecycle_status: api_projection::session_lifecycle_status(&loaded.state),
            activity: api_projection::session_activity(&loaded.state),
            head_cursor: loaded
                .record
                .head
                .as_ref()
                .map(|head| event_cursor(head.seq)),
            config_revision: loaded.state.lifecycle.config_revision,
            context_revision: loaded.state.context.revision,
        }
    }

    async fn session_mutation_view_by_id(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionMutationView, AgentApiError> {
        let record = self.load_session_record(session_id).await?;
        if record.engine == harness::storage::SessionEngine::External {
            return Ok(external::mutation_view(&record));
        }
        let loaded = self.load_core_state(record).await?;
        Ok(self.session_mutation_view(&loaded))
    }

    /// What a mutation answers with. It never projects the run's events, so a long run
    /// cannot fail a mutation that has landed.
    async fn project_run_summary_by_id(
        &self,
        session_id: &SessionId,
        run_id: RunId,
    ) -> Result<RunSummaryView, AgentApiError> {
        let record = self.load_session_record(session_id).await?;
        if record.engine == harness::storage::SessionEngine::External {
            return self
                .external_run(&record, run_id)
                .await?
                .summary(self.store.as_ref())
                .await;
        }
        let loaded = self.load_core_state(record).await?;
        let pruned = self.pruned_run_record(&loaded, run_id).await?;
        self.projector()
            .project_run_summary(&loaded.state, pruned.as_ref(), run_id)
            .await?
            .ok_or_else(|| AgentApiError::not_found(format!("run not found: {run_id}")))
    }

    /// A run reduced state has pruned, read back from the session's log.
    async fn pruned_run_record(
        &self,
        loaded: &LoadedSession,
        run_id: RunId,
    ) -> Result<Option<harness::RunRecord>, AgentApiError> {
        if !loaded.state.runs.is_pruned(run_id) {
            return Ok(None);
        }
        Ok(pruned_runs::read_pruned_runs(
            self.store.as_ref(),
            &loaded.record.session_id,
            RunId::new(run_id.as_u64() + 1),
            1,
        )
        .await?
        .into_iter()
        .find(|run| run.run_id == run_id))
    }

    /// Project one run from what `run_events` keeps of its events.
    async fn project_loaded_run(
        &self,
        loaded: &LoadedSession,
        run_id: RunId,
    ) -> Result<RunView, AgentApiError> {
        let pruned = self.pruned_run_record(loaded, run_id).await?;
        let metadata = run_projection_metadata(&loaded.state, run_id)
            .or_else(|| pruned.as_ref().map(terminal_run_projection_metadata))
            .ok_or_else(|| AgentApiError::not_found(format!("run not found: {run_id}")))?;
        let window = run_events::read_run_events(
            self.store.as_ref(),
            &loaded.record,
            run_id,
            metadata.first_seq,
            metadata.terminal_seq,
            MAX_RUN_DETAIL_EVENTS,
        )
        .await?;
        self.projector()
            .project_run_with_metadata(ProjectRun {
                state: &loaded.state,
                entries: &window.entries,
                run_id,
                status: metadata.status,
                output: metadata.output,
                source: metadata.source,
                started_at_ms: metadata.started_at_ms,
                finished_at_ms: metadata.finished_at_ms,
                usage: metadata
                    .usage
                    .or(pruned.as_ref().and(window.usage.as_ref())),
                failure: metadata.failure,
                earlier_events_omitted: window.earlier_events_omitted,
            })
            .await
    }
}

pub(super) struct LoadedSession {
    pub(super) record: harness::storage::SessionRecord,
    pub(super) state: harness::CoreAgentState,
}

struct RunProjectionMetadata<'a> {
    failure: Option<&'a harness::RunFailure>,
    output: Option<&'a harness::ContentRef>,
    status: api::RunStatus,
    first_seq: harness::EventSeq,
    terminal_seq: Option<harness::EventSeq>,
    source: &'a harness::RunSource,
    started_at_ms: Option<u64>,
    finished_at_ms: Option<u64>,
    usage: Option<&'a harness::LlmUsage>,
}

fn terminal_run_projection_metadata(run: &harness::RunRecord) -> RunProjectionMetadata<'_> {
    RunProjectionMetadata {
        failure: run.failure.as_ref(),
        status: core_run_status_to_api_status(run.status),
        first_seq: run.first_seq,
        terminal_seq: Some(run.terminal_seq),
        output: run.output.as_ref(),
        source: &run.source,
        started_at_ms: run.started_at_ms,
        finished_at_ms: Some(run.finished_at_ms),
        usage: run.usage.as_ref(),
    }
}

fn run_projection_metadata(
    state: &harness::CoreAgentState,
    run_id: RunId,
) -> Option<RunProjectionMetadata<'_>> {
    state
        .runs
        .finished
        .iter()
        .find(|run| run.run_id == run_id)
        .map(terminal_run_projection_metadata)
        .or_else(|| {
            state
                .runs
                .active
                .as_ref()
                .filter(|run| run.run_id == run_id)
                .map(|run| RunProjectionMetadata {
                    failure: None,
                    status: core_run_status_to_api_status(run.status),
                    first_seq: run.first_seq,
                    terminal_seq: None,
                    output: None,
                    source: &run.source,
                    started_at_ms: run.started_at_ms,
                    finished_at_ms: None,
                    usage: run.usage.as_ref(),
                })
        })
        .or_else(|| {
            state
                .runs
                .queued
                .iter()
                .find(|run| run.run_id == run_id)
                .map(|run| RunProjectionMetadata {
                    failure: None,
                    status: api::RunStatus::Queued,
                    first_seq: run.first_seq,
                    terminal_seq: None,
                    output: None,
                    source: &run.source,
                    started_at_ms: None,
                    finished_at_ms: None,
                    usage: None,
                })
        })
}

fn declared_workflow_tools_from_api(
    input: SessionIntegrationInput,
) -> Result<DeclaredSessionWorkflowTools, AgentApiError> {
    if input.lifecycle_controller.is_none() && input.tools.is_empty() {
        return Err(AgentApiError::invalid_request(
            "session integration requires a lifecycle controller or at least one workflow tool",
        ));
    }
    let lifecycle_controller = input.lifecycle_controller.map(workflow_endpoint_from_api);
    let tools = input
        .tools
        .into_iter()
        .map(|declaration| {
            let tool_id = WorkflowToolId::try_new(declaration.definition.workflow_tool_id)
                .map_err(|error| {
                    AgentApiError::invalid_request(format!("invalid workflow tool id: {error}"))
                })?;
            if is_core_environment_job_tool_id(tool_id.as_str()) {
                return Err(AgentApiError::invalid_request(format!(
                    "workflow tool id {tool_id} is reserved"
                )));
            }
            let registry_id =
                ToolId::try_new(declaration.definition.tool.name).map_err(|error| {
                    AgentApiError::invalid_request(format!(
                        "invalid workflow tool {tool_id} name: {error}"
                    ))
                })?;
            let parallelism = match declaration.definition.tool.parallelism {
                ToolParallelismView::Exclusive => ToolParallelism::Exclusive,
                ToolParallelismView::ParallelSafe => ToolParallelism::ParallelSafe,
            };
            let kind = match declaration.definition.tool.kind {
                WorkflowToolKindInput::Function {
                    description_ref,
                    input_schema_ref,
                    output_schema_ref,
                    strict,
                    provider_options_ref,
                } => ToolKind::Function(FunctionToolSpec {
                    description_ref: parse_workflow_tool_blob_ref(
                        &tool_id,
                        "descriptionRef",
                        description_ref,
                    )?,
                    input_schema_ref: parse_required_workflow_tool_blob_ref(
                        &tool_id,
                        "inputSchemaRef",
                        input_schema_ref,
                    )?,
                    output_schema_ref: parse_workflow_tool_blob_ref(
                        &tool_id,
                        "outputSchemaRef",
                        output_schema_ref,
                    )?,
                    strict,
                    provider_options_ref: parse_workflow_tool_blob_ref(
                        &tool_id,
                        "providerOptionsRef",
                        provider_options_ref,
                    )?,
                }),
            };
            let target = match declaration.target {
                WorkflowToolTargetInput::Bound { receiver, dispatch } => {
                    WorkflowToolTarget::Bound {
                        receiver: workflow_endpoint_from_api(receiver),
                        dispatch: match dispatch {
                            BoundWorkflowToolDispatchInput::Pull => BoundWorkflowToolDispatch::Pull,
                            BoundWorkflowToolDispatchInput::Push => BoundWorkflowToolDispatch::Push,
                        },
                    }
                }
                WorkflowToolTargetInput::Start { start } => WorkflowToolTarget::Start {
                    start: WorkflowStartRef {
                        recipe_format: start.recipe_format,
                        recipe_revision: start.recipe_revision,
                        recipe_ref: parse_required_workflow_tool_blob_ref(
                            &tool_id,
                            "target.start.recipeRef",
                            start.recipe_ref,
                        )?,
                        recipe_fingerprint: start.recipe_fingerprint,
                    },
                },
            };
            let completion = match declaration.completion {
                WorkflowToolCompletionInput::Accepted => WorkflowToolCompletion::Accepted,
                WorkflowToolCompletionInput::Joined {
                    reply_schema_ref,
                    deadline_after_ms,
                } => WorkflowToolCompletion::Joined {
                    reply_schema_ref: parse_workflow_tool_blob_ref(
                        &tool_id,
                        "completion.replySchemaRef",
                        reply_schema_ref,
                    )?,
                    deadline_after_ms,
                },
                WorkflowToolCompletionInput::Promises {
                    reply_schema_ref,
                    deadline_after_ms,
                    max_promises,
                    key_source,
                } => WorkflowToolCompletion::Promises {
                    reply_schema_ref: parse_workflow_tool_blob_ref(
                        &tool_id,
                        "completion.replySchemaRef",
                        reply_schema_ref,
                    )?,
                    deadline_after_ms,
                    max_promises,
                    key_source: match key_source {
                        WorkflowToolCompletionKeySourceInput::Reply => {
                            WorkflowToolCompletionKeySource::Reply
                        }
                        WorkflowToolCompletionKeySourceInput::StringArray { pointer } => {
                            WorkflowToolCompletionKeySource::StringArray { pointer }
                        }
                        WorkflowToolCompletionKeySourceInput::ArrayItemField { pointer, field } => {
                            WorkflowToolCompletionKeySource::ArrayItemField { pointer, field }
                        }
                        WorkflowToolCompletionKeySourceInput::ArrayIndices { pointer, prefix } => {
                            WorkflowToolCompletionKeySource::ArrayIndices { pointer, prefix }
                        }
                    },
                },
            };
            Ok(WorkflowToolDeclaration::new(
                WorkflowToolDefinition {
                    workflow_tool_id: tool_id,
                    schema_revision: declaration.definition.schema_revision,
                    semantic_type: declaration.definition.semantic_type,
                    tool: ToolSpec {
                        id: registry_id,
                        kind,
                        parallelism,
                        execution: harness::ToolExecutionSpec::default(),
                    },
                },
                target,
                completion,
            ))
        })
        .collect::<Result<Vec<_>, AgentApiError>>()?;
    Ok(DeclaredSessionWorkflowTools {
        version: input.version,
        lifecycle_controller,
        tools,
    })
}

fn workflow_endpoint_from_api(input: WorkflowEndpointInput) -> WorkflowEndpointRef {
    WorkflowEndpointRef {
        workflow_id: input.workflow_id,
        workflow_kind: input.workflow_kind,
    }
}

fn parse_required_workflow_tool_blob_ref(
    tool_id: &WorkflowToolId,
    field: &str,
    value: String,
) -> Result<BlobRef, AgentApiError> {
    BlobRef::parse(value).map_err(|error| {
        AgentApiError::invalid_request(format!("invalid workflow tool {tool_id} {field}: {error}"))
    })
}

fn parse_workflow_tool_blob_ref(
    tool_id: &WorkflowToolId,
    field: &str,
    value: Option<String>,
) -> Result<Option<BlobRef>, AgentApiError> {
    value
        .map(|value| parse_required_workflow_tool_blob_ref(tool_id, field, value))
        .transpose()
}

fn run_terminal_notify_intents(
    lifecycle_controller: Option<&WorkflowEndpointRef>,
    notification: Option<RunTerminalNotificationInput>,
    internal: Vec<harness::RunTerminalNotifyIntent>,
) -> Result<Vec<harness::RunTerminalNotifyIntent>, AgentApiError> {
    let Some(notification) = notification else {
        return Ok(internal);
    };
    if !internal.is_empty() {
        return Err(AgentApiError::invalid_request(
            "run terminal notification cannot be combined with internal notify intents",
        ));
    }
    let controller = lifecycle_controller.ok_or_else(|| {
        AgentApiError::invalid_request("notifyOnTerminal requires a session lifecycle controller")
    })?;
    if notification.token.is_empty() {
        return Err(AgentApiError::invalid_request(
            "notifyOnTerminal token must not be empty",
        ));
    }
    if notification.token.len() > MAX_RUN_TERMINAL_NOTIFICATION_TOKEN_BYTES {
        return Err(AgentApiError::invalid_request(format!(
            "notifyOnTerminal token is too long: {} bytes, max {}",
            notification.token.len(),
            MAX_RUN_TERMINAL_NOTIFICATION_TOKEN_BYTES
        )));
    }
    Ok(vec![harness::RunTerminalNotifyIntent {
        holder_workflow_id: controller.workflow_id.clone(),
        token: notification.token,
    }])
}

fn is_core_environment_job_tool_id(tool_id: &str) -> bool {
    matches!(
        tool_id,
        JOB_SUBMIT_WORKFLOW_TOOL_ID | JOB_RUN_WORKFLOW_TOOL_ID
    )
}

fn is_core_environment_job_binding(binding: &harness::WorkflowToolBinding) -> bool {
    is_core_environment_job_tool_id(binding.definition.workflow_tool_id.as_str())
}

fn is_core_subagent_binding(binding: &harness::WorkflowToolBinding) -> bool {
    tools::subagents::is_subagent_workflow_tool_id(binding.definition.workflow_tool_id.as_str())
}

fn validate_code_deadline_for_existing_bindings(
    state: &harness::CoreAgentState,
    features: &harness::FeaturesConfig,
) -> Result<(), AgentApiError> {
    let Some(feature) = &features.code_mode else {
        return Ok(());
    };
    if let Some(binding) = state.workflow_tools.bindings.get(&WorkflowToolId::new(
        tools::code::CODE_EXECUTE_WORKFLOW_TOOL_ID,
    )) && !matches!(binding.completion, WorkflowToolCompletion::Joined { deadline_after_ms: Some(deadline_after_ms), .. }
            if feature.limits.timeout_ms.saturating_add(tools::code::CODE_EXECUTION_OVERHEAD_MS) <= deadline_after_ms)
    {
        return Err(AgentApiError::invalid_request(
            "code mode timeout exceeds this session's immutable workflow binding deadline",
        ));
    }
    Ok(())
}

/// The environments a batch of job handles addresses, each authorized once.
/// A batch names at least one job.
fn job_environments(
    method: &str,
    jobs: &[SessionJobHandleInput],
) -> Result<Vec<ResourceRef>, AgentApiError> {
    if jobs.is_empty() {
        return Err(AgentApiError::invalid_request(format!(
            "{method} requires at least one job"
        )));
    }
    let environments: BTreeSet<&str> = jobs.iter().map(|job| job.environment_id.as_str()).collect();
    Ok(environments
        .into_iter()
        .map(|id| ResourceRef::Environment(id.to_owned()))
        .collect())
}

impl GatewayAgentApi {
    /// Resolve and authorize a workspace file before either JSON or binary transfer.
    pub(crate) async fn workspace_file_blob_ref(
        &self,
        params: VfsWorkspaceFileReadParams,
    ) -> Result<BlobRef, AgentApiError> {
        self.authorize_method(
            METHOD_VFS_WORKSPACES_FILES_READ,
            Some(ResourceRef::Workspace(params.workspace_id.clone())),
        )
        .await?;
        let path = vfs::VfsPath::parse(&params.path)
            .map_err(|error| AgentApiError::invalid_request(error.to_string()))?;
        let workspace = self
            .read_vfs_workspace_record(VfsWorkspaceReadParams {
                workspace_id: params.workspace_id,
            })
            .await?;
        let manifest =
            vfs::read_snapshot_manifest(self.store.as_ref(), &workspace.head_snapshot_ref)
                .await
                .map_err(map_vfs_read_error)?;
        let file = match vfs::lookup_snapshot_path(&manifest, &path) {
            Ok(vfs::VfsNode::File(file)) => file,
            Ok(_) => return Err(AgentApiError::invalid_request("path is not a file")),
            Err(vfs::VfsError::NotFound { .. }) => {
                return Err(AgentApiError::not_found("file not found"));
            }
            Err(error) => return Err(map_vfs_read_error(error)),
        };
        Ok(file.blob_ref.clone())
    }
}

#[async_trait]
impl AgentApiService for GatewayAgentApi {
    // ── Bots ────────────────────────────────────────────────────────────

    async fn create_bot(
        &self,
        params: BotCreateParams,
    ) -> Result<BotCreateResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_CREATE,
            Some(ResourceRef::Bot(params.bot.bot_id.as_str().to_owned())),
        )
        .await?;
        self.create_bot_record(params).await
    }

    async fn put_bot(&self, params: BotPutParams) -> Result<BotPutResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_PUT,
            Some(ResourceRef::Bot(params.bot.bot_id.as_str().to_owned())),
        )
        .await?;
        let bot = self
            .put_bot_record(params.bot, params.expected_revision)
            .await?;
        Ok(BotPutResponse { bot: bot.view() })
    }

    async fn read_bot(&self, params: BotReadParams) -> Result<BotReadResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_READ,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        let (row, access) = self
            .store
            .bot_roster_filtered(None, Some(params.bot_id.as_str()))
            .await
            .map_err(crate::bots::map_bot_error)?
            .into_iter()
            .next()
            .ok_or_else(|| AgentApiError::not_found("bot not found"))?;
        Ok(BotReadResponse {
            status: row.status,
            bot: row.bot.view(),
            access,
        })
    }

    async fn list_bots(&self, params: BotListParams) -> Result<BotListResponse, AgentApiError> {
        self.authorize_method(METHOD_BOTS_LIST, None).await?;
        self.list_bot_roster(params).await
    }

    async fn close_bot(&self, params: BotCloseParams) -> Result<BotCloseResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_CLOSE,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        let bot = self.close_bot_record(&params.bot_id).await?;
        Ok(BotCloseResponse { bot: bot.view() })
    }

    async fn delete_bot(
        &self,
        params: BotDeleteParams,
    ) -> Result<BotDeleteResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_DELETE,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        let (bot, deleted_sessions) = self.delete_bot_record(&params.bot_id).await?;
        Ok(BotDeleteResponse {
            bot: bot.view(),
            deleted_sessions,
        })
    }

    async fn read_bot_state(
        &self,
        params: BotStateReadParams,
    ) -> Result<BotStateReadResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_STATE_READ,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        let state = self.bot_state_view(&params.bot_id).await?;
        Ok(BotStateReadResponse { state })
    }

    async fn rotate_bot_session(
        &self,
        params: BotSessionRotateParams,
    ) -> Result<BotSessionRotateResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_SESSIONS_ROTATE,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        let accepted = self
            .rotate_bot_session_record(&params.bot_id, &params.session_id)
            .await?;
        Ok(BotSessionRotateResponse { accepted })
    }

    async fn put_bot_trigger(
        &self,
        params: BotTriggerPutParams,
    ) -> Result<BotTriggerPutResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_TRIGGERS_PUT,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        let record = self
            .put_bot_trigger_record(&params.bot_id, params.trigger, params.expected_revision)
            .await?;
        Ok(BotTriggerPutResponse {
            trigger: record.view(),
            secrets: self.trigger_secrets_view(&record),
        })
    }

    async fn read_bot_trigger(
        &self,
        params: BotTriggerReadParams,
    ) -> Result<BotTriggerReadResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_TRIGGERS_READ,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        let record = ::bots::BotTriggerStore::read_bot_trigger(
            self.store.as_ref(),
            &params.bot_id,
            &params.trigger_id,
        )
        .await
        .map_err(crate::bots::map_bot_error)?;
        Ok(BotTriggerReadResponse {
            trigger: record.view(),
        })
    }

    async fn list_bot_triggers(
        &self,
        params: BotTriggerListParams,
    ) -> Result<BotTriggerListResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_TRIGGERS_LIST,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        ::bots::BotStore::read_bot(self.store.as_ref(), &params.bot_id)
            .await
            .map_err(crate::bots::map_bot_error)?;
        let records =
            ::bots::BotTriggerStore::list_bot_triggers(self.store.as_ref(), &params.bot_id)
                .await
                .map_err(crate::bots::map_bot_error)?;
        Ok(BotTriggerListResponse {
            triggers: records.iter().map(::bots::BotTriggerRecord::view).collect(),
        })
    }

    async fn read_bot_trigger_secrets(
        &self,
        params: BotTriggerSecretsReadParams,
    ) -> Result<BotTriggerSecretsReadResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_TRIGGERS_SECRETS_READ,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        self.read_bot_trigger_secrets_record(&params.bot_id, &params.trigger_id)
            .await
    }

    async fn delete_bot_trigger(
        &self,
        params: BotTriggerDeleteParams,
    ) -> Result<BotTriggerDeleteResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_TRIGGERS_DELETE,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        let record = self
            .delete_bot_trigger_record(&params.bot_id, &params.trigger_id)
            .await?;
        Ok(BotTriggerDeleteResponse {
            trigger: record.view(),
        })
    }

    async fn admit_bot_event(
        &self,
        params: BotEventAdmitParams,
    ) -> Result<BotEventAdmitResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_EVENTS_ADMIT,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        let (record, duplicate) = self
            .admit_bot_event_record(&params.bot_id, params.event)
            .await?;
        Ok(BotEventAdmitResponse {
            event: record.view(),
            duplicate,
        })
    }

    async fn replay_bot_event(
        &self,
        params: BotEventReplayParams,
    ) -> Result<BotEventReplayResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_EVENTS_REPLAY,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        let record = self
            .replay_bot_event_record(&params.bot_id, params.seq)
            .await?;
        Ok(BotEventReplayResponse {
            event: record.view(),
        })
    }

    async fn list_bot_events(
        &self,
        params: BotEventListParams,
    ) -> Result<BotEventListResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_EVENTS_LIST,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        let (records, next_cursor) = self
            .list_bot_events_page(&params.bot_id, params.limit, params.cursor)
            .await?;
        Ok(BotEventListResponse {
            events: records.iter().map(|record| record.view()).collect(),
            next_cursor,
        })
    }

    async fn read_bot_event(
        &self,
        params: BotEventReadParams,
    ) -> Result<BotEventReadResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_EVENTS_READ,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        self.read_bot_event_with_document(&params.bot_id, params.seq)
            .await
    }

    async fn test_bot_filter(
        &self,
        params: BotFilterTestParams,
    ) -> Result<BotFilterTestResponse, AgentApiError> {
        self.authorize_method(
            METHOD_BOTS_FILTERS_TEST,
            Some(ResourceRef::Bot(params.bot_id.as_str().to_owned())),
        )
        .await?;
        self.test_bot_filter_records(params).await
    }

    async fn start_transcription(
        &self,
        params: TranscriptionStartParams,
    ) -> Result<TranscriptionResponse, AgentApiError> {
        self.start_transcription_impl(params).await
    }
    async fn read_transcription(
        &self,
        params: TranscriptionReadParams,
    ) -> Result<TranscriptionResponse, AgentApiError> {
        self.read_transcription_impl(params).await
    }
    async fn cancel_transcription(
        &self,
        params: TranscriptionCancelParams,
    ) -> Result<TranscriptionResponse, AgentApiError> {
        self.cancel_transcription_impl(params).await
    }

    async fn read_model_defaults(
        &self,
        _params: api::ModelDefaultsReadParams,
    ) -> Result<api::ModelDefaultsResponse, AgentApiError> {
        self.authorize_method(api::METHOD_MODELS_DEFAULTS_READ, None)
            .await?;
        let defaults = self
            .store
            .read_model_defaults()
            .await
            .map_err(model_defaults::map_store_error)?;
        Ok(api::ModelDefaultsResponse { defaults })
    }

    async fn put_model_defaults(
        &self,
        params: api::ModelDefaultsPutParams,
    ) -> Result<api::ModelDefaultsResponse, AgentApiError> {
        self.authorize_method(api::METHOD_MODELS_DEFAULTS_PUT, None)
            .await?;
        if let Some(model) = &params.model {
            params.slot.validate_model(model)?;
            self.admit_model_config(model).await?;
        }
        let defaults = self
            .store
            .put_model_defaults(params)
            .await
            .map_err(model_defaults::map_store_error)?;
        Ok(api::ModelDefaultsResponse { defaults })
    }

    async fn list_models(
        &self,
        params: ModelListParams,
    ) -> Result<ModelListResponse, AgentApiError> {
        self.authorize_method(METHOD_MODELS_LIST, None).await?;
        Ok(self.model_discovery.list(params.selectable_only).await)
    }

    /// Idempotent on a client-supplied session id: when the session already
    /// exists, the existing session view is returned (creation fields such as
    /// config, metadata, profile, and retention are ignored).
    /// This keeps a retried `session/start` + `session/runs/start` pair safe
    /// end to end.
    async fn start_session(
        &self,
        mut params: SessionStartParams,
    ) -> Result<SessionStartResponse, AgentApiError> {
        self.authorize_method(METHOD_SESSION_START, None).await?;
        let workflow_tools = params
            .integration
            .take()
            .map(declared_workflow_tools_from_api)
            .transpose()?;
        // The runtime signals these endpoints on the caller's behalf, so an
        // endpoint inside the runtime's own `{universe}/…` namespace must be
        // in the caller's universe; plugin workflows live outside it.
        if let Some(workflow_tools) = &workflow_tools {
            if let Some(controller) = &workflow_tools.lifecycle_controller {
                self.require_universe_workflow_reference(
                    "lifecycleController.workflowId",
                    &controller.workflow_id,
                )?;
            }
            for tool in &workflow_tools.tools {
                if let Some(receiver) = tool.target.bound_receiver() {
                    self.require_universe_workflow_reference(
                        &format!(
                            "workflow tool {} receiver.workflowId",
                            tool.definition.workflow_tool_id
                        ),
                        &receiver.workflow_id,
                    )?;
                }
            }
        }
        self.start_session_internal(
            params,
            false,
            false,
            workflow_tools,
            session_lifecycle::StoppedExecution::Restart,
        )
        .await
    }

    async fn create_profile(
        &self,
        params: ProfileCreateParams,
    ) -> Result<ProfileCreateResponse, AgentApiError> {
        self.authorize_method(
            METHOD_PROFILES_CREATE,
            Some(ResourceRef::Profile(
                params.profile.profile_id.as_str().to_owned(),
            )),
        )
        .await?;
        self.create_profile_record(params).await
    }

    async fn read_profile(
        &self,
        params: ProfileReadParams,
    ) -> Result<ProfileReadResponse, AgentApiError> {
        self.authorize_method(
            METHOD_PROFILES_READ,
            Some(ResourceRef::Profile(params.profile_id.as_str().to_owned())),
        )
        .await?;
        self.read_profile_record(params).await
    }

    async fn list_profiles(
        &self,
        params: ProfileListParams,
    ) -> Result<ProfileListResponse, AgentApiError> {
        self.authorize_method(METHOD_PROFILES_LIST, None).await?;
        self.list_profile_records(params).await
    }

    async fn put_profile(
        &self,
        params: ProfilePutParams,
    ) -> Result<ProfilePutResponse, AgentApiError> {
        self.authorize_method(
            METHOD_PROFILES_PUT,
            Some(ResourceRef::Profile(
                params.profile.profile_id.as_str().to_owned(),
            )),
        )
        .await?;
        self.put_profile_record(params).await
    }

    async fn delete_profile(
        &self,
        params: ProfileDeleteParams,
    ) -> Result<ProfileDeleteResponse, AgentApiError> {
        self.authorize_method(
            METHOD_PROFILES_DELETE,
            Some(ResourceRef::Profile(params.profile_id.as_str().to_owned())),
        )
        .await?;
        self.delete_profile_record(params).await
    }

    async fn apply_profile(
        &self,
        params: ProfileApplyParams,
    ) -> Result<ProfileApplyResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_PROFILES_APPLY,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        self.apply_profile_to_session(params).await
    }

    async fn session_config_options(
        &self,
        params: SessionConfigOptionsParams,
    ) -> Result<SessionConfigOptionsResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_CONFIG_OPTIONS,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let record = self.load_session_record(&session_id).await?;
        if record.engine != harness::storage::SessionEngine::External {
            return Err(AgentApiError::new(
                AgentApiErrorKind::SessionCapabilityUnavailable,
                "live configuration options require an external session",
            ));
        }
        self.discover_external_options(&record).await
    }

    async fn put_session_config(
        &self,
        params: SessionConfigPutParams,
    ) -> Result<SessionConfigPutResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_CONFIG_PUT,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let record = self.load_session_record(&session_id).await?;
        let config = match (record.engine, params.config) {
            (harness::storage::SessionEngine::Core, SessionConfigDocument::Core(config)) => *config,
            (
                harness::storage::SessionEngine::External,
                SessionConfigDocument::External(config),
            ) => {
                return self
                    .put_external_config(&record, config, params.expected_config_revision)
                    .await;
            }
            _ => return Err(external::config_engine_mismatch()),
        };
        let loaded = self.load_core_state(record).await?;
        if loaded.state.lifecycle.status != CoreAgentStatus::Open {
            return Err(AgentApiError::rejected(format!(
                "session is not open: {session_id}"
            )));
        }
        if loaded.state.runs.active.is_some() || !loaded.state.runs.queued.is_empty() {
            return Err(AgentApiError::rejected(
                "session config can only change while no run is active or queued",
            ));
        }
        if let Some(expected) = params.expected_config_revision {
            let actual = loaded.state.lifecycle.config_revision;
            if expected != actual {
                return Err(AgentApiError::conflict(format!(
                    "expected config revision {expected}, got {actual}"
                )));
            }
        }
        let current_model = model_defaults::current_session_model(&loaded.state)?;
        let config = harness_session_config_from_api(config, current_model.clone())?;
        config
            .validate()
            .map_err(|error| AgentApiError::invalid_request(error.message()))?;
        let effort = config.generation.reasoning_effort.as_deref();
        if config.model == current_model {
            self.validate_model_effort(&config.model, effort).await?;
        } else {
            self.admit_model(&config.model, effort).await?;
        }
        let named = api_config::NewlyNamed::in_document(
            &config.features,
            loaded
                .state
                .lifecycle
                .config
                .as_ref()
                .map(|config| &config.features),
        );
        self.validate_session_document(&config.features, &named)
            .await?;
        self.prepare_session_operation(
            &session_id,
            temporal_workflow::SessionOperation::Configure {
                config,
                expected_revision: Some(loaded.state.lifecycle.config_revision),
            },
        )
        .await?;
        let session = self.session_mutation_view_by_id(&session_id).await?;
        Ok(SessionConfigPutResponse { session })
    }

    async fn read_session(
        &self,
        params: SessionReadParams,
    ) -> Result<SessionReadResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_READ,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let limit = match params.run_limit {
            Some(0) => return Err(AgentApiError::invalid_request("runLimit must be positive")),
            Some(limit) => (limit as usize).min(MAX_RUN_SUMMARY_LIMIT),
            None => DEFAULT_RUN_SUMMARY_LIMIT,
        };
        let (mut session, mut next_run_cursor, mut has_older_runs) =
            match self.project_session_page_by_id(&session_id, limit).await {
                Err(error) if is_not_found(&error) => {
                    return Err(self
                        .classify_workflow_interaction_not_found(&session_id)
                        .await);
                }
                page => page?,
            };
        if session.lifecycle_status != SessionLifecycleStatus::Closed
            && let Some(failure) = self
                .open_session_execution_failure(&session_id, session.lifecycle_status)
                .await
        {
            // A closing workflow commits the close and then completes, so a dead
            // execution behind an open row can just mean the row was read first.
            // Anything it committed before ending is in the store by now.
            (session, next_run_cursor, has_older_runs) =
                self.project_session_page_by_id(&session_id, limit).await?;
            if session.lifecycle_status != SessionLifecycleStatus::Closed {
                session.execution_failure = Some(failure);
            }
        }
        tracing::debug!(
            session_id = %session_id,
            summary_page_size = session.runs.len(),
            preview_blob_reads_upper_bound = session.runs.len(),
            has_older_runs,
            "projected bounded session summary"
        );
        Ok(SessionReadResponse {
            session,
            next_run_cursor,
            has_older_runs,
        })
    }

    async fn list_sessions(
        &self,
        params: SessionListParams,
    ) -> Result<SessionListResponse, AgentApiError> {
        self.authorize_method(METHOD_SESSION_LIST, None).await?;
        let limit = match params.limit {
            Some(0) => {
                return Err(AgentApiError::invalid_request("limit must be positive"));
            }
            Some(limit) => (limit as usize).min(MAX_SESSION_LIST_LIMIT),
            None => DEFAULT_SESSION_LIST_LIMIT,
        };
        let cursor = params
            .cursor
            .as_deref()
            .map(decode_session_list_cursor)
            .transpose()?;
        let parent = params
            .parent
            .map(SessionId::try_new)
            .transpose()
            .map_err(|error| AgentApiError::invalid_request(format!("invalid parent: {error}")))?;
        let trees = params
            .trees
            .into_iter()
            .map(SessionId::try_new)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| AgentApiError::invalid_request(format!("invalid trees: {error}")))?;
        let filter = self.access_filter(store_pg::AccessFilter {
            visible_to: params.visible_to,
            within_root: None,
        });
        let page = self
            .store
            .list_sessions_for(
                harness::storage::ListSessions {
                    cursor,
                    limit,
                    closed: params.closed,
                    lifecycle_controlled: params.lifecycle_controlled,
                    subagent: params.subagent,
                    parent,
                    trees,
                    metadata: params.metadata,
                },
                &filter,
            )
            .await
            .map_err(map_session_store_error)?;
        let mut sessions = Vec::with_capacity(page.sessions.len());
        for (record, access) in page.sessions {
            let root = self.load_retention_root(&record).await?;
            sessions.push(session_summary_view(record, &root, access));
        }
        Ok(SessionListResponse {
            sessions,
            next_cursor: page.next_cursor.as_ref().map(encode_session_list_cursor),
        })
    }

    async fn rename_session(
        &self,
        params: SessionRenameParams,
    ) -> Result<SessionRenameResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_RENAME,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        if let Some(display_name) = &params.display_name {
            input::reject_nul("displayName", display_name)?;
        }
        let record = self
            .store
            .set_session_display_name(&session_id, params.display_name)
            .await
            .map_err(map_session_store_error)?;
        let root = self.load_retention_root(&record).await?;
        Ok(SessionRenameResponse {
            session: self.session_summary(record, &root).await?,
        })
    }

    async fn put_session_metadata(
        &self,
        params: SessionMetadataPutParams,
    ) -> Result<SessionMetadataPutResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_METADATA_PUT,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        validate_caller_metadata(&params.metadata)?;
        let record = self
            .store
            .set_session_metadata(&session_id, params.metadata)
            .await
            .map_err(map_session_store_error)?;
        let root = self.load_retention_root(&record).await?;
        Ok(SessionMetadataPutResponse {
            session: self.session_summary(record, &root).await?,
        })
    }

    async fn put_session_retention(
        &self,
        params: SessionRetentionPutParams,
    ) -> Result<SessionRetentionPutResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_RETENTION_PUT,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        validate_delete_after_close_ms(params.delete_after_close_ms)?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let record = self
            .store
            .set_session_retention(&session_id, params.delete_after_close_ms)
            .await
            .map_err(map_session_store_error)?;
        let root = record.clone();
        Ok(SessionRetentionPutResponse {
            session: self.session_summary(record, &root).await?,
        })
    }

    async fn read_session_events(
        &self,
        params: SessionEventsReadParams,
    ) -> Result<SessionEventsReadResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_EVENTS_READ,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        if params.direction == SessionEventDirection::Backward {
            let response =
                event_history::read(self.store.as_ref(), self.store.as_ref(), params).await?;
            return Ok(response);
        }
        if params.before.is_some() {
            return Err(AgentApiError::invalid_request(
                "before requires backward direction",
            ));
        }
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let record = self
            .store
            .load_session(&session_id)
            .await
            .map_err(map_session_store_error)?
            .ok_or_else(|| AgentApiError::not_found(format!("session not found: {session_id}")))?;
        let limit = event_page_limit(params.limit)?;
        // Long-poll: clamp the requested wait to the server cap and park
        // until an event lands past the cursor or the deadline passes. A
        // `session/close` appends a lifecycle event, so parked readers
        // observe closes as a normal wakeup.
        let wait = Duration::from_millis(params.wait_ms.unwrap_or(0)).min(self.events_wait_cap);
        let deadline = Instant::now() + wait;
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            session_id.as_str(),
        );
        loop {
            let page = self
                .store
                .read_after(ReadSessionEvents {
                    session_id: session_id.clone(),
                    after: params
                        .after
                        .map(|cursor| harness::EventSeq::new(cursor.seq)),
                    limit,
                })
                .await
                .map_err(map_session_store_error)?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if page.entries.is_empty() && !remaining.is_zero() {
                store_pg::changes::wait_for_change(
                    &mut changes,
                    Duration::from_secs(5).min(remaining),
                )
                .await;
                continue;
            }
            let head_cursor = self
                .store
                .head(&session_id)
                .await
                .map_err(map_session_store_error)?
                .map(|position| event_cursor(position.seq));
            let mut events = Vec::with_capacity(page.entries.len());
            for entry in &page.entries {
                events.push(
                    api_projection::project_stored_entry(
                        self.store.as_ref(),
                        record.engine,
                        &session_id,
                        entry,
                    )
                    .await?,
                );
            }

            return Ok(SessionEventsReadResponse {
                events,
                next_cursor: page.next_after.map(event_cursor),
                head_cursor,
                complete: page.complete,
            });
        }
    }

    async fn restart_session(
        &self,
        params: SessionRestartParams,
    ) -> Result<SessionRestartResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_RESTART,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        if self
            .store
            .session_is_deleted(session_id.as_str())
            .await
            .map_err(map_session_store_error)?
        {
            return Err(AgentApiError::not_found(format!(
                "session not found: {session_id}"
            )));
        }
        if let Some(record) = self.external_record(&session_id).await? {
            return self.restart_external_session(&record).await;
        }
        self.restart_session_from_log(&session_id).await
    }

    async fn close_session(
        &self,
        params: SessionCloseParams,
    ) -> Result<SessionCloseResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_CLOSE,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let response = self
            .close_one_session(session_id.clone(), params.force)
            .await?;
        self.close_owned_children(session_id).await?;
        Ok(response)
    }

    async fn share_session(
        &self,
        params: SessionShareParams,
    ) -> Result<SessionShareResponse, AgentApiError> {
        let resource = ResourceRef::Session(params.session_id);
        self.authorize_method(METHOD_SESSION_SHARE, Some(resource.clone()))
            .await?;
        let store = self.access_store();
        let internal =
            |error: store_pg::AccessStoreError| AgentApiError::internal(error.to_string());
        let access = store
            .session_access(self.universe_id(), resource.id())
            .await
            .map_err(internal)?
            .ok_or_else(|| authorization::not_found(&resource))?;
        if access.root != resource {
            return Err(AgentApiError::rejected(if access.bot.is_some() {
                "a bot's session follows its bot, which is shared with the universe"
            } else {
                "a delegated session follows its root session: share that one"
            }));
        }
        if !store
            .share_session(self.universe_id(), resource.id())
            .await
            .map_err(internal)?
        {
            return Err(AgentApiError::rejected(
                "the session is already shared with the universe",
            ));
        }
        Ok(SessionShareResponse {
            access: self.access_summary(&resource).await?,
        })
    }

    async fn unshare_session(
        &self,
        params: SessionUnshareParams,
    ) -> Result<SessionUnshareResponse, AgentApiError> {
        let resource = ResourceRef::Session(params.session_id);
        self.authorize_method(METHOD_SESSION_UNSHARE, Some(resource.clone()))
            .await?;
        let store = self.access_store();
        let internal =
            |error: store_pg::AccessStoreError| AgentApiError::internal(error.to_string());
        let access = store
            .session_access(self.universe_id(), resource.id())
            .await
            .map_err(internal)?
            .ok_or_else(|| authorization::not_found(&resource))?;
        if access.root != resource {
            return Err(AgentApiError::rejected(if access.bot.is_some() {
                "a bot's session follows its bot, which is shared with the universe"
            } else {
                "a delegated session follows its root session: unshare that one"
            }));
        }
        if !store
            .unshare_session(self.universe_id(), resource.id())
            .await
            .map_err(internal)?
        {
            return Err(AgentApiError::rejected(
                "the session is not shared with the universe",
            ));
        }
        Ok(SessionUnshareResponse {
            access: self.access_summary(&resource).await?,
        })
    }

    async fn delete_session(
        &self,
        params: SessionDeleteParams,
    ) -> Result<SessionDeleteResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_DELETE,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        if params.cascade {
            self.authorize_session_subtree(&params.session_id, METHOD_SESSION_DELETE)
                .await?;
        }
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let target_before_delete = self
            .store
            .load_session(&session_id)
            .await
            .map_err(map_session_store_error)?
            .ok_or_else(|| AgentApiError::not_found(format!("session not found: {session_id}")))?;
        let root = self.load_retention_root(&target_before_delete).await?;
        // The anchor goes with the session; capture what the view shows first.
        let access = self
            .access_summary(&ResourceRef::Session(session_id.as_str().to_owned()))
            .await?;
        let deleted = crate::session_deletion::delete_session_subtree(
            self.store.as_ref(),
            harness::storage::DeleteClosedSessions {
                session_id: session_id.clone(),
                cascade: params.cascade,
                due_at_or_before_ms: None,
            },
            crate::session_deletion::SessionDeletionCause::Manual,
            params.soft_delete,
            params.shared_only,
        )
        .await
        .map_err(map_session_store_error)?;
        Ok(SessionDeleteResponse {
            session: session_summary_view(deleted.target, &root, access),
            deleted_session_count: deleted.deleted_session_ids.len() as u64,
        })
    }

    async fn compact_context(
        &self,
        params: ContextCompactParams,
    ) -> Result<ContextCompactResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_CONTEXT_COMPACT,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let loaded = self.load_session_state(&session_id).await?;
        if loaded.state.lifecycle.status != CoreAgentStatus::Open {
            return Err(AgentApiError::rejected(format!(
                "session is not open: {session_id}"
            )));
        }
        let correlation_token = self
            .submit_core_command(&session_id, CoreAgentCommand::CompactContext)
            .await?;
        self.wait_for_context_compaction_accepted(
            &session_id,
            &loaded.state.context,
            &correlation_token,
        )
        .await?;
        let session = self.session_mutation_view_by_id(&session_id).await?;
        Ok(ContextCompactResponse { session })
    }

    async fn append_context(
        &self,
        params: ContextAppendParams,
    ) -> Result<ContextAppendResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_CONTEXT_APPEND,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        const MAX_CONTEXT_APPEND_ENTRIES: usize = 64;

        enum PreparedAppend {
            Ready {
                key: ContextEntryKey,
                input: ContextEntryInput,
            },
            Failed(ContextAppendResult),
        }

        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        if params.entries.is_empty() {
            return Err(AgentApiError::invalid_request(
                "session/context/append requires at least one entry",
            ));
        }
        if params.entries.len() > MAX_CONTEXT_APPEND_ENTRIES {
            return Err(AgentApiError::invalid_request(format!(
                "session/context/append accepts at most {MAX_CONTEXT_APPEND_ENTRIES} entries per call"
            )));
        }

        let mut prepared = Vec::with_capacity(params.entries.len());
        let mut seen_keys = BTreeSet::new();
        for entry in &params.entries {
            let key = parse_client_context_key(entry.key.clone())?;
            if !seen_keys.insert(key.clone()) {
                return Err(AgentApiError::invalid_request(format!(
                    "duplicate context key in append batch: {key}"
                )));
            }
            match context_entry_input_from_api(self.store.as_ref(), &entry.item).await {
                Ok(input) => prepared.push(PreparedAppend::Ready { key, input }),
                Err(error) if matches!(entry.item, InputItem::Media { .. }) => {
                    prepared.push(PreparedAppend::Failed(context_append_failed_result(
                        key.as_str().to_owned(),
                        input_admission_failure_from_api_error(error),
                    )));
                }
                Err(error) => return Err(error),
            }
        }

        let loaded = self.load_session_state(&session_id).await?;
        if loaded.state.lifecycle.status != CoreAgentStatus::Open {
            return Err(AgentApiError::rejected(format!(
                "session is not open: {session_id}"
            )));
        }
        let mut ordered = Vec::with_capacity(prepared.len());
        let mut pending = Vec::new();
        for prepared in prepared {
            match prepared {
                PreparedAppend::Failed(result) => ordered.push(PreparedAppend::Failed(result)),
                PreparedAppend::Ready { key, input } => {
                    if let Some(active) = harness::current_context_entry(&loaded.state, &key)
                        .filter(|active| active_context_entry_matches_input(active, &input))
                    {
                        ordered.push(PreparedAppend::Ready {
                            key,
                            input: active_entry_input(active),
                        });
                    } else {
                        ordered.push(PreparedAppend::Ready {
                            key: key.clone(),
                            input: input.clone(),
                        });
                        pending.push((key, input));
                    }
                }
            }
        }
        let (context_revision, outcomes) = if pending.is_empty() {
            (loaded.state.context.revision, BTreeMap::new())
        } else {
            let correlations = self
                .submit_correlated_context_commands(
                    &session_id,
                    pending
                        .iter()
                        .map(|(key, entry)| CoreAgentCommand::UpsertContext {
                            expected_revision: None,
                            key: key.clone(),
                            entry: entry.clone(),
                        })
                        .collect(),
                )
                .await?;
            self.wait_for_context_append_outcomes(&session_id, &pending, &correlations)
                .await?
        };
        let mut response_results = Vec::with_capacity(ordered.len());
        for item in ordered {
            match item {
                PreparedAppend::Failed(result) => response_results.push(result),
                PreparedAppend::Ready { key, input } => {
                    let result = match outcomes.get(&key) {
                        Some(ContextAppendWaitOutcome::Applied { entry }) => context_append_result(
                            key.as_str().to_owned(),
                            ContextAppendStatus::Applied,
                            entry,
                        ),
                        Some(ContextAppendWaitOutcome::Failed { failure }) => {
                            context_append_failed_result(
                                key.as_str().to_owned(),
                                input_admission_failure_from_workflow(failure),
                            )
                        }
                        None => context_append_result(
                            key.as_str().to_owned(),
                            ContextAppendStatus::Unchanged,
                            &input,
                        ),
                    };
                    response_results.push(result);
                }
            }
        }
        Ok(ContextAppendResponse {
            context_revision,
            results: response_results,
        })
    }

    async fn replace_context(
        &self,
        params: ContextReplaceParams,
    ) -> Result<ContextReplaceResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_CONTEXT_REPLACE,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        const MAX_CONTEXT_REPLACE_ENTRIES: usize = 64;

        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        if params.entries.is_empty() {
            return Err(AgentApiError::invalid_request(
                "session/context/replace requires at least one entry",
            ));
        }
        if params.entries.len() > MAX_CONTEXT_REPLACE_ENTRIES {
            return Err(AgentApiError::invalid_request(format!(
                "session/context/replace accepts at most {MAX_CONTEXT_REPLACE_ENTRIES} entries per call"
            )));
        }
        // Items convert like `session/context/append`: media problems fail
        // their entry, any other invalid item fails the request.
        let mut converted = Vec::with_capacity(params.entries.len());
        for entry in &params.entries {
            let entry_id = api_projection::parse_api_item_id(&entry.entry_id)?;
            if converted.iter().any(|(id, _, _)| *id == entry_id) {
                return Err(AgentApiError::invalid_request(format!(
                    "duplicate entry id in replace batch: {}",
                    entry.entry_id
                )));
            }
            if matches!(entry.item, InputItem::Catalog { .. }) {
                return Err(AgentApiError::invalid_request(
                    "session/context/replace items are text, textRef, or media",
                ));
            }
            let input = match context_entry_input_from_api(self.store.as_ref(), &entry.item).await {
                Ok(input) => Ok(input),
                Err(error) if matches!(entry.item, InputItem::Media { .. }) => {
                    Err(input_admission_failure_from_api_error(error))
                }
                Err(error) => return Err(error),
            };
            converted.push((entry_id, entry, input));
        }

        let loaded = self.load_session_state(&session_id).await?;
        if loaded.state.lifecycle.status != CoreAgentStatus::Open {
            return Err(AgentApiError::rejected(format!(
                "session is not open: {session_id}"
            )));
        }
        if loaded.state.runs.active.is_some() {
            return Err(AgentApiError::rejected(
                "context entries cannot be replaced while a run is active",
            ));
        }
        let mut outcomes = Vec::with_capacity(converted.len());
        let mut pending = BTreeMap::new();
        for (entry_id, entry, input) in converted {
            let outcome = match (
                input,
                loaded
                    .state
                    .context
                    .entries
                    .iter()
                    .find(|active| active.entry_id == entry_id),
            ) {
                (Err(failure), _) => (ContextReplaceStatus::Failed, Some(failure)),
                (Ok(_), None) => (ContextReplaceStatus::Absent, None),
                (Ok(input), Some(active)) => match replacement_input(active, input, &entry.item) {
                    Err(failure) => (ContextReplaceStatus::Failed, Some(failure)),
                    Ok(input) if input.content == active.content => {
                        (ContextReplaceStatus::Unchanged, None)
                    }
                    Ok(input) => {
                        pending.insert(entry_id, input);
                        (ContextReplaceStatus::Replaced, None)
                    }
                },
            };
            outcomes.push((entry_id, entry.entry_id.clone(), outcome));
        }

        let mut context_revision = loaded.state.context.revision;
        if !pending.is_empty() {
            let expected = pending
                .iter()
                .map(|(entry_id, input)| (*entry_id, input.content.clone()))
                .collect::<Vec<_>>();
            let correlation_token = self
                .submit_core_command(
                    &session_id,
                    CoreAgentCommand::ReplaceContextEntries {
                        expected_revision: Some(loaded.state.context.revision),
                        entries: pending.clone(),
                    },
                )
                .await?;
            let (revision, failure) = self
                .wait_for_context_entries_replaced(&session_id, &expected, &correlation_token)
                .await?;
            context_revision = revision;
            // The command is atomic: a refusal fails every entry it carried.
            if let Some(failure) = failure {
                let failure = input_admission_failure_from_workflow(&failure);
                for (entry_id, _, outcome) in &mut outcomes {
                    if pending.contains_key(entry_id) {
                        *outcome = (ContextReplaceStatus::Failed, Some(failure.clone()));
                    }
                }
            }
        }
        let results = outcomes
            .into_iter()
            .map(|(_, entry_id, (status, failure))| ContextReplaceResult {
                entry_id,
                status,
                failure,
            })
            .collect();
        Ok(ContextReplaceResponse {
            context_revision,
            results,
        })
    }

    async fn remove_context(
        &self,
        params: ContextRemoveParams,
    ) -> Result<ContextRemoveResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_CONTEXT_REMOVE,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        const MAX_CONTEXT_REMOVE_KEYS: usize = 64;

        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        if params.keys.is_empty() {
            return Err(AgentApiError::invalid_request(
                "session/context/remove requires at least one key",
            ));
        }
        if params.keys.len() > MAX_CONTEXT_REMOVE_KEYS {
            return Err(AgentApiError::invalid_request(format!(
                "session/context/remove accepts at most {MAX_CONTEXT_REMOVE_KEYS} keys per call"
            )));
        }
        let mut keys = Vec::with_capacity(params.keys.len());
        let mut seen_keys = BTreeSet::new();
        for key in params.keys {
            let key = parse_client_context_key(key)?;
            if !seen_keys.insert(key.clone()) {
                return Err(AgentApiError::invalid_request(format!(
                    "duplicate context key in remove batch: {key}"
                )));
            }
            keys.push(key);
        }

        let loaded = self.load_session_state(&session_id).await?;
        if loaded.state.lifecycle.status != CoreAgentStatus::Open {
            return Err(AgentApiError::rejected(format!(
                "session is not open: {session_id}"
            )));
        }
        let mut pending = Vec::new();
        let mut absent = BTreeSet::new();
        for key in &keys {
            let present = loaded
                .state
                .context
                .entries
                .iter()
                .any(|entry| entry.key.as_ref() == Some(key));
            if present {
                pending.push(key.clone());
            } else {
                absent.insert(key.clone());
            }
        }
        let (context_revision, outcomes) = if pending.is_empty() {
            (loaded.state.context.revision, BTreeMap::new())
        } else {
            let correlations = self
                .submit_correlated_context_commands(
                    &session_id,
                    pending
                        .iter()
                        .map(|key| CoreAgentCommand::RemoveContext {
                            expected_revision: None,
                            key: key.clone(),
                        })
                        .collect(),
                )
                .await?;
            self.wait_for_context_keys_removed(&session_id, &pending, &correlations)
                .await?
        };
        let results = keys
            .into_iter()
            .map(|key| {
                if absent.contains(&key) {
                    return ContextRemoveResult {
                        key: key.as_str().to_owned(),
                        status: ContextRemoveStatus::Absent,
                        failure: None,
                    };
                }
                match outcomes.get(&key) {
                    Some(Some(failure)) => ContextRemoveResult {
                        key: key.as_str().to_owned(),
                        status: ContextRemoveStatus::Failed,
                        failure: Some(input_admission_failure_from_workflow(failure)),
                    },
                    _ => ContextRemoveResult {
                        key: key.as_str().to_owned(),
                        status: ContextRemoveStatus::Removed,
                        failure: None,
                    },
                }
            })
            .collect();
        Ok(ContextRemoveResponse {
            context_revision,
            results,
        })
    }

    async fn start_run(&self, params: RunStartParams) -> Result<RunStartResponse, AgentApiError> {
        self.start_run_internal(params, None).await
    }

    async fn list_runs(&self, params: RunListParams) -> Result<RunListResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_RUNS_LIST,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let limit = match params.limit {
            Some(0) => return Err(AgentApiError::invalid_request("limit must be positive")),
            Some(limit) => (limit as usize).min(MAX_RUN_SUMMARY_LIMIT),
            None => DEFAULT_RUN_SUMMARY_LIMIT,
        };
        let cursor = params.cursor.as_deref().map(parse_api_run_id).transpose()?;
        let record = self.load_session_record(&session_id).await?;
        if record.engine == harness::storage::SessionEngine::External {
            return self.external_run_list(&record, cursor, limit).await;
        }
        let loaded = self.load_core_state(record).await?;
        let pruned = pruned_runs::pruned_runs_for_page(
            self.store.as_ref(),
            &session_id,
            &loaded.state.runs,
            cursor,
            limit,
        )
        .await?;
        let (runs, next_cursor, has_older_runs) = self
            .projector()
            .project_run_summaries(&loaded.state, &pruned, cursor, limit)
            .await?;
        tracing::debug!(
            session_id = %session_id,
            summary_page_size = runs.len(),
            preview_blob_reads_upper_bound = runs.len(),
            has_older_runs,
            "projected run summary page"
        );
        Ok(RunListResponse {
            runs,
            next_cursor,
            has_older_runs,
        })
    }

    async fn read_run(&self, params: RunReadParams) -> Result<RunReadResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_RUNS_READ,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let run_id = parse_api_run_id(&params.run_id)?;
        let record = self.load_session_record(&session_id).await?;
        if record.engine == harness::storage::SessionEngine::External {
            return Ok(RunReadResponse {
                run: self
                    .external_run(&record, run_id)
                    .await?
                    .detail(self.store.as_ref(), self.store.as_ref(), &record)
                    .await?,
            });
        }
        let loaded = self.load_core_state(record).await?;
        let run = self.project_loaded_run(&loaded, run_id).await?;
        tracing::debug!(
            session_id = %session_id,
            run_id = run_id.as_u64(),
            detail_entries = run.entries.len(),
            earlier_events_omitted = run.earlier_events_omitted,
            "projected run detail"
        );
        Ok(RunReadResponse { run })
    }

    async fn cancel_run(
        &self,
        params: RunCancelParams,
    ) -> Result<RunCancelResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_RUNS_CANCEL,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let requested_run_id = parse_api_run_id(&params.run_id)?;
        let record = self.load_session_record(&session_id).await?;
        if record.engine == harness::storage::SessionEngine::External {
            return self.cancel_external_run(&record, requested_run_id).await;
        }
        let loaded = self.load_core_state(record).await?;
        match loaded.state.runs.active.as_ref() {
            Some(active)
                if active.run_id == requested_run_id
                    && matches!(
                        active.status,
                        RunStatus::Running | RunStatus::Parked | RunStatus::Cancelling
                    ) => {}
            Some(active) if active.run_id == requested_run_id => {
                return Err(AgentApiError::rejected(format!(
                    "run is not cancellable: {}",
                    params.run_id
                )));
            }
            _ if loaded
                .state
                .runs
                .queued
                .iter()
                .any(|run| run.run_id == requested_run_id) => {}
            _ if loaded
                .state
                .runs
                .finished
                .iter()
                .any(|run| run.run_id == requested_run_id)
                || loaded.state.runs.is_pruned(requested_run_id) =>
            {
                return Err(AgentApiError::rejected(format!(
                    "run is already terminal: {}",
                    params.run_id
                )));
            }
            _ => {
                return Err(AgentApiError::not_found(format!(
                    "run not found: {}",
                    params.run_id
                )));
            }
        }
        let correlation_token = self
            .submit_core_command(
                &session_id,
                CoreAgentCommand::CancelRun {
                    run_id: requested_run_id,
                    requested_by: self.requested_by()?,
                },
            )
            .await?;
        let run = self
            .wait_for_cancelled_run(&session_id, requested_run_id, &correlation_token)
            .await?;
        Ok(RunCancelResponse { run })
    }

    async fn respond_interactions(
        &self,
        params: InteractionsRespondParams,
    ) -> Result<InteractionsRespondResponse, AgentApiError> {
        self.respond_interactions_in(params).await
    }

    /// Steer the active run. The steering is admitted against the
    /// live drive — between drive actions or while a model/tool activity is
    /// in flight — and materializes at the run's next turn boundary. A
    /// parked run accepts steering without waking.
    async fn steer_run(&self, params: RunSteerParams) -> Result<RunSteerResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_RUNS_STEER,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let requested_run_id = parse_api_run_id(&params.run_id)?;
        if params.items.is_empty() {
            return Err(AgentApiError::invalid_request(
                "session/runs/steer requires at least one input item",
            ));
        }
        let submission_id = match params.submission_id {
            Some(submission_id) => SubmissionId::try_new(submission_id).map_err(|error| {
                AgentApiError::invalid_request(format!("invalid submission id: {error}"))
            })?,
            None => self.allocate_submission_id(),
        };
        let record = self.load_session_record(&session_id).await?;
        if record.engine == harness::storage::SessionEngine::External {
            return self
                .steer_external_run(&record, requested_run_id, &params.items, submission_id)
                .await;
        }
        let loaded = self.load_core_state(record).await?;
        if loaded.state.lifecycle.status != CoreAgentStatus::Open {
            return Err(AgentApiError::rejected(format!(
                "session is not open: {session_id}"
            )));
        }
        match loaded.state.runs.active.as_ref() {
            Some(active)
                if active.run_id == requested_run_id
                    && matches!(active.status, RunStatus::Running | RunStatus::Parked) => {}
            Some(active) if active.run_id == requested_run_id => {
                return Err(AgentApiError::rejected(format!(
                    "run is not accepting steering: {}",
                    params.run_id
                )));
            }
            _ if loaded
                .state
                .runs
                .queued
                .iter()
                .any(|run| run.run_id == requested_run_id) =>
            {
                return Err(AgentApiError::rejected(format!(
                    "run is queued and cannot be steered yet: {}",
                    params.run_id
                )));
            }
            _ if loaded
                .state
                .runs
                .finished
                .iter()
                .any(|run| run.run_id == requested_run_id)
                || loaded.state.runs.is_pruned(requested_run_id) =>
            {
                return Err(AgentApiError::rejected(format!(
                    "run is already terminal: {}",
                    params.run_id
                )));
            }
            _ => {
                return Err(AgentApiError::not_found(format!(
                    "run not found: {}",
                    params.run_id
                )));
            }
        }
        let input = run_input_from_api(self.store.as_ref(), &params.items).await?;
        if let (Some(config), Some(active)) = (
            loaded.state.lifecycle.config.as_ref(),
            loaded.state.runs.active.as_ref(),
        ) {
            self.refuse_input_that_cannot_fit(config, &active.run_config, &input)
                .await?;
        }
        let signalled_after = loaded
            .record
            .head
            .as_ref()
            .map_or(harness::EventSeq::new(0), |head| head.seq);
        let correlation_token = self
            .submit_core_command(
                &session_id,
                CoreAgentCommand::RequestRunSteering {
                    run_id: requested_run_id,
                    submission_id: submission_id.clone(),
                    input: input.clone(),
                    requested_by: self.requested_by()?,
                },
            )
            .await?;
        let steering_id = self
            .wait_for_steering_accepted(
                &session_id,
                requested_run_id,
                &submission_id,
                &input,
                signalled_after,
                &correlation_token,
            )
            .await?;
        let run = self
            .project_run_summary_by_id(&session_id, requested_run_id)
            .await?;
        Ok(RunSteerResponse {
            steering_id: api_steering_id(steering_id),
            run,
        })
    }

    async fn list_skills(
        &self,
        params: SkillListParams,
    ) -> Result<SkillListResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_SKILLS_LIST,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let loaded = if self.may_control_session(&session_id).await? {
            self.load_session_state_with_current_skill_catalog(&session_id)
                .await?
        } else {
            self.load_session_state(&session_id).await?
        };
        Ok(self.project_skill_list(&loaded).await?)
    }

    async fn create_environment(
        &self,
        params: EnvironmentCreateParams,
    ) -> Result<EnvironmentCreateResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_CREATE, None)
            .await?;
        self.create_environment_record(params).await
    }

    async fn read_environment(
        &self,
        params: EnvironmentReadParams,
    ) -> Result<EnvironmentReadResponse, AgentApiError> {
        self.authorize_method(
            METHOD_ENVIRONMENTS_READ,
            Some(ResourceRef::Environment(params.environment_id.clone())),
        )
        .await?;
        self.environment_service()
            .read_environment_record(params)
            .await
    }

    async fn list_environment_agents(
        &self,
        params: EnvironmentAgentListParams,
    ) -> Result<EnvironmentAgentListResponse, AgentApiError> {
        self.authorize_method(
            METHOD_ENVIRONMENTS_AGENTS_LIST,
            Some(ResourceRef::Environment(params.environment_id.clone())),
        )
        .await?;
        let environment_id =
            environment_lifecycle::parse_registry_environment_id(params.environment_id)?;
        let (_, initialized) =
            crate::environments::resolver::EnvironmentResolver::from_pg_store(self.store.clone())
                .with_gateway(self.environment_gateway.clone())
                .live_handshake(&environment_id, now_ms()?)
                .await
                .map_err(environments::map_environment_resolve_error)?;
        Ok(environments::advertised_agents(
            initialized.capabilities.server,
        ))
    }

    async fn update_environment(
        &self,
        params: EnvironmentUpdateParams,
    ) -> Result<EnvironmentUpdateResponse, AgentApiError> {
        self.authorize_method(
            METHOD_ENVIRONMENTS_UPDATE,
            Some(ResourceRef::Environment(params.environment_id.clone())),
        )
        .await?;
        self.environment_service()
            .update_environment_record(params)
            .await
    }

    async fn list_environments(
        &self,
        params: EnvironmentListParams,
    ) -> Result<EnvironmentListResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_LIST, None)
            .await?;
        self.list_environment_records(params).await
    }

    async fn close_environment(
        &self,
        params: EnvironmentCloseParams,
    ) -> Result<EnvironmentCloseResponse, AgentApiError> {
        self.authorize_method(
            METHOD_ENVIRONMENTS_CLOSE,
            Some(ResourceRef::Environment(params.environment_id.clone())),
        )
        .await?;
        self.close_environment_record(params).await
    }

    async fn create_external_environment(
        &self,
        params: EnvironmentExternalCreateParams,
    ) -> Result<EnvironmentExternalCreateResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_EXTERNAL_CREATE, None)
            .await?;
        self.create_external_environment_record(params).await
    }

    async fn put_registered_environment(
        &self,
        params: EnvironmentRegisteredPutParams,
    ) -> Result<EnvironmentRegisteredPutResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_REGISTERED_PUT, None)
            .await?;
        self.environment_service()
            .put_registered_environment_record(params)
            .await
    }

    async fn release_registered_environment(
        &self,
        params: EnvironmentRegisteredReleaseParams,
    ) -> Result<EnvironmentRegisteredReleaseResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_REGISTERED_RELEASE, None)
            .await?;
        self.environment_service()
            .release_registered_environment_record(params)
            .await
    }

    async fn create_environment_registration_key(
        &self,
        params: EnvironmentRegistrationKeyCreateParams,
    ) -> Result<EnvironmentRegistrationKeyCreateResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_REGISTRATION_KEYS_CREATE, None)
            .await?;
        self.create_environment_registration_key_record(params)
            .await
    }

    async fn put_environment_registration_key(
        &self,
        params: EnvironmentRegistrationKeyPutParams,
    ) -> Result<EnvironmentRegistrationKeyPutResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_REGISTRATION_KEYS_PUT, None)
            .await?;
        self.environment_service()
            .put_environment_registration_key_record(params)
            .await
    }

    async fn read_environment_registration_key(
        &self,
        params: EnvironmentRegistrationKeyReadParams,
    ) -> Result<EnvironmentRegistrationKeyReadResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_REGISTRATION_KEYS_READ, None)
            .await?;
        self.read_environment_registration_key_record(params).await
    }

    async fn list_environment_registration_keys(
        &self,
        params: EnvironmentRegistrationKeyListParams,
    ) -> Result<EnvironmentRegistrationKeyListResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_REGISTRATION_KEYS_LIST, None)
            .await?;
        self.list_environment_registration_key_records(params).await
    }

    async fn update_environment_registration_key(
        &self,
        params: EnvironmentRegistrationKeyUpdateParams,
    ) -> Result<EnvironmentRegistrationKeyUpdateResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_REGISTRATION_KEYS_UPDATE, None)
            .await?;
        self.environment_service()
            .update_environment_registration_key_record(params)
            .await
    }

    async fn rotate_environment_registration_key(
        &self,
        params: EnvironmentRegistrationKeyRotateParams,
    ) -> Result<EnvironmentRegistrationKeyRotateResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_REGISTRATION_KEYS_ROTATE, None)
            .await?;
        self.environment_service()
            .rotate_environment_registration_key_record(params)
            .await
    }

    async fn revoke_environment_registration_key(
        &self,
        params: EnvironmentRegistrationKeyRevokeParams,
    ) -> Result<EnvironmentRegistrationKeyRevokeResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_REGISTRATION_KEYS_REVOKE, None)
            .await?;
        self.revoke_environment_registration_key_record(params)
            .await
    }

    async fn put_environment_ingress(
        &self,
        params: EnvironmentIngressPutParams,
    ) -> Result<EnvironmentIngressPutResponse, AgentApiError> {
        self.authorize_method(
            METHOD_ENVIRONMENTS_INGRESS_PUT,
            Some(ResourceRef::Environment(params.environment_id.clone())),
        )
        .await?;
        self.put_environment_ingress_record(params).await
    }

    async fn put_environment_power(
        &self,
        params: EnvironmentPowerPutParams,
    ) -> Result<EnvironmentPowerPutResponse, AgentApiError> {
        self.authorize_method(
            METHOD_ENVIRONMENTS_POWER_PUT,
            Some(ResourceRef::Environment(params.environment_id.clone())),
        )
        .await?;
        self.put_environment_power_record(params).await
    }

    async fn activate_session_environment(
        &self,
        params: SessionEnvironmentActivateParams,
    ) -> Result<SessionEnvironmentActivateResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_ENVIRONMENTS_ACTIVATE,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let environment_id = parse_registry_environment_id(params.environment_id)?;
        let loaded = self.load_session_state(&session_id).await?;
        self.require_open_idle_session(&session_id, &loaded, "environment activation")?;
        self.selectable_environment_for_session(&loaded.state, &environment_id)
            .await?;

        if loaded.state.environment.active_environment_id.as_ref() != Some(&environment_id) {
            let correlation_token = self
                .submit_core_command(
                    &session_id,
                    activate_environment_command(environment_id.clone()),
                )
                .await?;
            self.wait_for_active_environment(
                &session_id,
                Some(&environment_id),
                &correlation_token,
            )
            .await?;
        }
        Ok(SessionEnvironmentActivateResponse {
            session: self.project_session_by_id(&session_id).await?,
        })
    }

    async fn deactivate_session_environment(
        &self,
        params: SessionEnvironmentDeactivateParams,
    ) -> Result<SessionEnvironmentDeactivateResponse, AgentApiError> {
        self.authorize_method(
            METHOD_SESSION_ENVIRONMENTS_DEACTIVATE,
            Some(ResourceRef::Session(params.session_id.clone())),
        )
        .await?;
        let session_id = SessionId::try_new(params.session_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let loaded = self.load_session_state(&session_id).await?;
        self.require_open_idle_session(&session_id, &loaded, "environment deactivation")?;

        if loaded.state.environment.active_environment_id.is_some() {
            let correlation_token = self
                .submit_core_command(&session_id, deactivate_environment_command())
                .await?;
            self.wait_for_active_environment(&session_id, None, &correlation_token)
                .await?;
        }
        Ok(SessionEnvironmentDeactivateResponse {
            session: self.project_session_by_id(&session_id).await?,
        })
    }

    async fn bind_environment_credential(
        &self,
        params: EnvironmentCredentialBindParams,
    ) -> Result<EnvironmentCredentialBindResponse, AgentApiError> {
        self.authorize_method(
            METHOD_ENVIRONMENTS_CREDENTIALS_BIND,
            Some(ResourceRef::Environment(params.environment_id.clone())),
        )
        .await?;
        self.bind_environment_credential_record(params).await
    }

    async fn list_environment_credentials(
        &self,
        params: EnvironmentCredentialListParams,
    ) -> Result<EnvironmentCredentialListResponse, AgentApiError> {
        self.authorize_method(
            METHOD_ENVIRONMENTS_CREDENTIALS_LIST,
            Some(ResourceRef::Environment(params.environment_id.clone())),
        )
        .await?;
        self.list_environment_credential_records(params).await
    }

    async fn unbind_environment_credential(
        &self,
        params: EnvironmentCredentialUnbindParams,
    ) -> Result<EnvironmentCredentialUnbindResponse, AgentApiError> {
        self.authorize_method(
            METHOD_ENVIRONMENTS_CREDENTIALS_UNBIND,
            Some(ResourceRef::Environment(params.environment_id.clone())),
        )
        .await?;
        self.unbind_environment_credential_record(params).await
    }

    async fn create_environment_jobs(
        &self,
        params: EnvironmentJobCreateParams,
    ) -> Result<EnvironmentJobCreateResponse, AgentApiError> {
        self.authorize_method(
            METHOD_ENVIRONMENTS_JOBS_CREATE,
            Some(ResourceRef::Environment(params.environment_id.clone())),
        )
        .await?;
        self.create_environment_job_records(params).await
    }

    async fn read_environment_jobs(
        &self,
        params: EnvironmentJobReadParams,
    ) -> Result<EnvironmentJobReadResponse, AgentApiError> {
        for environment in job_environments(METHOD_ENVIRONMENTS_JOBS_READ, &params.jobs)? {
            self.authorize_method(METHOD_ENVIRONMENTS_JOBS_READ, Some(environment))
                .await?;
        }
        self.read_environment_job_records(params).await
    }

    async fn cancel_environment_jobs(
        &self,
        params: EnvironmentJobCancelParams,
    ) -> Result<EnvironmentJobCancelResponse, AgentApiError> {
        for environment in job_environments(METHOD_ENVIRONMENTS_JOBS_CANCEL, &params.jobs)? {
            self.authorize_method(METHOD_ENVIRONMENTS_JOBS_CANCEL, Some(environment))
                .await?;
        }
        self.cancel_environment_job_records(params).await
    }

    async fn list_available_environment_providers(
        &self,
        params: AvailableEnvironmentProviderListParams,
    ) -> Result<AvailableEnvironmentProviderListResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_PROVIDERS_LIST, None)
            .await?;
        self.list_available_environment_provider_records(params)
            .await
    }

    async fn read_available_environment_provider(
        &self,
        params: AvailableEnvironmentProviderReadParams,
    ) -> Result<AvailableEnvironmentProviderReadResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_PROVIDERS_READ, None)
            .await?;
        self.read_available_environment_provider_record(params)
            .await
    }

    async fn list_environment_templates(
        &self,
        params: EnvironmentTemplateListParams,
    ) -> Result<EnvironmentTemplateListResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_TEMPLATES_LIST, None)
            .await?;
        self.list_environment_template_records(params).await
    }

    async fn read_environment_template(
        &self,
        params: EnvironmentTemplateReadParams,
    ) -> Result<EnvironmentTemplateReadResponse, AgentApiError> {
        self.authorize_method(METHOD_ENVIRONMENTS_TEMPLATES_READ, None)
            .await?;
        self.read_environment_template_record(params).await
    }

    async fn put_blobs(&self, params: BlobPutParams) -> Result<BlobPutResponse, AgentApiError> {
        self.authorize_method(METHOD_BLOBS_PUT, None).await?;
        put_blobs(self.store.as_ref(), params).await
    }

    async fn has_blobs(&self, params: BlobHasParams) -> Result<BlobHasResponse, AgentApiError> {
        self.authorize_method(METHOD_BLOBS_HAS, None).await?;
        has_blobs(self.store.as_ref(), params).await
    }

    async fn compose_blob(
        &self,
        params: BlobComposeParams,
    ) -> Result<BlobPutResult, AgentApiError> {
        self.authorize_method(api::METHOD_BLOBS_COMPOSE, None)
            .await?;
        compose_blob(self.store.as_ref(), params).await
    }

    async fn commit_vfs_snapshot(
        &self,
        params: VfsSnapshotCommitParams,
    ) -> Result<VfsSnapshotCommitResponse, AgentApiError> {
        self.authorize_method(METHOD_VFS_SNAPSHOTS_COMMIT, None)
            .await?;
        let response =
            commit_vfs_snapshot(self.store.as_ref(), Some(self.store.as_ref()), params).await?;
        let snapshot_ref = parse_blob_ref(&response.snapshot_ref)?;
        self.record_vfs_snapshot(
            snapshot_ref,
            VfsSnapshotSource::new("api_commit").with_subject("vfs/snapshots/commit"),
            None,
        )
        .await?;
        Ok(response)
    }

    async fn read_vfs_snapshot(
        &self,
        params: VfsSnapshotReadParams,
    ) -> Result<VfsSnapshotReadResponse, AgentApiError> {
        self.authorize_method(METHOD_VFS_SNAPSHOTS_READ, None)
            .await?;
        read_vfs_snapshot(self.store.as_ref(), params).await
    }

    async fn create_vfs_workspace(
        &self,
        params: VfsWorkspaceCreateParams,
    ) -> Result<VfsWorkspaceCreateResponse, AgentApiError> {
        self.authorize_method(METHOD_VFS_WORKSPACES_CREATE, None)
            .await?;
        let workspace = self.create_vfs_workspace_record(params).await?;
        Ok(VfsWorkspaceCreateResponse {
            workspace: vfs_workspace_view(workspace),
        })
    }

    async fn read_vfs_workspace(
        &self,
        params: VfsWorkspaceReadParams,
    ) -> Result<VfsWorkspaceReadResponse, AgentApiError> {
        self.authorize_method(
            METHOD_VFS_WORKSPACES_READ,
            Some(ResourceRef::Workspace(params.workspace_id.clone())),
        )
        .await?;
        let workspace = self.read_vfs_workspace_record(params).await?;
        Ok(VfsWorkspaceReadResponse {
            workspace: vfs_workspace_view(workspace),
        })
    }

    async fn list_vfs_workspaces(
        &self,
        _params: VfsWorkspaceListParams,
    ) -> Result<VfsWorkspaceListResponse, AgentApiError> {
        self.authorize_method(METHOD_VFS_WORKSPACES_LIST, None)
            .await?;
        let workspaces = self.list_vfs_workspace_records().await?;
        Ok(VfsWorkspaceListResponse {
            workspaces: workspaces.into_iter().map(vfs_workspace_view).collect(),
        })
    }

    async fn update_vfs_workspace(
        &self,
        params: VfsWorkspaceUpdateParams,
    ) -> Result<VfsWorkspaceUpdateResponse, AgentApiError> {
        self.authorize_method(
            METHOD_VFS_WORKSPACES_UPDATE,
            Some(ResourceRef::Workspace(params.workspace_id.clone())),
        )
        .await?;
        let workspace = self.update_vfs_workspace_record(params).await?;
        Ok(VfsWorkspaceUpdateResponse {
            workspace: vfs_workspace_view(workspace),
        })
    }

    async fn delete_vfs_workspace(
        &self,
        params: VfsWorkspaceDeleteParams,
    ) -> Result<VfsWorkspaceDeleteResponse, AgentApiError> {
        self.authorize_method(
            METHOD_VFS_WORKSPACES_DELETE,
            Some(ResourceRef::Workspace(params.workspace_id.clone())),
        )
        .await?;
        let workspace = self.delete_vfs_workspace_record(params).await?;
        Ok(VfsWorkspaceDeleteResponse {
            workspace: vfs_workspace_view(workspace),
        })
    }

    async fn put_mcp_server(
        &self,
        params: McpServerPutParams,
    ) -> Result<McpServerPutResponse, AgentApiError> {
        let (mut record, vaults) = put_mcp_server_record(params.server, now_ms()?)?;
        self.authorize_method(
            METHOD_MCP_SERVERS_PUT,
            Some(ResourceRef::McpServer(record.server_id.as_str().to_owned())),
        )
        .await?;
        // Every reference is stored with the vault it points into, found
        // through the universe's list unless the writer named one.
        let credential = match record.credential_id.clone() {
            Some(credential_id) => {
                let vault_id = self
                    .reference_vault(
                        vaults.credential.as_deref(),
                        CredentialReference::Credential(&credential_id),
                    )
                    .await?;
                record.credential_vault_id = Some(vault_id);
                Some(
                    self.vaults
                        .vault(vault_id)
                        .credentials()
                        .read_credential(&credential_id)
                        .await
                        .map_err(map_credential_error)?,
                )
            }
            None => None,
        };
        mcp_api::validate_mcp_server_credential(&record, credential.as_ref())?;
        for (name, value) in record.headers.iter_mut() {
            if let credentials::RequestHeaderValue::Credential {
                credential_id,
                vault_id,
            } = value
            {
                *vault_id = Some(
                    self.reference_vault(
                        vaults.headers.get(name).map(String::as_str),
                        CredentialReference::Credential(credential_id),
                    )
                    .await?,
                );
            }
        }
        self.validate_header_credentials(
            &mcp::MCP_SERVER_HEADER_POLICY,
            &record.server_url,
            &record.headers,
        )
        .await?;
        let server = self
            .store
            .put_server(record, params.expected_revision)
            .await
            .map_err(map_mcp_error)?;
        Ok(McpServerPutResponse {
            server: mcp_server_view(server),
        })
    }

    async fn discover_mcp_server_tools(
        &self,
        params: McpServerToolsDiscoverParams,
    ) -> Result<McpServerToolsDiscoverResponse, AgentApiError> {
        self.authorize_method(
            METHOD_MCP_SERVERS_TOOLS_DISCOVER,
            Some(ResourceRef::McpServer(params.server_id.clone())),
        )
        .await?;
        let server_id = parse_mcp_server_id(params.server_id)?;
        let record = self
            .store
            .read_server(&server_id)
            .await
            .map_err(map_mcp_error)?;
        if record.status == mcp::McpServerStatus::Disabled {
            return Err(AgentApiError::rejected(format!(
                "MCP server is disabled: {server_id}"
            )));
        }
        if record.status == mcp::McpServerStatus::NeedsAuthConfig
            || (record.credential_id.is_none()
                && matches!(
                    record.auth_policy,
                    mcp::McpServerAuthPolicy::RequiredBearer
                        | mcp::McpServerAuthPolicy::RequiredOAuth { .. }
                ))
        {
            return Ok(mcp_api::mcp_tool_discovery_failure(
                mcp::McpToolDiscoveryFailure::new(
                    mcp::McpToolDiscoveryFailureKind::CredentialAbsent,
                    "This MCP server needs a credential before its tools can be discovered",
                ),
            ));
        }

        let _discovery_permit = self
            .mcp_discovery_gate
            .try_start(server_id.as_str())
            .map_err(AgentApiError::rejected)?;
        let discovery_started = Instant::now();

        let bearer = match (&record.credential_id, record.credential_vault_id) {
            (Some(credential_id), Some(vault_id)) => match self
                .vaults
                .vault(vault_id)
                .broker()
                .bearer_token(
                    credential_id,
                    &TokenAudience::McpResource(record.server_url.clone()),
                )
                .await
            {
                Ok(token) => Some(token),
                Err(credentials::CredentialBrokerError::AudienceMismatch { .. }) => {
                    return Ok(mcp_api::mcp_tool_discovery_failure(
                        mcp::McpToolDiscoveryFailure::new(
                            mcp::McpToolDiscoveryFailureKind::CredentialAudienceMismatch,
                            "The configured credential does not cover this MCP server",
                        ),
                    ));
                }
                Err(credentials::CredentialBrokerError::Store { message }) => {
                    return Err(AgentApiError::internal(message));
                }
                Err(error @ credentials::CredentialBrokerError::ValueNotSet { .. }) => {
                    return Ok(mcp_api::mcp_tool_discovery_failure(
                        mcp::McpToolDiscoveryFailure::new(
                            mcp::McpToolDiscoveryFailureKind::CredentialAbsent,
                            error.to_string(),
                        ),
                    ));
                }
                Err(_) => {
                    return Ok(mcp_api::mcp_tool_discovery_failure(
                        mcp::McpToolDiscoveryFailure::new(
                            mcp::McpToolDiscoveryFailureKind::CredentialNeedsReauth,
                            "The configured credential must be reconnected",
                        ),
                    ));
                }
            },
            (Some(credential_id), None) => {
                return Err(AgentApiError::internal(format!(
                    "MCP server {server_id} names credential {credential_id} without its vault"
                )));
            }
            (None, _) => None,
        };
        let header_secrets =
            crate::worker::BrokerSecretResolver::new(self.vaults.clone(), self.store.clone());
        let headers =
            match mcp_discovery::resolve_mcp_request_headers(&header_secrets, &record).await {
                Ok(headers) => headers,
                Err(error) => {
                    tracing::info!(
                        server_id = %server_id,
                        outcome = "credential_unresolved",
                        "MCP header credential could not be resolved"
                    );
                    return Ok(mcp_api::mcp_tool_discovery_failure(
                        mcp::McpToolDiscoveryFailure::new(
                            mcp::McpToolDiscoveryFailureKind::CredentialNeedsReauth,
                            format!("A custom header credential could not be resolved: {error}"),
                        ),
                    ));
                }
            };
        let request_auth = mcp_discovery::McpRequestAuth { bearer, headers };
        let response = match self
            .mcp_tool_discoverer
            .discover_tools(
                &record.server_url,
                &request_auth,
                self.mcp_private_networks
                    .access(&record.server_url, record.allow_private_network),
                mcp::McpToolDiscoveryLimits::default(),
            )
            .await
        {
            Ok(inventory) => {
                tracing::info!(
                    server_id = %server_id,
                    outcome = "success",
                    tool_count = inventory.tools.len(),
                    duration_ms = discovery_started.elapsed().as_millis(),
                    "completed live MCP tool discovery"
                );
                mcp_api::mcp_tool_discovery_success(inventory.tools)
            }
            Err(failure) => {
                tracing::info!(
                    server_id = %server_id,
                    outcome = ?failure.kind,
                    tool_count = 0,
                    duration_ms = discovery_started.elapsed().as_millis(),
                    "completed live MCP tool discovery"
                );
                mcp_api::mcp_tool_discovery_failure(failure)
            }
        };
        Ok(response)
    }

    async fn list_mcp_servers(
        &self,
        params: McpServerListParams,
    ) -> Result<McpServerListResponse, AgentApiError> {
        self.authorize_method(METHOD_MCP_SERVERS_LIST, None).await?;
        let servers = self
            .store
            .list_servers(mcp::ListMcpServers {
                status: params.status.map(mcp_api::registry_status_for_filter),
            })
            .await
            .map_err(map_mcp_error)?
            .into_iter()
            .map(mcp_server_view)
            .collect();
        Ok(McpServerListResponse { servers })
    }

    async fn read_mcp_server(
        &self,
        params: McpServerReadParams,
    ) -> Result<McpServerReadResponse, AgentApiError> {
        self.authorize_method(
            METHOD_MCP_SERVERS_READ,
            Some(ResourceRef::McpServer(params.server_id.clone())),
        )
        .await?;
        let server_id = parse_mcp_server_id(params.server_id)?;
        let server = self
            .store
            .read_server(&server_id)
            .await
            .map_err(map_mcp_error)?;
        Ok(McpServerReadResponse {
            server: mcp_server_view(server),
        })
    }

    async fn delete_mcp_server(
        &self,
        params: McpServerDeleteParams,
    ) -> Result<McpServerDeleteResponse, AgentApiError> {
        let resource = ResourceRef::McpServer(params.server_id.clone());
        self.authorize_method(METHOD_MCP_SERVERS_DELETE, Some(resource.clone()))
            .await?;
        let server_id = parse_mcp_server_id(params.server_id)?;
        let server = self
            .store
            .delete_server(&server_id)
            .await
            .map_err(map_mcp_error)?;
        // The sign-in made for the server belongs to the server: it would be
        // unreachable for everyone once the server is gone, so it is revoked
        // and its renewal settings go with it. A pasted token it used is
        // shared by nature and stays. That sign-in lives in the universe's
        // own vault; a credential the server took from a shared vault belongs
        // to that vault and is never revoked here.
        if let Some(credential_id) = own_vault_mcp_credential(&server, self.credential_vault_id())
            && let Ok(credential) = self.store.read_credential(credential_id).await
            && credential.provider_kind == credentials::CredentialProviderKind::McpOAuth
        {
            let _ = self
                .store
                .update_credential_status(
                    credential_id,
                    credentials::CredentialStatus::Revoked,
                    now_ms()?,
                )
                .await;
            // Only renewal settings that belong to this credential (keyed by
            // its id) or to this server alone (`mcp:<serverId>`) are removed;
            // a row other credentials may share stays, or their refresh breaks.
            if let Some(client_id) = &credential.oauth_client
                && (client_id.as_str() == credential.credential_id.as_str()
                    || client_id.as_str() == format!("mcp:{}", server.server_id))
                && let Ok(client) = self.store.delete_oauth_client(client_id).await
                && let Some(secret_id) = &client.client_secret
            {
                let _ = self.store.delete_secret(secret_id).await;
            }
        }
        Ok(McpServerDeleteResponse {
            server: mcp_server_view(server),
        })
    }

    async fn list_universe_vaults(
        &self,
        _params: api::UniverseVaultListParams,
    ) -> Result<api::UniverseVaultListResponse, AgentApiError> {
        self.authorize_method(api::METHOD_VAULTS_LIST, None).await?;
        self.universe_vault_list().await
    }

    async fn lease_credential(
        &self,
        params: CredentialLeaseParams,
    ) -> Result<CredentialLeaseResponse, AgentApiError> {
        self.authorize_method(METHOD_CREDENTIALS_LEASE, None)
            .await?;
        self.lease_credential_token(params).await
    }
}

/// The bodies of the vault methods on the vault this API's store is bound
/// to: a universe's own vault, or a shared vault. Callers authorize first;
/// nothing here does.
impl GatewayAgentApi {
    /// The vault's credentials.
    pub(crate) async fn list_credential_records(
        &self,
        params: CredentialListParams,
    ) -> Result<CredentialListResponse, AgentApiError> {
        let filter = credentials::ListCredentials {
            status: params.status.map(registry_credential_status_for_filter),
        };
        let credentials = self
            .store
            .list_credentials(filter)
            .await
            .map_err(map_credential_error)?
            .into_iter()
            .map(|record| credential_view(record, self.credential_vault_id()))
            .collect();
        Ok(CredentialListResponse { credentials })
    }

    pub(crate) async fn read_credential_record(
        &self,
        params: CredentialReadParams,
    ) -> Result<CredentialReadResponse, AgentApiError> {
        let credential_id = parse_credential_id(params.credential_id)?;
        let record = self
            .store
            .read_credential(&credential_id)
            .await
            .map_err(map_credential_error)?;
        Ok(CredentialReadResponse {
            credential: credential_view(record, self.credential_vault_id()),
        })
    }

    pub(crate) async fn put_credential_record(
        &self,
        params: CredentialPutParams,
    ) -> Result<CredentialPutResponse, AgentApiError> {
        let dry_run = params.dry_run;
        let now = now_ms()?;
        // The declaration is validated exactly as an import is, so the rules
        // cannot drift; nothing is written until it is known to be valid.
        let draft = credential_put_draft(params, now)?;
        credentials_api::declare_token_credential(
            self.store.as_ref(),
            self.store.as_ref(),
            draft,
            dry_run,
            now,
            self.credential_vault_id(),
            self.addresses_shared_vault(),
        )
        .await
    }

    pub(crate) async fn revoke_credential_record(
        &self,
        params: CredentialRevokeParams,
    ) -> Result<CredentialRevokeResponse, AgentApiError> {
        let credential_id = parse_credential_id(params.credential_id)?;
        let record = self
            .store
            .update_credential_status(
                &credential_id,
                credentials::CredentialStatus::Revoked,
                now_ms()?,
            )
            .await
            .map_err(map_credential_error)?;
        Ok(CredentialRevokeResponse {
            credential: credential_view(record, self.credential_vault_id()),
        })
    }

    pub(crate) async fn put_credential_provider_record(
        &self,
        params: CredentialProviderPutParams,
    ) -> Result<CredentialProviderPutResponse, AgentApiError> {
        let dry_run = params.dry_run;
        let (draft, clear_secret) = credential_provider_put_draft(params, now_ms()?)?;
        credentials_api::refuse_model_oauth_in_shared_vault(
            self.addresses_shared_vault(),
            &draft.provider.config,
        )?;
        // A model_oauth binding must point at a real, active credential.
        self.validate_model_oauth_credential(&draft.provider.config)
            .await?;
        self.validate_model_endpoint_header_credentials(&draft.provider.config)
            .await?;
        let response = declare_credential_provider(
            self.store.as_ref(),
            self.store.as_ref(),
            draft,
            clear_secret,
            dry_run,
            self.provider_vault(),
        )
        .await?;
        if !dry_run {
            self.model_discovery.invalidate_credential_provider(
                self.credential_vault_id(),
                &response.provider.provider_id,
            );
        }
        Ok(response)
    }

    /// The vault's providers.
    pub(crate) async fn list_credential_provider_records(
        &self,
        _params: CredentialProviderListParams,
    ) -> Result<CredentialProviderListResponse, AgentApiError> {
        let providers = self
            .store
            .list_credential_providers()
            .await
            .map_err(map_credential_error)?
            .into_iter()
            .map(|record| credential_provider_view(record, self.credential_vault_id()))
            .collect();
        Ok(CredentialProviderListResponse { providers })
    }

    pub(crate) async fn read_credential_provider_record(
        &self,
        params: CredentialProviderReadParams,
    ) -> Result<CredentialProviderReadResponse, AgentApiError> {
        let provider_id = parse_credential_provider_id(params.provider_id)?;
        let record = self
            .store
            .read_credential_provider(&provider_id)
            .await
            .map_err(map_credential_error)?;
        Ok(CredentialProviderReadResponse {
            provider: credential_provider_view(record, self.credential_vault_id()),
        })
    }

    pub(crate) async fn delete_credential_provider_record(
        &self,
        params: CredentialProviderDeleteParams,
    ) -> Result<CredentialProviderDeleteResponse, AgentApiError> {
        let provider_id = parse_credential_provider_id(params.provider_id)?;
        // The provider row must go first: its foreign key prevents deleting
        // the credential secret while the provider references it.
        let record = self
            .store
            .delete_credential_provider(&provider_id)
            .await
            .map_err(map_credential_error)?;
        self.model_discovery.invalidate_credential_provider(
            self.credential_vault_id(),
            record.provider_id.as_str(),
        );
        if let Some(secret_id) = &record.credential_secret {
            let _ = self.store.delete_secret(secret_id).await;
        }
        Ok(CredentialProviderDeleteResponse {
            provider: credential_provider_view(record, self.credential_vault_id()),
        })
    }

    pub(crate) async fn list_github_installation_records(
        &self,
        params: ProviderInstallationListParams,
    ) -> Result<ProviderInstallationListResponse, AgentApiError> {
        let (provider, app_jwt) = self.github_provider_jwt(params.provider_id).await?;
        let credentials::CredentialProviderConfig::GitHubApp(config) = &provider.config else {
            return Err(AgentApiError::rejected(format!(
                "credential provider {} is not a github_app provider",
                provider.provider_id
            )));
        };
        let installations = self
            .github_api
            .list_installations(&config.api_base_url, &app_jwt)
            .await
            .map_err(map_github_app_error)?;
        Ok(ProviderInstallationListResponse {
            installations: installations.iter().map(github_installation_view).collect(),
        })
    }

    pub(crate) async fn connect_provider_installation_record(
        &self,
        params: ProviderInstallationConnectParams,
    ) -> Result<ProviderInstallationConnectResponse, AgentApiError> {
        let (provider, app_jwt) = self.github_provider_jwt(params.provider_id).await?;
        let credentials::CredentialProviderConfig::GitHubApp(config) = &provider.config else {
            return Err(AgentApiError::rejected(format!(
                "credential provider {} is not a github_app provider",
                provider.provider_id
            )));
        };
        // Verify the installation exists live before recording the credential;
        // this also captures its account/permission metadata.
        let installations = self
            .github_api
            .list_installations(&config.api_base_url, &app_jwt)
            .await
            .map_err(map_github_app_error)?;
        let installation = select_github_installation(
            &installations,
            provider.provider_id.as_str(),
            params.installation_id,
            params.account.as_deref(),
        )?;
        let draft = github_installation_credential_draft(
            &provider,
            installation,
            params.credential_id,
            params.display_name,
            registry_credential_exposure(params.exposure),
            now_ms()?,
        )?;
        let record = self
            .store
            .create_credential(draft)
            .await
            .map_err(map_credential_error)?;
        Ok(ProviderInstallationConnectResponse {
            credential: credential_view(record, self.credential_vault_id()),
        })
    }

    /// How a provider created here without a `bindable` setting is stored:
    /// bindable in a universe's own vault, not in a shared one.
    fn provider_vault(&self) -> credentials_api::ProviderVault {
        credentials_api::ProviderVault {
            vault_id: self.credential_vault_id(),
            bindable_default: if self.addresses_shared_vault() {
                false
            } else {
                credentials::OWN_VAULT_PROVIDER_BINDABLE_DEFAULT
            },
        }
    }

    /// A model_oauth binding must name an active credential of the provider's
    /// vault.
    async fn validate_model_oauth_credential(
        &self,
        config: &credentials::CredentialProviderConfig,
    ) -> Result<(), AgentApiError> {
        let credentials::CredentialProviderConfig::ModelOAuth(config) = config else {
            return Ok(());
        };
        let credential = self
            .store
            .read_credential(&config.credential_id)
            .await
            .map_err(map_credential_error)?;
        if credential.status != credentials::CredentialStatus::Active {
            return Err(AgentApiError::rejected(format!(
                "credential {} is not active: {:?}",
                credential.credential_id, credential.status
            )));
        }
        Ok(())
    }

    /// The vault a reference written into this universe points into; see
    /// [`resolve_reference_vault`].
    pub(crate) async fn reference_vault(
        &self,
        vault: Option<&str>,
        reference: CredentialReference<'_>,
    ) -> Result<uuid::Uuid, AgentApiError> {
        resolve_reference_vault(self.vaults.as_ref(), self.universe_id(), vault, reference)
            .await
            .map_err(credentials_api::map_reference_vault_error)
    }
}

impl GatewayAgentApi {
    pub fn public_base_url(&self) -> &str {
        &self.public_base_url
    }

    /// Every credential a configured header names must be one a header may
    /// carry to `target_url`; checked before the owner's row is written. A
    /// header that names no vault uses the vault of this API's credentials:
    /// a model endpoint's header always does.
    async fn validate_header_credentials(
        &self,
        policy: &credentials::RequestHeaderPolicy,
        target_url: &str,
        headers: &credentials::RequestHeaders,
    ) -> Result<(), AgentApiError> {
        for (header, value) in headers {
            if let Some(credential_id) = value.credential_id() {
                let vault_id = value
                    .vault_id()
                    .unwrap_or_else(|| self.credential_vault_id());
                let credential = self
                    .vaults
                    .vault(vault_id)
                    .credentials()
                    .read_credential(credential_id)
                    .await
                    .map_err(map_credential_error)?;
                validate_header_credential(policy, header, target_url, &credential)?;
            }
        }
        Ok(())
    }

    async fn validate_model_endpoint_header_credentials(
        &self,
        config: &credentials::CredentialProviderConfig,
    ) -> Result<(), AgentApiError> {
        let Some(endpoint) = config.model_endpoint() else {
            return Ok(());
        };
        self.validate_header_credentials(
            &credentials::MODEL_ENDPOINT_HEADER_POLICY,
            &endpoint.base_url,
            &endpoint.headers,
        )
        .await
    }

    /// Load a GitHub App provider and sign its app JWT for control-plane
    /// calls (installation listing/verification). The JWT and the key only
    /// exist in memory inside [`credentials::SecretValue`] wrappers.
    async fn github_provider_jwt(
        &self,
        provider_id: String,
    ) -> Result<
        (
            credentials::CredentialProviderRecord,
            credentials::SecretValue,
        ),
        AgentApiError,
    > {
        let provider_id = parse_credential_provider_id(provider_id)?;
        let provider = self
            .store
            .read_credential_provider(&provider_id)
            .await
            .map_err(map_credential_error)?;
        let credentials::CredentialProviderConfig::GitHubApp(config) = &provider.config else {
            return Err(AgentApiError::rejected(format!(
                "credential provider {provider_id} is not a github_app provider"
            )));
        };
        let Some(credential_secret) = &provider.credential_secret else {
            return Err(AgentApiError::rejected(format!(
                "credential provider {provider_id} has no private key credential"
            )));
        };
        let (_, private_key) = self
            .store
            .read_secret(credential_secret)
            .await
            .map_err(map_credential_error)?;
        let app_jwt = credentials::sign_github_app_jwt(&config.app_id, &private_key, now_ms()?)
            .map_err(map_github_app_error)?;
        Ok((provider, app_jwt))
    }
}

/// Server-side id allocation for registered environments admitted on the
/// gateway's connect route.
pub(crate) fn allocate_environment_id_public() -> ::environments::EnvironmentId {
    environment_lifecycle::allocate_environment_id()
}

#[cfg(test)]
mod tests;

impl GatewayAgentApi {
    pub(crate) fn environment_service(&self) -> crate::environments::EnvironmentService {
        crate::environments::EnvironmentService {
            store: self.store.clone(),
            vaults: self.vaults.clone(),
            provider_controller_connector: self.provider_controller_connector.clone(),
            signals: self.environment_signals.clone(),
        }
    }

    /// The process's environment signals.
    pub fn environment_signals(&self) -> &Arc<crate::environments::signals::EnvironmentSignals> {
        &self.environment_signals
    }
    pub(super) async fn put_environment_ingress_record(
        &self,
        params: EnvironmentIngressPutParams,
    ) -> Result<EnvironmentIngressPutResponse, AgentApiError> {
        self.environment_service()
            .put_environment_ingress_record(params)
            .await
    }

    pub(super) async fn create_external_environment_record(
        &self,
        params: EnvironmentExternalCreateParams,
    ) -> Result<EnvironmentExternalCreateResponse, AgentApiError> {
        self.environment_gateway.require_external_environments()?;
        self.environment_service()
            .create_external_environment_record(params)
            .await
    }

    pub(super) async fn create_environment_record(
        &self,
        params: EnvironmentCreateParams,
    ) -> Result<EnvironmentCreateResponse, AgentApiError> {
        self.environment_service()
            .create_environment_record(params)
            .await
    }

    pub(super) async fn put_environment_power_record(
        &self,
        params: EnvironmentPowerPutParams,
    ) -> Result<EnvironmentPowerPutResponse, AgentApiError> {
        self.environment_service()
            .put_environment_power_record(params)
            .await
    }

    pub(super) async fn list_environment_records(
        &self,
        params: EnvironmentListParams,
    ) -> Result<EnvironmentListResponse, AgentApiError> {
        self.environment_service()
            .list_environment_records(params)
            .await
    }

    pub(super) async fn close_environment_record(
        &self,
        params: EnvironmentCloseParams,
    ) -> Result<EnvironmentCloseResponse, AgentApiError> {
        self.environment_service()
            .close_environment_record(params)
            .await
    }

    pub async fn reconcile_environments_once(&self) -> Result<usize, AgentApiError> {
        self.environment_service()
            .reconcile_environments_once()
            .await
    }

    pub(super) async fn create_environment_registration_key_record(
        &self,
        params: EnvironmentRegistrationKeyCreateParams,
    ) -> Result<EnvironmentRegistrationKeyCreateResponse, AgentApiError> {
        self.environment_service()
            .create_environment_registration_key_record(params)
            .await
    }

    pub(super) async fn read_environment_registration_key_record(
        &self,
        params: EnvironmentRegistrationKeyReadParams,
    ) -> Result<EnvironmentRegistrationKeyReadResponse, AgentApiError> {
        self.environment_service()
            .read_environment_registration_key_record(params)
            .await
    }

    pub(super) async fn list_environment_registration_key_records(
        &self,
        _params: EnvironmentRegistrationKeyListParams,
    ) -> Result<EnvironmentRegistrationKeyListResponse, AgentApiError> {
        self.environment_service()
            .list_environment_registration_key_records(_params)
            .await
    }

    pub(super) async fn revoke_environment_registration_key_record(
        &self,
        params: EnvironmentRegistrationKeyRevokeParams,
    ) -> Result<EnvironmentRegistrationKeyRevokeResponse, AgentApiError> {
        self.environment_service()
            .revoke_environment_registration_key_record(params)
            .await
    }

    pub(super) async fn list_available_environment_provider_records(
        &self,
        _params: AvailableEnvironmentProviderListParams,
    ) -> Result<AvailableEnvironmentProviderListResponse, AgentApiError> {
        self.environment_service()
            .list_available_environment_provider_records(_params)
            .await
    }

    pub(super) async fn read_available_environment_provider_record(
        &self,
        params: AvailableEnvironmentProviderReadParams,
    ) -> Result<AvailableEnvironmentProviderReadResponse, AgentApiError> {
        self.environment_service()
            .read_available_environment_provider_record(params)
            .await
    }

    pub(super) async fn list_environment_template_records(
        &self,
        params: EnvironmentTemplateListParams,
    ) -> Result<EnvironmentTemplateListResponse, AgentApiError> {
        self.environment_service()
            .list_environment_template_records(params)
            .await
    }

    pub(super) async fn read_environment_template_record(
        &self,
        params: EnvironmentTemplateReadParams,
    ) -> Result<EnvironmentTemplateReadResponse, AgentApiError> {
        self.environment_service()
            .read_environment_template_record(params)
            .await
    }
}

impl GatewayAgentApi {
    pub(super) async fn bind_environment_credential_record(
        &self,
        params: EnvironmentCredentialBindParams,
    ) -> Result<EnvironmentCredentialBindResponse, AgentApiError> {
        self.environment_service()
            .bind_environment_credential_record(params)
            .await
    }

    pub(super) async fn list_environment_credential_records(
        &self,
        params: EnvironmentCredentialListParams,
    ) -> Result<EnvironmentCredentialListResponse, AgentApiError> {
        self.environment_service()
            .list_environment_credential_records(params)
            .await
    }

    pub(super) async fn unbind_environment_credential_record(
        &self,
        params: EnvironmentCredentialUnbindParams,
    ) -> Result<EnvironmentCredentialUnbindResponse, AgentApiError> {
        self.environment_service()
            .unbind_environment_credential_record(params)
            .await
    }
}

impl GatewayAgentApi {
    /// Lease without caller authorization. Internal callers must take the
    /// credential and audience from admitted configuration (a stored trigger),
    /// never from request input.
    pub(crate) async fn lease_credential_token(
        &self,
        params: CredentialLeaseParams,
    ) -> Result<CredentialLeaseResponse, AgentApiError> {
        let credential_id = parse_credential_id(params.credential_id)?;
        let credential = self
            .store
            .read_credential(&credential_id)
            .await
            .map_err(map_credential_error)?;
        require_retrievable_credential(&credential)?;

        let audience = match credential.provider_kind {
            credentials::CredentialProviderKind::McpOAuth => {
                TokenAudience::McpResource(params.audience.ok_or_else(|| {
                    AgentApiError::rejected("mcp_oauth credential leases require an audience")
                })?)
            }
            credentials::CredentialProviderKind::GitHubApp => {
                TokenAudience::GitHubApi(params.audience.ok_or_else(|| {
                    AgentApiError::rejected("github_app credential leases require an audience")
                })?)
            }
            _ => TokenAudience::ServiceLease(
                params
                    .audience
                    .or_else(|| credential.audience.clone())
                    .unwrap_or_else(|| "service:lease".to_owned()),
            ),
        };
        let token = self
            .auth_token_broker
            .bearer_token(&credential_id, &audience)
            .await
            .map_err(map_credential_broker_error)?;
        let leased = self
            .store
            .record_credential_lease(&credential_id, now_ms()?)
            .await
            .map_err(map_credential_error)?;
        Ok(CredentialLeaseResponse {
            token: token.expose().to_owned(),
            expires_at_ms: leased.expires_at_ms,
            credential_id: credential_id.as_str().to_owned(),
            provider_kind: api_credential_provider_kind(leased.provider_kind),
        })
    }
}
