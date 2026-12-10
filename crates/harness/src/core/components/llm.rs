use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    ActiveRun, CompactionPolicy, ContextSnapshot, CoreAgentState, DomainError, GenerationConfig,
    PlannedRequestState, PlanningError, RunConfig, RunId, SessionId, ToolChoice, ToolKind,
    ToolSpec, TurnId,
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderApiKind {
    OpenAiResponses,
    AnthropicMessages,
    OpenAiCompletions,
}

/// Deterministic model route: which provider API to speak, which configured
/// provider to use, and which model to request. Transport configuration
/// (endpoints, credentials, headers) is runtime deployment config keyed by
/// `provider_id` and never enters the session log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelection {
    pub api_kind: ProviderApiKind,
    pub provider_id: String,
    pub model: String,
}

/// Opaque provider request parameters for one adapter call.
///
/// Durable session state never holds these. The reducer and planners leave
/// `LlmRequest::params` empty; only code calling an adapter directly sets it,
/// and the adapter parses `body` when it materializes the wire request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderParams {
    pub api_kind: ProviderApiKind,
    pub version: u32,
    pub body: Value,
}

impl ProviderParams {
    pub fn new(api_kind: ProviderApiKind, body: Value) -> Self {
        Self {
            api_kind,
            version: 1,
            body,
        }
    }
}

/// Transient generation intent planned by the core.
///
/// This is rebuilt from reduced state when a generation action is emitted; it is
/// not stored in the durable turn log or reduced turn state. Runtime adapters
/// materialize the provider-native wire request from this intent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmRequest {
    pub model: ModelSelection,
    pub request_fingerprint: String,
    pub context: ContextSnapshot,
    pub tools: Vec<ToolSpec>,
    /// Neutral admission and completion facts used to describe script calls.
    /// Schemas are loaded and descriptions rendered by the runtime adapter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_mode: Option<CodeModePresentation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_limit: Option<u32>,
    /// Provider-native reasoning effort tier carried opaquely from config;
    /// runtime adapters materialize it into provider request params.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Neutral parallel tool-call switch; adapters map it provider-natively
    /// (OpenAI `parallel_tool_calls`, Anthropic `disable_parallel_tool_use`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_use: Option<bool>,
    /// Neutral provider processing class inherited from the session/profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processing_tier: Option<crate::ModelProcessingTier>,
    /// The compaction policy that applies at planning time (the session's, else the
    /// model's default, else standalone), so adapters can lower provider-managed
    /// compaction (e.g. OpenAI `context_management`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionPolicy>,
    /// What the run's model reads, as recorded on the run; `None` when unknown.
    /// Adapters choose the media route and fit tool descriptions from it. Fixed for
    /// the run, so it is not part of the request fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_types: Option<BTreeSet<crate::ModelInputType>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<ProviderParams>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeModePresentation {
    pub allowed_tools: BTreeSet<crate::ToolId>,
    pub workflow_results: BTreeMap<crate::ToolId, WorkflowToolResultContract>,
}

/// Completion semantics without workflow destinations, recipes, or authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowToolResultContract {
    pub completion: crate::WorkflowToolCompletion,
    pub starts_workflow: bool,
}

