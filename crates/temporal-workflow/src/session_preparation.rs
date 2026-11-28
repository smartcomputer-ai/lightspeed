//! Durable session preparation requests. These carry intent and references,
//! never credentials or provider transport payloads.
use harness::{
    CoreAgentState, SessionConfig, SessionId, ToolId, ToolSpec, WorkflowToolBinding,
    WorkflowToolDeclaration, WorkflowToolId,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const ACTIVE_ENVIRONMENT_CATALOG_KEY: &str = "runtime.catalog.active_environment";

/// Only the selected attachment's access and working directory scope its platform observation.
pub fn active_environment_platform_origin(
    feature: Option<&harness::EnvironmentsFeature>,
    selected: Option<&harness::EnvironmentId>,
) -> Option<String> {
    let attachment = feature?.attachment(selected?.as_str())?;
    let scope = serde_json::to_vec(&(
        &attachment.environment_id,
        attachment.access,
        &attachment.working_directory,
    ))
    .expect("environment platform scope is serializable");
    Some(format!(
        "runtime.environment.platform:{}",
        harness::BlobRef::from_bytes(&scope)
    ))
}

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

/// The workspaces and environments a session configuration attaches, in
/// document order and without repeats: what must exist in the universe when the
/// configuration is admitted. A snapshot attachment names immutable content, not
/// a resource, and is admitted as content instead. MCP servers are not here:
/// a catalog action must not stop a session already holding one, so resolving
/// the attachment decides what happens to a missing server.
pub fn attached_resources(features: &harness::FeaturesConfig) -> Vec<api::ResourceRef> {
    let workspaces = features
        .vfs
        .iter()
        .flat_map(|vfs| &vfs.workspaces)
        .filter_map(|attachment| match &attachment.target {
            harness::WorkspaceAttachmentTarget::Workspace { workspace_id } => {
                Some(api::ResourceRef::Workspace(workspace_id.clone()))
            }
            harness::WorkspaceAttachmentTarget::Snapshot { .. } => None,
        });
    let environments = features
        .environments
        .iter()
        .flat_map(|environments| &environments.environments)
        .map(|attachment| api::ResourceRef::Environment(attachment.environment_id.clone()));
    let mut resources = Vec::new();
    let delegate_environments = features
        .subagents
        .iter()
        .flat_map(|subagents| &subagents.external_agents)
        .map(|grant| api::ResourceRef::Environment(grant.environment_id.clone()));
    for resource in workspaces.chain(environments).chain(delegate_environments) {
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
    /// What the provider reports for `SessionToolsetRequest::input_capacity_model`.
    /// Absent when the request named none, or when discovery failed or has no figure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limit_tokens: Option<u32>,
    /// What the model is told about attached MCP servers left out of `tools`.
    /// Absent when every attachment resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_catalog: Option<harness::ContextEntryInput>,
}

/// A profile's instructions as a workflow carries them. Unlike the public document,
/// a borrowed blob is a typed ref, so the gateway's refresh of input blobs sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionProfileInstructions {
    Text { text: String },
    TextRef { blob_ref: harness::BlobRef },
}

/// The resolved profile is captured at submission so workflow retries do not
/// reread a mutable named profile. Configuration has already been translated
/// into the harness's provider-neutral document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionProfileIntent {
    pub config: Option<SessionConfig>,
    pub instructions: Option<SessionProfileInstructions>,
    /// The environment to activate when the session has none after the
    /// configuration is applied: the config's default attachment, or a
    /// creation-time override. Never overrides a live selection.
    pub environment: Option<harness::EnvironmentId>,
}

