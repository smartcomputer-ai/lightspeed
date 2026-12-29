//! Durable session preparation requests. These carry intent and references,
//! never credentials or provider transport payloads.
use harness::{
    CoreAgentState, SessionConfig, ToolId, ToolSpec, WorkflowToolBinding, WorkflowToolDeclaration,
    WorkflowToolId,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionToolsetSource {
    pub config: SessionConfig,
    pub config_revision: u64,
    pub bindings: BTreeMap<WorkflowToolId, WorkflowToolBinding>,
    pub system_binding_ids: BTreeSet<WorkflowToolId>,
}

impl SessionToolsetSource {
    pub fn from_state(state: &CoreAgentState) -> Option<Self> {
        Some(Self {
            config: state.lifecycle.config.clone()?,
            config_revision: state.lifecycle.config_revision,
            bindings: state.workflow_tools.bindings.clone(),
            system_binding_ids: state.workflow_tools.system_binding_ids.clone(),
        })
    }
    pub fn matches(&self, state: &CoreAgentState) -> bool {
        Self::from_state(state).as_ref() == Some(self)
    }
}

/// The machine and the workspaces that a configuration names: what must exist in the
/// universe before a session uses it. MCP servers are not here: one that has gone away is
/// left out of the runs instead.
pub fn attached_resources(config: &SessionConfig) -> Vec<api::ResourceRef> {
    let machine = config
        .environment
        .iter()
        .map(|environment| api::ResourceRef::Environment(environment.environment_id.clone()));
    let workspaces = config
        .workspaces
        .iter()
        .flat_map(|workspaces| &workspaces.attached)
        .map(|attachment| api::ResourceRef::Workspace(attachment.workspace_id.clone()));
    let mut resources = Vec::new();
    for resource in machine.chain(workspaces) {
        if !resources.contains(&resource) {
            resources.push(resource);
        }
    }
    resources
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionToolsetPreparation {
    pub source: SessionToolsetSource,
    pub declarations: Vec<WorkflowToolDeclaration>,
    pub tools: BTreeMap<ToolId, ToolSpec>,
    /// What the model is told about attached MCP servers left out of `tools`.
    /// Absent when every attachment resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_catalog: Option<harness::ContextEntryInput>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOperationRequest {
    pub operation_id: String,
    pub submitted_at_ms: u64,
    pub operation: SessionOperation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionOperation {
    ConfigureExternal {
        options: BTreeMap<String, harness::external::ExternalConfigValue>,
        expected_revision: Option<u64>,
    },
    DiscoverExternalOptions,
    /// Look up the tools and the context of an idle session again. Its configuration stays.
    Refresh,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOperationOutcome {
    pub receipt: SessionOperationReceipt,
    pub result: Result<(), api::AgentApiError>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOperationStatus {
    pub outcome: Result<Option<SessionOperationOutcome>, api::AgentApiError>,
}

/// Compact identity retained after an operation completes. The timestamp is
/// part of the identity: callers must preserve it when retrying the same intent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOperationReceipt {
    pub operation_id: String,
    pub submitted_at_ms: u64,
    pub fingerprint: String,
}

impl SessionOperationRequest {
    pub fn receipt(&self) -> Result<SessionOperationReceipt, serde_json::Error> {
        use sha2::{Digest, Sha256};
        Ok(SessionOperationReceipt {
            operation_id: self.operation_id.clone(),
            submitted_at_ms: self.submitted_at_ms,
            fingerprint: hex::encode(Sha256::digest(serde_json::to_vec(self)?)),
        })
    }
}

/// Retain recent results across workflow rollover without retaining full inputs.
/// Eviction retires every request at or before that submission timestamp, so an
/// evicted retry cannot execute again. Callers must reload state before making
/// a new operation after an expired receipt.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOperationReceipts {
    retired_through_ms: Option<u64>,
    outcomes: BTreeMap<String, SessionOperationOutcome>,
}

impl SessionOperationReceipts {
    const CAPACITY: usize = 256;

    pub fn lookup(
        &self,
        receipt: &SessionOperationReceipt,
    ) -> Result<Option<SessionOperationOutcome>, api::AgentApiError> {
        if self
            .retired_through_ms
            .is_some_and(|time| receipt.submitted_at_ms <= time)
        {
            return Err(api::AgentApiError::conflict(
                "session preparation receipt expired; reload session state before submitting a new operation",
            ));
        }
        match self.outcomes.get(&receipt.operation_id) {
            Some(outcome) if outcome.receipt != *receipt => Err(api::AgentApiError::conflict(
                "operation ID was reused with different intent",
            )),
            outcome => Ok(outcome.cloned()),
        }
    }

    pub(crate) fn insert(&mut self, outcome: SessionOperationOutcome) {
        self.outcomes
            .insert(outcome.receipt.operation_id.clone(), outcome);
        if self.outcomes.len() > Self::CAPACITY {
            let oldest = self
                .outcomes
                .values()
                .map(|outcome| outcome.receipt.submitted_at_ms)
                .min()
                .unwrap();
            self.retired_through_ms = Some(oldest);
            self.outcomes
                .retain(|_, outcome| outcome.receipt.submitted_at_ms > oldest);
        }
    }
}

/// The key of the instructions that a profile or configuration brings.
pub const CONFIG_INSTRUCTIONS_CONTEXT_KEY: &str = "instructions.050.profile";

/// The entry of the instructions that a profile or configuration brings.
pub fn config_instructions_input(content_ref: harness::BlobRef) -> harness::ContextEntryInput {
    harness::ContextEntryInput {
        kind: harness::ContextEntryKind::Instructions,
        content: harness::ContentRef::text(content_ref),
        preview: Some("Instructions".to_owned()),
        origin: None,
        provenance_ref: None,
        token_estimate: None,
    }
}

/// What a session needs before its next turn, looked up in one activity: when a run has
/// started, or to refresh an idle session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPreparationRequest {
    pub source: SessionToolsetSource,
    /// Absent when no run has started. Then neither a newer configuration nor facts about
    /// a model are looked up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<StartedRun>,
    pub context: crate::RuntimeProjectionRefreshActivityRequest,
    /// The session identity that the context has now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<harness::ContextEntryInput>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartedRun {
    /// The model the run names itself, instead of the session's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<harness::ModelSelection>,
    /// The effort that the run names itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// What the session's configuration was made from. Only something else is looked at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<harness::ConfigOrigin>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPreparation {
    /// What a newer profile or configuration of the session comes to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<ConfigChange>,
    pub toolset: SessionToolsetPreparation,
    #[serde(default)]
    pub model_facts: harness::RunModelFacts,
    /// What changed in the context: instructions, skills and catalogs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context: Vec<harness::CoreAgentCommand>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigChange {
    /// The configuration from this run on. Everything else in the preparation was looked
    /// up for it.
    Replaced {
        config: Box<SessionConfig>,
        origin: harness::ConfigOrigin,
    },
    /// It does not fit, and the session keeps the configuration it has.
    Refused {
        origin: harness::ConfigOrigin,
        message: String,
    },
}

/// The context key of the notice naming attached MCP servers that are unavailable.
pub const MCP_CATALOG_CONTEXT_KEY: &str = "runtime.catalog.mcp";

/// Bring the MCP notice in line with an observed toolset, so the model is told in
/// the same step a server's tool is left out. Context cannot change under a pending
/// compaction; a later preparation observes the same servers and publishes it then.
pub fn session_mcp_catalog_command(
    state: &CoreAgentState,
    desired: Option<&harness::ContextEntryInput>,
) -> Option<harness::CoreAgentCommand> {
    if state.context.compaction.is_pending() {
        return None;
    }
    let key = harness::ContextEntryKey::new(MCP_CATALOG_CONTEXT_KEY);
    let catalogs = harness::current_catalog_inputs(state);
    let current = catalogs.get(&key);
    match desired {
        Some(entry) if current != Some(entry) => Some(harness::CoreAgentCommand::UpsertContext {
            expected_revision: None,
            key,
            entry: entry.clone(),
        }),
        None if current.is_some() => Some(harness::CoreAgentCommand::RemoveContext {
            expected_revision: None,
            key,
        }),
        _ => None,
    }
}

/// Compute a minimal patch from the currently published tools to an observed desired set.
pub fn session_toolset_patch(
    active: &BTreeMap<harness::ToolId, harness::ToolSpec>,
    desired: &BTreeMap<harness::ToolId, harness::ToolSpec>,
) -> harness::ToolPatch {
    harness::ToolPatch {
        remove: active
            .keys()
            .filter(|name| !desired.contains_key(*name))
            .cloned()
            .collect(),
        upsert: desired
            .iter()
            .filter(|(name, tool)| active.get(*name) != Some(*tool))
            .map(|(_, tool)| tool.clone())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::BlobRef;

    #[test]
    fn digests_a_caller_chose_as_text_are_not_blobs_to_refresh() {
        let digest = BlobRef::from_bytes(b"an OCI image digest").to_string();
        let admission = crate::AgentAdmission {
            command: harness::CoreAgentCommand::RequestRun(harness::RunRequestCommand {
                requested_by: None,
                notify_on_terminal: Vec::new(),
                submission_id: Some(harness::SubmissionId::new(digest.clone())),
                source: harness::RunRequestSource::Input { input: Vec::new() },
                run_config: Default::default(),
                model_facts: Default::default(),
                prepare_at_start: false,
            }),
            correlation_token: Some(digest),
        };
        assert_eq!(
            harness::storage::typed_blob_refs(&vec![admission]).unwrap(),
            BTreeSet::new()
        );
    }

    #[test]
    fn a_configuration_names_its_machine_or_each_workspace_once() {
        let model = harness::ModelSelection {
            api_kind: harness::ProviderApiKind::OpenAiResponses,
            provider_id: "openai".into(),
            model: "test".into(),
        };
        let mut config = SessionConfig::new(model);
        assert!(attached_resources(&config).is_empty());
        config.environment = Some(harness::SessionEnvironment {
            environment_id: "prod-1".into(),
            directory: None,
        });
        config.mcp_servers = vec!["crm".into()];
        assert_eq!(
            attached_resources(&config),
            [api::ResourceRef::Environment("prod-1".into())]
        );
        config.environment = None;
        config.workspaces = Some(harness::WorkspacesConfig {
            attached: ["/repo", "/repo-again"]
                .map(|path| harness::WorkspaceAttachment {
                    path: path.into(),
                    workspace_id: "repo".into(),
                    access: harness::WorkspaceAccess::Read,
                })
                .into(),
            ..Default::default()
        });
        assert_eq!(
            attached_resources(&config),
            [api::ResourceRef::Workspace("repo".into())]
        );
    }

    fn operation(id: usize, submitted_at_ms: u64) -> SessionOperationRequest {
        SessionOperationRequest {
            operation_id: format!("operation_{id}"),
            submitted_at_ms,
            operation: SessionOperation::Refresh,
        }
    }

    fn completed(request: &SessionOperationRequest) -> SessionOperationOutcome {
        SessionOperationOutcome {
            receipt: request.receipt().unwrap(),
            result: Ok(()),
        }
    }

    #[test]
    fn receipts_preserve_success_and_failure_and_reject_changed_intent() {
        let mut receipts = SessionOperationReceipts::default();
        let request = operation(1, 1);
        let outcome = completed(&request);
        assert_eq!(receipts.lookup(&outcome.receipt), Ok(None));
        receipts.insert(outcome.clone());
        assert_eq!(receipts.lookup(&outcome.receipt), Ok(Some(outcome.clone())));

        let mut changed = request.clone();
        changed.operation = SessionOperation::DiscoverExternalOptions;
        assert_eq!(
            receipts
                .lookup(&changed.receipt().unwrap())
                .unwrap_err()
                .kind,
            api::AgentApiErrorKind::Conflict
        );
        assert_eq!(receipts.lookup(&outcome.receipt), Ok(Some(outcome)));

        let mut failed = completed(&operation(2, 2));
        failed.result = Err(api::AgentApiError::rejected("configuration unavailable"));
        receipts.insert(failed.clone());
        assert_eq!(receipts.lookup(&failed.receipt), Ok(Some(failed)));
    }

    #[test]
    fn receipt_eviction_remains_bounded_and_rejects_old_retries_after_rollover() {
        let mut receipts = SessionOperationReceipts::default();
        for id in 0..1000 {
            let outcome = completed(&operation(id, id as u64));
            assert_eq!(receipts.lookup(&outcome.receipt), Ok(None));
            receipts.insert(outcome);
            assert!(receipts.outcomes.len() <= SessionOperationReceipts::CAPACITY);
        }
        let continuation = crate::AgentSessionContinuationState {
            version: crate::AgentSessionContinuationState::VERSION,
            ready: false,
            operation_outcomes: receipts,
            admission_failures: Vec::new(),
            pending_execution_cancels: Default::default(),
            pending_command_stops: Default::default(),
        };
        let restored: crate::AgentSessionContinuationState =
            serde_json::from_slice(&serde_json::to_vec(&continuation).unwrap()).unwrap();
        let receipts = restored.operation_outcomes;
        assert_eq!(receipts.outcomes.len(), SessionOperationReceipts::CAPACITY);
        let old = operation(0, 0).receipt().unwrap();
        assert_eq!(
            receipts.lookup(&old).unwrap_err().kind,
            api::AgentApiErrorKind::Conflict
        );
        let recent = completed(&operation(999, 999));
        assert_eq!(receipts.lookup(&recent.receipt), Ok(Some(recent)));
        // A delayed request inside the retired time range must also not execute.
        assert_eq!(
            receipts
                .lookup(&operation(2000, 1).receipt().unwrap())
                .unwrap_err()
                .kind,
            api::AgentApiErrorKind::Conflict
        );
    }

    #[test]
    fn eviction_retires_equal_timestamps_together() {
        let mut receipts = SessionOperationReceipts::default();
        for id in 0..=SessionOperationReceipts::CAPACITY {
            receipts.insert(completed(&operation(id, 10)));
        }
        assert!(receipts.outcomes.is_empty());
        assert_eq!(
            receipts
                .lookup(&operation(0, 10).receipt().unwrap())
                .unwrap_err()
                .kind,
            api::AgentApiErrorKind::Conflict
        );
        assert_eq!(
            receipts.lookup(&operation(1000, 11).receipt().unwrap()),
            Ok(None)
        );
    }

    #[test]
    fn receipts_do_not_retain_payloads() {
        let mut request = operation(1, 1);
        request.operation = SessionOperation::ConfigureExternal {
            options: BTreeMap::from([(
                "prompt".into(),
                harness::external::ExternalConfigValue::String("large option".repeat(10_000)),
            )]),
            expected_revision: None,
        };
        let mut receipts = SessionOperationReceipts::default();
        receipts.insert(completed(&request));
        let encoded = serde_json::to_string(&receipts).unwrap();
        assert!(encoded.len() < 1024);
        assert!(!encoded.contains("large option"));
        assert_eq!(
            request.receipt().unwrap(),
            request.clone().receipt().unwrap()
        );
    }

    #[test]
    fn toolset_reconcile_patch_preserves_declared_remote_mcp_tools() {
        let remote_tool_id = ToolId::new("mcp_crm");
        let old_tool_id = ToolId::new("old_tool");
        let new_tool_id = ToolId::new("new_tool");
        let active = BTreeMap::from([
            (
                remote_tool_id.clone(),
                test_remote_mcp_tool(remote_tool_id.clone()),
            ),
            (old_tool_id.clone(), test_function_tool(old_tool_id.clone())),
        ]);
        let mut desired =
            BTreeMap::from([(new_tool_id.clone(), test_function_tool(new_tool_id.clone()))]);
        let desired_mcp = BTreeMap::from([(
            remote_tool_id.clone(),
            test_remote_mcp_tool(remote_tool_id.clone()),
        )]);

        desired.extend(desired_mcp);
        let patch = session_toolset_patch(&active, &desired);
        let tools = patch.apply_to(&active).expect("apply reconcile patch");

        assert!(tools.contains_key(&remote_tool_id));
        assert!(!tools.contains_key(&old_tool_id));
        assert!(tools.contains_key(&new_tool_id));
        assert_eq!(patch.upsert.len(), 1);
        assert_eq!(patch.remove, vec![old_tool_id]);
        assert!(session_toolset_patch(&tools, &desired).is_empty());
    }

    #[test]
    fn toolset_reconcile_patch_removes_undeclared_remote_mcp_tools() {
        let remote_tool_id = ToolId::new("mcp_crm");
        let active = BTreeMap::from([(
            remote_tool_id.clone(),
            test_remote_mcp_tool(remote_tool_id.clone()),
        )]);

        let patch = session_toolset_patch(&active, &BTreeMap::new());
        let tools = patch.apply_to(&active).expect("apply reconcile patch");

        assert!(!tools.contains_key(&remote_tool_id));
    }

    #[test]
    fn toolset_reconcile_patch_tracks_every_mcp_policy_transition() {
        let remote_tool_id = ToolId::new("mcp_crm");
        let find_tool_id = ToolId::new("mcp_find_tools");
        let call_tool_id = ToolId::new("mcp_call");

        let mut inject_all = test_remote_mcp_tool(remote_tool_id.clone());
        let harness::ToolKind::RemoteMcp(spec) = &mut inject_all.kind else {
            unreachable!("test helper must produce a remote MCP tool");
        };
        spec.execution = harness::RemoteMcpExecution::Runtime;
        let mut active = BTreeMap::from([(remote_tool_id.clone(), inject_all)]);

        let mut search_selected = test_remote_mcp_tool(remote_tool_id.clone());
        let harness::ToolKind::RemoteMcp(spec) = &mut search_selected.kind else {
            unreachable!("test helper must produce a remote MCP tool");
        };
        spec.record_revision = 2;
        spec.execution = harness::RemoteMcpExecution::Runtime;
        spec.exposure = harness::RemoteMcpExposure::Search;
        spec.allowed_tools = Some(vec!["lookup_customer".to_owned()]);
        let desired = BTreeMap::from([
            (remote_tool_id.clone(), search_selected),
            (
                find_tool_id.clone(),
                test_function_tool(find_tool_id.clone()),
            ),
            (
                call_tool_id.clone(),
                test_function_tool(call_tool_id.clone()),
            ),
        ]);
        active = session_toolset_patch(&active, &desired)
            .apply_to(&active)
            .expect("switch inject-all to search-selected");
        assert!(active.contains_key(&find_tool_id));
        assert!(active.contains_key(&call_tool_id));
        let harness::ToolKind::RemoteMcp(spec) = &active[&remote_tool_id].kind else {
            panic!("expected remote MCP tool");
        };
        assert_eq!(spec.exposure, harness::RemoteMcpExposure::Search);
        assert_eq!(spec.allowed_tools, Some(vec!["lookup_customer".to_owned()]));

        let mut search_other_selection = active[&remote_tool_id].clone();
        let harness::ToolKind::RemoteMcp(spec) = &mut search_other_selection.kind else {
            unreachable!("expected remote MCP tool");
        };
        spec.record_revision = 3;
        spec.allowed_tools = Some(vec!["create_customer".to_owned()]);
        let desired = BTreeMap::from([
            (remote_tool_id.clone(), search_other_selection),
            (find_tool_id.clone(), active[&find_tool_id].clone()),
            (call_tool_id.clone(), active[&call_tool_id].clone()),
        ]);
        active = session_toolset_patch(&active, &desired)
            .apply_to(&active)
            .expect("change selected search tools");
        let harness::ToolKind::RemoteMcp(spec) = &active[&remote_tool_id].kind else {
            panic!("expected remote MCP tool");
        };
        assert_eq!(spec.allowed_tools, Some(vec!["create_customer".to_owned()]));

        let mut inject_selected = active[&remote_tool_id].clone();
        let harness::ToolKind::RemoteMcp(spec) = &mut inject_selected.kind else {
            unreachable!("expected remote MCP tool");
        };
        spec.record_revision = 4;
        spec.exposure = harness::RemoteMcpExposure::Inject;
        let desired = BTreeMap::from([(remote_tool_id.clone(), inject_selected)]);
        active = session_toolset_patch(&active, &desired)
            .apply_to(&active)
            .expect("switch search to inject-selected");
        assert!(!active.contains_key(&find_tool_id));
        assert!(!active.contains_key(&call_tool_id));

        let mut inject_all = active[&remote_tool_id].clone();
        let harness::ToolKind::RemoteMcp(spec) = &mut inject_all.kind else {
            unreachable!("expected remote MCP tool");
        };
        spec.record_revision = 5;
        spec.allowed_tools = None;
        let desired = BTreeMap::from([(remote_tool_id.clone(), inject_all)]);
        active = session_toolset_patch(&active, &desired)
            .apply_to(&active)
            .expect("switch inject-selected to inject-all");
        let harness::ToolKind::RemoteMcp(spec) = &active[&remote_tool_id].kind else {
            panic!("expected remote MCP tool");
        };
        assert_eq!(spec.exposure, harness::RemoteMcpExposure::Inject);
        assert_eq!(spec.allowed_tools, None);
    }

    fn test_remote_mcp_tool(tool_id: ToolId) -> harness::ToolSpec {
        harness::ToolSpec {
            id: tool_id,
            execution: Default::default(),
            kind: harness::ToolKind::RemoteMcp(harness::RemoteMcpToolSpec {
                environment: None,
                server_id: "crm".to_owned(),
                record_revision: 1,
                server_label: "crm".to_owned(),
                description_ref: None,
                allowed_tools: None,
                execution: harness::RemoteMcpExecution::Provider,
                exposure: harness::RemoteMcpExposure::Inject,
                approval: harness::RemoteMcpApprovalPolicy::Never,
                defer_loading: None,
            }),
            parallelism: harness::ToolParallelism::ParallelSafe,
        }
    }

    fn test_function_tool(tool_id: ToolId) -> harness::ToolSpec {
        harness::ToolSpec {
            id: tool_id,
            execution: Default::default(),
            kind: harness::ToolKind::Function(harness::FunctionToolSpec {
                description_ref: None,
                input_schema_ref: BlobRef::from_bytes(b"schema"),
                output_schema_ref: None,
                strict: Some(true),
                provider_options_ref: None,
            }),
            parallelism: harness::ToolParallelism::Exclusive,
        }
    }
}