impl From<&crate::WorkflowToolBinding> for WorkflowToolResultContract {
    fn from(binding: &crate::WorkflowToolBinding) -> Self {
        Self {
            completion: binding.completion.clone(),
            starts_workflow: matches!(binding.target, crate::WorkflowToolTarget::Start { .. }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCompactionRequest {
    pub session_id: SessionId,
    pub request: ContextCompactionTask,
}

/// Deterministic compaction intent planned by the core.
///
/// Adapters that do not support standalone compaction must fail the request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCompactionTask {
    pub model: ModelSelection,
    pub request_fingerprint: String,
    pub context: ContextSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub covered_entry_ids: Vec<crate::ContextEntryId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limit_tokens: Option<u32>,
    /// What the compacting model reads: the active run's record, else the last
    /// generation's; `None` when unknown. Not part of the request fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_types: Option<BTreeSet<crate::ModelInputType>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCompactionResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::LlmUsage>,
    #[serde(default)]
    pub calls: u32,
    pub session_id: SessionId,
    pub context_revision: u64,
    pub status: crate::ContextCompactionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_ref: Option<crate::BlobRef>,
    pub context_entries: Vec<crate::ContextEntryInput>,
}

pub(crate) fn build_llm_request(
    state: &CoreAgentState,
    active_run: &ActiveRun,
    turn_id: TurnId,
) -> Result<LlmRequest, PlanningError> {
    let Some(config) = state.lifecycle.config.as_ref() else {
        return Err(
            DomainError::InvariantViolation("active session is missing config".to_owned()).into(),
        );
    };
    let model = active_run
        .run_config
        .model_override
        .clone()
        .unwrap_or_else(|| config.model.clone());
    let generation = effective_generation(
        &config.generation,
        &active_run.run_config,
        &active_run.model_facts.model_defaults,
    );
    let context =
        crate::core::components::context::planned_context_snapshot(state, model.api_kind.clone())?;
    let tools = active_tools(state, &model.api_kind)?;
    crate::validate_tool_choice_for_tools(&state.tooling.tools, generation.tool_choice.as_ref())?;
    let compaction = crate::effective_compaction_policy(state).map(|effective| effective.policy);
    let code_mode = code_mode_presentation(state, &tools);
    let request_fingerprint = request_fingerprint(
        &model,
        &context,
        &tools,
        &generation,
        active_run.run_id,
        turn_id,
    )?;
    let request_fingerprint = match &code_mode {
        Some(presentation) => {
            let bytes = serde_json::to_vec(&(&request_fingerprint, presentation))
                .map_err(|error| PlanningError::Rejected(error.to_string()))?;
            format!(
                "{LLM_REQUEST_FINGERPRINT_PREFIX}{}",
                hex::encode(Sha256::digest(bytes))
            )
        }
        None => request_fingerprint,
    };
    Ok(LlmRequest {
        model,
        request_fingerprint,
        context,
        tools,
        code_mode,
        tool_choice: generation.tool_choice,
        output_limit: generation.max_output_tokens,
        reasoning_effort: generation.reasoning_effort,
        parallel_tool_use: generation.parallel_tool_use,
        processing_tier: generation.processing_tier,
        compaction,
        input_types: active_run.model_facts.input_types.clone(),
        params: None,
    })
}

fn code_mode_presentation(
    state: &CoreAgentState,
    tools: &[ToolSpec],
) -> Option<CodeModePresentation> {
    let feature = state
        .lifecycle
        .config
        .as_ref()?
        .features
        .code_mode
        .as_ref()?;
    let mut presentation = CodeModePresentation::default();
    for tool in tools {
        if feature
            .allowed_tools
            .as_ref()
            .is_none_or(|allowed| allowed.iter().any(|id| id == tool.id.as_str()))
        {
            presentation.allowed_tools.insert(tool.id.clone());
        }
        if let Some(binding) = state.workflow_tools.binding_for_tool_id(&tool.id) {
            presentation
                .workflow_results
                .insert(tool.id.clone(), binding.into());
        }
    }
    Some(presentation)
}

pub(crate) fn build_planned_llm_request(
    state: &CoreAgentState,
    active_run: &ActiveRun,
    turn_id: TurnId,
    planned: &PlannedRequestState,
) -> Result<LlmRequest, DomainError> {
    if planned.config_revision != state.lifecycle.config_revision {
        return Err(DomainError::InvariantViolation(format!(
            "planned request config revision {} does not match active revision {}",
            planned.config_revision, state.lifecycle.config_revision
        )));
    }
    if planned.context_revision != state.context.revision {
        return Err(DomainError::InvariantViolation(format!(
            "planned request context revision {} does not match active revision {}",
            planned.context_revision, state.context.revision
        )));
    }
    if planned.toolset_revision != state.tooling.revision {
        return Err(DomainError::InvariantViolation(format!(
            "planned request toolset revision {} does not match active revision {}",
            planned.toolset_revision, state.tooling.revision
        )));
    }
    let request = build_llm_request(state, active_run, turn_id)
        .map_err(|error| DomainError::InvariantViolation(error.to_string()))?;
    if request.request_fingerprint != planned.request_fingerprint {
        return Err(DomainError::InvariantViolation(format!(
            "rebuilt request fingerprint {} does not match planned fingerprint {}",
            request.request_fingerprint, planned.request_fingerprint
        )));
    }
    Ok(request)
}

pub(crate) fn build_context_compaction_task(
    state: &CoreAgentState,
) -> Result<ContextCompactionTask, PlanningError> {
    let Some(config) = state.lifecycle.config.as_ref() else {
        return Err(
            DomainError::InvariantViolation("active session is missing config".to_owned()).into(),
        );
    };
    let plan = state.context.compaction.pending_plan().ok_or_else(|| {
        DomainError::InvariantViolation(
            "context compaction request is missing pending state".to_owned(),
        )
    })?;
    let model = state
        .runs
        .active
        .as_ref()
        .map(|run| {
            run.run_config
                .model_override
                .clone()
                .unwrap_or_else(|| config.model.clone())
        })
        .or_else(|| state.context.last_generation_model().cloned())
        .unwrap_or_else(|| config.model.clone());
    let target_tokens = match crate::effective_compaction_policy(state).map(|e| e.policy) {
        Some(CompactionPolicy::ProviderStandalone { target_tokens, .. }) => target_tokens,
        _ => None,
    };
    let input_types = match state.runs.active.as_ref() {
        Some(run) => run.model_facts.input_types.clone(),
        None => state
            .context
            .last_generation
            .as_ref()
            .and_then(|generation| generation.input_types.clone()),
    };
    let covered_entry_ids = plan.covered_entry_ids.clone();
    let mut ids = crate::core::components::context::planned_context_entry_ids(state);
    ids.retain(|id| {
        covered_entry_ids.contains(id)
            || crate::core::components::context::entry_by_id(state, *id).is_some_and(|entry| {
                matches!(
                    entry.kind,
                    crate::ContextEntryKind::Instructions | crate::ContextEntryKind::Catalog { .. }
                )
            })
    });
    let mut context = ContextSnapshot {
        api_kind: model.api_kind.clone(),
        context_revision: state.context.revision,
        entries: crate::core::components::context::context_entries_by_id(state, &ids)?,
        token_estimate: None,
    };
    let tools = active_tools(state, &model.api_kind)?;
    context.token_estimate =
        crate::core::components::context::combined_token_estimate(&context.entries);
    let input_limit_tokens = crate::core::components::context::compaction_input_limit_tokens(state);
    let request_fingerprint = compaction_request_fingerprint(
        &model,
        &context,
        target_tokens,
        &tools,
        input_limit_tokens,
    )?;
    Ok(ContextCompactionTask {
        model,
        request_fingerprint,
        context,
        target_tokens,
        covered_entry_ids,
        tools,
        input_limit_tokens,
        input_types,
    })
}

/// Session generation settings overlaid with the run's overrides, with the model's
/// recorded defaults below both for what neither sets.
fn effective_generation(
    base: &GenerationConfig,
    run_config: &RunConfig,
    model_defaults: &crate::ModelSettingDefaults,
) -> GenerationConfig {
    GenerationConfig {
        max_output_tokens: run_config
            .max_output_tokens
            .or(base.max_output_tokens)
            .or(model_defaults.max_output_tokens),
        reasoning_effort: run_config
            .reasoning_effort
            .clone()
            .or_else(|| base.reasoning_effort.clone())
            .or_else(|| model_defaults.reasoning_effort.clone()),
        tool_choice: run_config
            .tool_choice
            .clone()
            .or_else(|| base.tool_choice.clone()),
        parallel_tool_use: run_config.parallel_tool_use.or(base.parallel_tool_use),
        processing_tier: run_config.processing_tier.or(base.processing_tier),
    }
}

fn active_tools(
    state: &CoreAgentState,
    api_kind: &ProviderApiKind,
) -> Result<Vec<ToolSpec>, PlanningError> {
    validate_tools_for_api_kind(state.tooling.tools.values(), api_kind)?;
    let environment = super::tooling::active_mcp_environment(state);
    Ok(state
        .tooling
        .tools
        .values()
        .filter_map(|tool| {
            let ToolKind::RemoteMcp(remote) = &tool.kind else {
                return Some(tool.clone());
            };
            let Some(servers) = &remote.environment else {
                return Some(tool.clone());
            };
            // Environment MCP servers belong to the active environment. A
            // request built without one carries none of their tools, and one
            // built with it names that environment for the adapter.
            let mut bound = remote.clone();
            bound.environment = Some(crate::RemoteMcpEnvironment {
                servers: servers.servers.clone(),
                active: Some(environment.clone()?),
            });
            Some(ToolSpec {
                kind: ToolKind::RemoteMcp(bound),
                ..tool.clone()
            })
        })
        .collect())
}

/// Whether requests of this API kind can carry these tools. Hosts check this while
/// preparing a toolset, so the caller hears it before a run depends on it.
pub fn validate_tools_for_api_kind<'a>(
    tools: impl IntoIterator<Item = &'a ToolSpec>,
    api_kind: &ProviderApiKind,
) -> Result<(), DomainError> {
    for tool in tools {
        match &tool.kind {
            ToolKind::ProviderNative(native) if native.api_kind != *api_kind => {
                return Err(DomainError::ProviderCompatibility(format!(
                    "provider-native tool {} api kind {:?} does not match request api kind {:?}",
                    tool.id, native.api_kind, api_kind
                )));
            }
            ToolKind::RemoteMcp(remote)
                if remote.execution == crate::RemoteMcpExecution::Provider
                    && !remote_mcp_supported_by_provider(api_kind) =>
            {
                return Err(DomainError::ProviderCompatibility(format!(
                    "provider-executed MCP tool {} is not supported by request api kind {:?}; switch the server record to runtime execution or register a runtime twin",
                    tool.id, api_kind,
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

fn remote_mcp_supported_by_provider(api_kind: &ProviderApiKind) -> bool {
    matches!(
        api_kind,
        ProviderApiKind::OpenAiResponses | ProviderApiKind::AnthropicMessages
    )
}

fn request_fingerprint(
    model: &ModelSelection,
    context: &ContextSnapshot,
    tools: &[ToolSpec],
    generation: &GenerationConfig,
    run_id: RunId,
    turn_id: TurnId,
) -> Result<String, PlanningError> {
    let encoded = serde_json::to_vec(&(model, context, tools, generation, run_id, turn_id))
        .map_err(|error| {
            PlanningError::Rejected(format!("failed to fingerprint request: {error}"))
        })?;
    let digest = Sha256::digest(encoded);
    Ok(format!(
        "{LLM_REQUEST_FINGERPRINT_PREFIX}{}",
        hex::encode(digest)
    ))
}

/// Fingerprints are digests of request inputs, not stored blobs, and the prefix
/// says so to anyone reading a log.
pub const LLM_REQUEST_FINGERPRINT_PREFIX: &str = "llm:sha256:";
pub const LLM_COMPACTION_FINGERPRINT_PREFIX: &str = "compaction:sha256:";

/// Fallback failure content for LLM generation or compaction that failed at
/// the runtime boundary (for example after exhausting provider retries) when
/// the specific error text could not be materialized. Like
/// [`crate::TOOL_RUNTIME_BOUNDARY_FAILURE_CONTENT`], every runtime must
/// guarantee the matching blob exists via
/// [`crate::storage::ensure_harness_blobs`].
pub const LLM_RUNTIME_BOUNDARY_FAILURE_CONTENT: &str =
    "LLM call failed at the runtime boundary before its result could be recorded\n";

pub fn llm_runtime_boundary_failure_ref() -> crate::BlobRef {
    crate::BlobRef::from_bytes(LLM_RUNTIME_BOUNDARY_FAILURE_CONTENT.as_bytes())
}

/// Failure content for a turn whose response claimed tool calls it did not
/// deliver in usable form: none at all, or the same id twice. Like
/// [`LLM_RUNTIME_BOUNDARY_FAILURE_CONTENT`], every runtime must guarantee the
/// matching blob exists via [`crate::storage::ensure_harness_blobs`].
pub const UNUSABLE_TOOL_CALLS_FAILURE_CONTENT: &str =
    "the model response claimed tool calls but did not contain a usable set of them\n";

pub fn unusable_tool_calls_failure_ref() -> crate::BlobRef {
    crate::BlobRef::from_bytes(UNUSABLE_TOOL_CALLS_FAILURE_CONTENT.as_bytes())
}

fn compaction_request_fingerprint(
    model: &ModelSelection,
    context: &ContextSnapshot,
    target_tokens: Option<u32>,
    tools: &[ToolSpec],
    input_limit_tokens: Option<u32>,
) -> Result<String, PlanningError> {
    let encoded = serde_json::to_vec(&(model, context, target_tokens, tools, input_limit_tokens))
        .map_err(|error| {
        PlanningError::Rejected(format!("failed to fingerprint compaction request: {error}"))
    })?;
    let digest = Sha256::digest(encoded);
    Ok(format!(
        "{LLM_COMPACTION_FINGERPRINT_PREFIX}{}",
        hex::encode(digest)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_presentation_keeps_completion_facts_without_workflow_routing() {
        let mut state = CoreAgentState::new();
        state.lifecycle.config = Some(crate::SessionConfig {
            model: ModelSelection {
                api_kind: ProviderApiKind::OpenAiResponses,
                provider_id: "test".into(),
                model: "test".into(),
            },
            generation: Default::default(),
            limits: Default::default(),
            context: Default::default(),
            features: crate::FeaturesConfig {
                code_mode: Some(crate::CodeModeFeature {
                    allowed_tools: Some(vec![]),
                    ..Default::default()
                }),
                ..Default::default()
            },
        });
        let tool = ToolSpec {
            id: crate::ToolId::new("env.job_run"),
            kind: ToolKind::Builtin(crate::BuiltinToolSpec {
                settings: serde_json::json!({}),
            }),
            parallelism: crate::ToolParallelism::ParallelSafe,
            execution: Default::default(),
        };
        let schema_ref = crate::BlobRef::from_bytes(b"reply schema");
        let binding = crate::WorkflowToolBinding::admit(
            uuid::Uuid::nil(),
            crate::WorkflowToolDefinition {
                workflow_tool_id: crate::WorkflowToolId::new("job"),
                schema_revision: 1,
                semantic_type: "test.job.v1".into(),
                tool: tool.clone(),
            },
            crate::WorkflowToolTarget::Start {
                start: crate::WorkflowStartRef {
                    recipe_format: 1,
                    recipe_revision: 1,
                    recipe_ref: crate::BlobRef::from_bytes(b"private recipe"),
                    recipe_fingerprint: "private-recipe-fingerprint".into(),
                },
            },
            crate::WorkflowToolCompletion::Joined {
                reply_schema_ref: Some(schema_ref.clone()),
                deadline_after_ms: Some(1000),
            },
        )
        .unwrap();
        state
            .workflow_tools
            .bindings
            .insert(binding.definition.workflow_tool_id.clone(), binding);
        let presentation = code_mode_presentation(&state, std::slice::from_ref(&tool)).unwrap();
        assert!(presentation.allowed_tools.is_empty());
        assert_eq!(
            presentation.workflow_results[&tool.id],
            WorkflowToolResultContract {
                completion: crate::WorkflowToolCompletion::Joined {
                    reply_schema_ref: Some(schema_ref),
                    deadline_after_ms: Some(1000)
                },
                starts_workflow: true,
            }
        );
        let encoded = serde_json::to_value(&presentation).unwrap();
        assert!(
            encoded["workflow_results"][tool.id.as_str()]
                .get("target")
                .is_none()
        );
        assert!(!encoded.to_string().contains("private-recipe"));
        state.lifecycle.config.as_mut().unwrap().features.code_mode = None;
        assert!(code_mode_presentation(&state, &[tool]).is_none());
    }

    #[test]
    fn effective_generation_applies_run_overrides() {
        let base = GenerationConfig {
            max_output_tokens: Some(1024),
            reasoning_effort: Some("high".to_owned()),
            tool_choice: Some(ToolChoice::Auto),
            parallel_tool_use: None,
            processing_tier: Some(crate::ModelProcessingTier::Standard),
        };
        let run_config = RunConfig {
            max_output_tokens: Some(2048),
            tool_choice: Some(ToolChoice::RequiredAny),
            parallel_tool_use: Some(false),
            processing_tier: Some(crate::ModelProcessingTier::Fast),
            ..RunConfig::default()
        };

        let resolved = effective_generation(&base, &run_config, &Default::default());

        assert_eq!(resolved.max_output_tokens, Some(2048));
        assert_eq!(resolved.reasoning_effort, Some("high".to_owned()));
        assert_eq!(resolved.tool_choice, Some(ToolChoice::RequiredAny));
        assert_eq!(resolved.parallel_tool_use, Some(false));
        assert_eq!(
            resolved.processing_tier,
            Some(crate::ModelProcessingTier::Fast)
        );
    }

    #[test]
    fn effective_generation_falls_back_to_session_defaults() {
        let base = GenerationConfig {
            max_output_tokens: Some(1024),
            reasoning_effort: None,
            tool_choice: Some(ToolChoice::Auto),
            parallel_tool_use: Some(true),
            processing_tier: Some(crate::ModelProcessingTier::Flex),
        };

        let resolved = effective_generation(&base, &RunConfig::default(), &Default::default());

        assert_eq!(resolved, base);
    }

    #[test]
    fn model_defaults_apply_below_run_and_session_settings() {
        let defaults = crate::ModelSettingDefaults {
            reasoning_effort: Some("low".to_owned()),
            max_output_tokens: Some(4096),
            compaction: None,
        };
        let session = |effort: Option<&str>, max: Option<u32>| GenerationConfig {
            reasoning_effort: effort.map(str::to_owned),
            max_output_tokens: max,
            ..GenerationConfig::default()
        };
        let run = |effort: Option<&str>, max: Option<u32>| RunConfig {
            reasoning_effort: effort.map(str::to_owned),
            max_output_tokens: max,
            ..RunConfig::default()
        };
        for (session, run, expected_effort, expected_max) in [
            (session(None, None), run(None, None), "low", 4096),
            (
                session(Some("medium"), Some(2048)),
                run(None, None),
                "medium",
                2048,
            ),
            (
                session(None, None),
                run(Some("high"), Some(1024)),
                "high",
                1024,
            ),
            (
                session(Some("medium"), Some(2048)),
                run(Some("high"), Some(1024)),
                "high",
                1024,
            ),
            (
                session(Some("medium"), None),
                run(None, Some(1024)),
                "medium",
                1024,
            ),
        ] {
            let resolved = effective_generation(&session, &run, &defaults);
            assert_eq!(resolved.reasoning_effort.as_deref(), Some(expected_effort));
            assert_eq!(resolved.max_output_tokens, Some(expected_max));
        }
        let resolved = effective_generation(
            &GenerationConfig::default(),
            &RunConfig::default(),
            &crate::ModelSettingDefaults::default(),
        );
        assert_eq!(resolved, GenerationConfig::default());
    }

    #[test]
    fn provider_native_tool_rejects_mismatched_request_api_kind() {
        let mut state = CoreAgentState::new();
        let tool_id = crate::ToolId::new("web_search");
        state.tooling.tools.insert(
            tool_id.clone(),
            ToolSpec {
                id: tool_id.clone(),
                execution: Default::default(),
                kind: ToolKind::ProviderNative(crate::ProviderNativeToolSpec {
                    api_kind: ProviderApiKind::OpenAiResponses,
                    native_tool_ref: crate::BlobRef::from_bytes(
                        br#"{"type":"web_search","external_web_access":false}"#,
                    ),
                    execution: crate::ProviderNativeToolExecution::ProviderHosted,
                }),
                parallelism: crate::ToolParallelism::ParallelSafe,
            },
        );

        let error = active_tools(&state, &ProviderApiKind::AnthropicMessages)
            .expect_err("provider-native tool must reject mismatched api kind");

        let PlanningError::Domain(DomainError::ProviderCompatibility(message)) = error else {
            panic!("expected provider compatibility error, got {error:?}");
        };
        assert!(message.contains("provider-native tool web_search"));
        assert!(message.contains("OpenAiResponses"));
        assert!(message.contains("AnthropicMessages"));
    }

    fn remote_mcp_tool(server_id: &str) -> ToolSpec {
        ToolSpec {
            id: crate::ToolId::new("mcp_echo"),
            execution: Default::default(),
            kind: ToolKind::RemoteMcp(crate::RemoteMcpToolSpec {
                environment: None,
                server_id: server_id.to_owned(),
                record_revision: 1,
                server_label: "echo".to_owned(),
                description_ref: None,
                allowed_tools: Some(vec!["hello".to_owned()]),
                execution: crate::RemoteMcpExecution::Provider,
                exposure: crate::RemoteMcpExposure::Inject,
                approval: crate::RemoteMcpApprovalPolicy::Never,
                defer_loading: Some(true),
            }),
            parallelism: crate::ToolParallelism::ParallelSafe,
        }
    }

    fn state_with_remote_mcp_tool() -> CoreAgentState {
        let mut state = CoreAgentState::new();
        let tool = remote_mcp_tool("mcpgrant_123");
        let tool_name = tool.id.clone();
        state.tooling.tools.insert(tool_name, tool);
        state
    }

    #[test]
    fn remote_mcp_tool_selection_accepts_supported_provider_api_kinds() {
        let state = state_with_remote_mcp_tool();

        for api_kind in [
            ProviderApiKind::OpenAiResponses,
            ProviderApiKind::AnthropicMessages,
        ] {
            let tools = active_tools(&state, &api_kind)
                .expect("remote MCP should be selectable for supported providers");

            assert_eq!(tools.len(), 1);
            assert!(matches!(tools[0].kind, ToolKind::RemoteMcp(_)));
        }
    }

    #[test]
    fn remote_mcp_tool_selection_rejects_openai_completions() {
        let state = state_with_remote_mcp_tool();

        let error = active_tools(&state, &ProviderApiKind::OpenAiCompletions)
            .expect_err("remote MCP is not supported by OpenAI Completions");

        let PlanningError::Domain(DomainError::ProviderCompatibility(message)) = error else {
            panic!("expected provider compatibility error, got {error:?}");
        };
        assert!(message.contains("provider-executed MCP tool mcp_echo"));
        assert!(message.contains("OpenAiCompletions"));
    }

    /// A session with one attached environment and the spec that stands for
    /// that environment's MCP servers.
    fn state_with_environment_mcp(access: crate::EnvironmentAccess) -> CoreAgentState {
        let mut state = CoreAgentState::new();
        let mut tool = remote_mcp_tool(crate::ENVIRONMENT_MCP_SERVER_ID);
        let ToolKind::RemoteMcp(spec) = &mut tool.kind else {
            unreachable!("fixture is remote MCP")
        };
        spec.execution = crate::RemoteMcpExecution::Runtime;
        spec.allowed_tools = None;
        spec.environment = Some(crate::RemoteMcpEnvironment {
            servers: Some(vec!["browser".to_owned()]),
            active: None,
        });
        state.tooling.tools.insert(tool.id.clone(), tool);
        state.lifecycle.config = Some(crate::SessionConfig {
            model: crate::ModelSelection {
                api_kind: ProviderApiKind::OpenAiCompletions,
                provider_id: "provider".to_owned(),
                model: "model".to_owned(),
            },
            generation: Default::default(),
            limits: Default::default(),
            context: crate::ContextConfig {
                input_limit_tokens: None,
                compaction: None,
            },
            features: crate::FeaturesConfig {
                environments: Some(crate::EnvironmentsFeature {
                    environments: vec![crate::EnvironmentAttachment {
                        environment_id: "environment-a".to_owned(),
                        default: false,
                        access,
                        working_directory: Some("/work".to_owned()),
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            },
        });
        state
    }

    fn bound_environment(tools: &[ToolSpec]) -> Option<crate::RemoteMcpActiveEnvironment> {
        tools.iter().find_map(|tool| match &tool.kind {
            ToolKind::RemoteMcp(spec) => spec.environment.as_ref()?.active.clone(),
            _ => None,
        })
    }

    #[test]
    fn environment_mcp_tools_follow_the_active_environment_with_exec_access() {
        let api_kind = ProviderApiKind::OpenAiCompletions;
        let mut state = state_with_environment_mcp(crate::EnvironmentAccess::Exec);
        assert!(
            active_tools(&state, &api_kind).unwrap().is_empty(),
            "no environment is active, so its servers offer nothing"
        );

        state.environment.active_environment_id = Some(crate::EnvironmentId::new("environment-a"));
        let tools = active_tools(&state, &api_kind).unwrap();
        assert_eq!(
            bound_environment(&tools),
            Some(crate::RemoteMcpActiveEnvironment {
                environment_id: crate::EnvironmentId::new("environment-a"),
                working_directory: Some("/work".to_owned()),
            }),
            "the request names the environment its tools run on"
        );
        let ToolKind::RemoteMcp(stored) = &state.tooling.tools.values().next().unwrap().kind else {
            unreachable!("fixture is remote MCP")
        };
        assert_eq!(
            stored.environment.as_ref().unwrap().active,
            None,
            "session state stays unbound"
        );

        state.environment.active_environment_id = Some(crate::EnvironmentId::new("environment-b"));
        assert!(
            active_tools(&state, &api_kind).unwrap().is_empty(),
            "an environment that is not attached offers nothing"
        );
    }

    #[test]
    fn environment_mcp_tools_need_exec_access_or_more() {
        use crate::EnvironmentAccess::{Edit, Exec, Jobs, Read};
        // Access is a ladder: a level that includes running commands
        // includes running the environment's servers.
        for (access, offered) in [(Read, false), (Edit, false), (Exec, true), (Jobs, true)] {
            let mut state = state_with_environment_mcp(access);
            state.environment.active_environment_id =
                Some(crate::EnvironmentId::new("environment-a"));
            let tools = active_tools(&state, &ProviderApiKind::OpenAiCompletions).unwrap();
            assert_eq!(bound_environment(&tools).is_some(), offered, "{access:?}");
            assert_eq!(tools.is_empty(), !offered, "{access:?}");
        }
    }

    #[test]
    fn runtime_mcp_tool_selection_accepts_openai_completions() {
        let mut state = state_with_remote_mcp_tool();
        let ToolKind::RemoteMcp(spec) = &mut state
            .tooling
            .tools
            .get_mut(&crate::ToolId::new("mcp_echo"))
            .expect("remote MCP tool")
            .kind
        else {
            unreachable!("fixture is remote MCP")
        };
        spec.execution = crate::RemoteMcpExecution::Runtime;

        let tools = active_tools(&state, &ProviderApiKind::OpenAiCompletions)
            .expect("runtime MCP should work on OpenAI-compatible completions");
        assert_eq!(tools.len(), 1);
    }
}