impl SessionProfileIntent {
    /// Only prepare a fill candidate when the proposed configuration will
    /// leave no active environment. An unused default may be unavailable
    /// without blocking an update that preserves the current selection.
    pub(crate) fn environment_to_prepare(
        &self,
        state: &CoreAgentState,
    ) -> Option<harness::EnvironmentId> {
        let config = self.config.as_ref().or(state.lifecycle.config.as_ref());
        let retains_active = state
            .environment
            .active_environment_id
            .as_ref()
            .is_some_and(|id| {
                config
                    .and_then(|config| config.features.environments.as_ref())
                    .is_some_and(|environments| environments.is_attached(id.as_str()))
            });
        if retains_active {
            None
        } else {
            self.environment.clone()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOperationRequest {
    pub operation_id: String,
    pub submitted_at_ms: u64,
    pub operation: SessionOperation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionOperation {
    Configure {
        config: SessionConfig,
        expected_revision: Option<u64>,
    },
    ApplyProfile {
        profile: SessionProfileIntent,
        expected_config_revision: Option<u64>,
        expected_tools_revision: Option<u64>,
    },
    RefreshContext,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOperationOutcome {
    pub receipt: SessionOperationReceipt,
    pub result: Result<api::ProfileApplySummary, api::AgentApiError>,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionProfilePreparationRequest {
    pub session_id: SessionId,
    pub instructions: Option<SessionProfileInstructions>,
    /// Candidate to fill an empty active pointer; must be attached in the
    /// source configuration and selectable in the registry.
    pub environment: Option<harness::EnvironmentId>,
    pub source: SessionToolsetSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionProfilePreparation {
    pub toolset: SessionToolsetPreparation,
    pub instructions: BTreeMap<harness::ContextEntryKey, harness::ContextEntryInput>,
    /// The validated fill candidate; applied only while nothing is active.
    pub environment_id: Option<harness::EnvironmentId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionToolsetRequest {
    pub source: SessionToolsetSource,
    pub validate_configuration: bool,
    /// The model whose reported input capacity a run needs. Only run preparation asks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_capacity_model: Option<harness::ModelSelection>,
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
    fn the_typed_walk_sees_borrowed_instructions_and_snapshot_attachments() {
        let instructions = BlobRef::from_bytes(b"instructions");
        let snapshot = BlobRef::from_bytes(b"snapshot");
        let mut config = crate::default_session_config(harness::ModelSelection {
            api_kind: harness::ProviderApiKind::OpenAiResponses,
            provider_id: "openai".into(),
            model: "test".into(),
        });
        config.features.vfs = Some(harness::VfsFeature {
            workspaces: vec![harness::WorkspaceAttachment {
                path: "/pinned".into(),
                target: harness::WorkspaceAttachmentTarget::Snapshot {
                    snapshot_ref: snapshot.clone(),
                },
                access: harness::WorkspaceAccess::Read,
            }],
            ..Default::default()
        });
        let request = SessionOperationRequest {
            operation_id: "prepare_1".into(),
            submitted_at_ms: 1,
            operation: SessionOperation::ApplyProfile {
                profile: SessionProfileIntent {
                    config: Some(config),
                    instructions: Some(SessionProfileInstructions::TextRef {
                        blob_ref: instructions.clone(),
                    }),
                    environment: None,
                },
                expected_config_revision: None,
                expected_tools_revision: None,
            },
        };
        assert_eq!(
            harness::storage::typed_blob_refs(&request).unwrap(),
            BTreeSet::from([instructions, snapshot])
        );
    }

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
                input_limit_tokens: None,
            }),
            correlation_token: Some(digest),
        };
        assert_eq!(
            harness::storage::typed_blob_refs(&vec![admission]).unwrap(),
            BTreeSet::new()
        );
    }

    #[test]
    fn profile_preparation_omits_unused_defaults_and_prepares_replacements() {
        let mut config = crate::default_session_config(harness::ModelSelection {
            api_kind: harness::ProviderApiKind::OpenAiResponses,
            provider_id: "openai".into(),
            model: "test".into(),
        });
        config.features.environments = Some(harness::EnvironmentsFeature {
            environments: ["active", "default"]
                .into_iter()
                .map(|id| harness::EnvironmentAttachment {
                    environment_id: id.into(),
                    default: id == "default",
                    access: harness::EnvironmentAccess::Read,
                    working_directory: None,
                })
                .collect(),
            ..Default::default()
        });
        let mut state = CoreAgentState::new();
        state.lifecycle.config = Some(config.clone());
        state.environment.active_environment_id = Some(harness::EnvironmentId::new("active"));
        let mut profile = SessionProfileIntent {
            config: Some(config),
            instructions: Some(SessionProfileInstructions::Text {
                text: "updated instructions".into(),
            }),
            environment: Some(harness::EnvironmentId::new("default")),
        };
        // The preparation activity receives no candidate, so it cannot try
        // to select a closed or missing default when the active item survives.
        assert_eq!(profile.environment_to_prepare(&state), None);
        let mut empty = state.clone();
        empty.environment.active_environment_id = None;
        assert_eq!(profile.environment_to_prepare(&empty), profile.environment);
        profile
            .config
            .as_mut()
            .unwrap()
            .features
            .environments
            .as_mut()
            .unwrap()
            .environments
            .retain(|attachment| attachment.default);
        assert_eq!(profile.environment_to_prepare(&state), profile.environment);

        profile.config = None;
        assert_eq!(profile.environment_to_prepare(&state), None);
        profile.environment = None;
        assert_eq!(profile.environment_to_prepare(&empty), None);
    }

    #[test]
    fn attached_resources_name_each_workspace_and_environment_once() {
        let features = harness::FeaturesConfig {
            vfs: Some(harness::VfsFeature {
                workspaces: vec![
                    harness::WorkspaceAttachment {
                        path: "/repo".into(),
                        target: harness::WorkspaceAttachmentTarget::Workspace {
                            workspace_id: "repo".into(),
                        },
                        access: harness::WorkspaceAccess::Edit,
                    },
                    harness::WorkspaceAttachment {
                        path: "/pinned".into(),
                        target: harness::WorkspaceAttachmentTarget::Snapshot {
                            snapshot_ref: harness::BlobRef::from_bytes(b"pinned"),
                        },
                        access: harness::WorkspaceAccess::Read,
                    },
                    harness::WorkspaceAttachment {
                        path: "/repo-again".into(),
                        target: harness::WorkspaceAttachmentTarget::Workspace {
                            workspace_id: "repo".into(),
                        },
                        access: harness::WorkspaceAccess::Read,
                    },
                ],
                ..Default::default()
            }),
            environments: Some(harness::EnvironmentsFeature {
                environments: vec![harness::EnvironmentAttachment {
                    environment_id: "prod-1".into(),
                    default: true,
                    access: harness::EnvironmentAccess::Read,
                    working_directory: None,
                }],
                ..Default::default()
            }),
            subagents: Some(harness::SubagentsFeature {
                external_agents: vec![harness::SubagentExternalConfig {
                    name: "reviewer".into(),
                    environment_id: "delegate-machine".into(),
                    agent_id: "codex".into(),
                }],
                ..Default::default()
            }),
            mcp: Some(harness::McpFeature {
                servers: vec![harness::McpServerAttachment {
                    server_id: "crm".into(),
                    tools: None,
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        // Snapshots are content, not resources; a workspace mounted twice
        // is one resource.
        assert_eq!(
            attached_resources(&features),
            vec![
                api::ResourceRef::Workspace("repo".into()),
                api::ResourceRef::Environment("prod-1".into()),
                api::ResourceRef::Environment("delegate-machine".into()),
            ]
        );
        assert!(attached_resources(&harness::FeaturesConfig::default()).is_empty());
    }

    fn operation(id: usize, submitted_at_ms: u64) -> SessionOperationRequest {
        SessionOperationRequest {
            operation_id: format!("operation_{id}"),
            submitted_at_ms,
            operation: SessionOperation::RefreshContext,
        }
    }

    fn completed(request: &SessionOperationRequest) -> SessionOperationOutcome {
        SessionOperationOutcome {
            receipt: request.receipt().unwrap(),
            result: Ok(api::ProfileApplySummary::default()),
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
        changed.operation = SessionOperation::ApplyProfile {
            profile: SessionProfileIntent {
                config: None,
                instructions: None,
                environment: None,
            },
            expected_config_revision: None,
            expected_tools_revision: None,
        };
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
    fn receipts_do_not_retain_profile_payloads() {
        let mut request = operation(1, 1);
        request.operation = SessionOperation::ApplyProfile {
            profile: SessionProfileIntent {
                config: None,
                instructions: Some(SessionProfileInstructions::Text {
                    text: "large profile content".repeat(10_000),
                }),
                environment: None,
            },
            expected_config_revision: None,
            expected_tools_revision: None,
        };
        let mut receipts = SessionOperationReceipts::default();
        receipts.insert(completed(&request));
        let encoded = serde_json::to_string(&receipts).unwrap();
        assert!(encoded.len() < 1024);
        assert!(!encoded.contains("large profile content"));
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
