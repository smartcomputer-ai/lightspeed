use super::*;

impl GatewayAgentApi {
    pub(super) async fn selectable_environment_for_session(
        &self,
        state: &harness::CoreAgentState,
        environment_id: &harness::EnvironmentId,
    ) -> Result<::environments::EnvironmentRecord, AgentApiError> {
        let feature = state
            .lifecycle
            .config
            .as_ref()
            .and_then(|config| config.features.environments.as_ref())
            .ok_or_else(|| {
                AgentApiError::rejected(
                    "environment activation requires the environments feature to be granted",
                )
            })?;
        if !feature.is_attached(environment_id.as_str()) {
            return Err(AgentApiError::rejected(format!(
                "environment {environment_id} is not attached to this session"
            )));
        }
        crate::environments::resolver::EnvironmentResolver::from_pg_store(self.store.clone())
            .selectable(environment_id)
            .await
            .map_err(map_environment_resolve_error)
    }

    pub(super) async fn wait_for_active_environment(
        &self,
        session_id: &SessionId,
        expected: Option<&harness::EnvironmentId>,
        correlation_token: &str,
    ) -> Result<(), AgentApiError> {
        let started = Instant::now();
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            session_id.as_str(),
        );
        loop {
            if started.elapsed() > self.operation_timeout {
                return Err(AgentApiError::operation_pending(format!(
                    "active environment has not changed yet and can still change: {session_id}"
                )));
            }
            if let Some(status) = self.query_status_optional(session_id).await? {
                check_command_status(&status, correlation_token)?;
            }
            let loaded = self.load_session_state(session_id).await?;
            if loaded.state.environment.active_environment_id.as_ref() == expected {
                return Ok(());
            }
            store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
        }
    }
}

pub(super) fn advertised_agents(
    capability: Option<environment_protocol::data::server::ServerCapabilities>,
) -> EnvironmentAgentListResponse {
    // The environment's agents are its `acp` servers. Its MCP servers are
    // not agents: a session offers them through its MCP configuration.
    let mut agents = Vec::new();
    let mut mcp_servers = Vec::new();
    for server in capability
        .into_iter()
        .flat_map(|capability| capability.servers)
    {
        match server.driver.as_str() {
            crate::environments::ACP_DRIVER => agents.push(EnvironmentAgentView {
                agent_id: server.name.into_string(),
                display_name: server.display_name.into_string(),
                driver: server.driver.into_string(),
            }),
            "mcp" => mcp_servers.push(api::EnvironmentMcpServerView {
                name: server.name.into_string(),
                display_name: server.display_name.into_string(),
            }),
            _ => {}
        }
    }
    EnvironmentAgentListResponse {
        agents,
        mcp_servers,
    }
}

/// One API mapping for resolver failures everywhere the gateway resolves an
/// environment on a caller's behalf. `NotReady` and `Unreachable` are typed
/// `environmentNotReady` so a wait is distinguishable from rejection: the
/// environment is provisioning, waking on its data route, its daemon is
/// reconnecting, or the dial failed without a typed refusal, and the
/// caller's correct move is retry-with-backoff, not failure.
pub(super) fn map_environment_resolve_error(
    error: crate::environments::resolver::EnvironmentResolveError,
) -> AgentApiError {
    use crate::environments::resolver::EnvironmentResolveError;
    match error {
        EnvironmentResolveError::Store(error) => map_environments_error(error),
        EnvironmentResolveError::NotReady {
            environment_id,
            reason,
            retry_after_ms,
            ..
        } => AgentApiError::environment_not_ready(format!(
            "environment {environment_id} is not ready ({reason}); retry after {retry_after_ms} ms"
        )),
        EnvironmentResolveError::Unreachable {
            environment_id,
            status,
        } => AgentApiError::environment_not_ready(format!(
            "environment {environment_id} is unreachable ({status}); retry with backoff"
        )),
        other => AgentApiError::rejected(other.to_string()),
    }
}

pub(super) fn activate_environment_command(
    environment_id: harness::EnvironmentId,
) -> CoreAgentCommand {
    CoreAgentCommand::SetActiveEnvironment { environment_id }
}

pub(super) fn deactivate_environment_command() -> CoreAgentCommand {
    CoreAgentCommand::ClearActiveEnvironment
}

#[cfg(test)]
mod tests {
    use api::AgentApiErrorKind;

    use super::map_environment_resolve_error;
    use crate::environments::resolver::EnvironmentResolveError;

    #[test]
    fn disabled_agent_capability_is_an_empty_catalog() {
        let nothing = super::advertised_agents(None);
        assert!(nothing.agents.is_empty() && nothing.mcp_servers.is_empty());
    }

    #[test]
    fn servers_are_listed_as_agents_or_mcp_servers_by_their_driver() {
        let capability = serde_json::from_value(serde_json::json!({
            "servers": [
                {"driver": "acp", "name": "codex", "displayName": "Codex"},
                {"driver": "mcp", "name": "browser", "displayName": "Browser"},
                // The same name under another driver is another server.
                {"driver": "mcp", "name": "codex", "displayName": "codex"},
                {"driver": "other", "name": "unknown", "displayName": "Unknown"},
            ],
            "tree": "posixProcessGroup",
            "termination": "gracefulThenKill",
        }))
        .expect("server capabilities");
        let listed = super::advertised_agents(Some(capability));
        assert_eq!(
            serde_json::to_value(listed).unwrap(),
            serde_json::json!({
                "agents": [{"agentId": "codex", "displayName": "Codex", "driver": "acp"}],
                "mcpServers": [
                    {"name": "browser", "displayName": "Browser"},
                    {"name": "codex", "displayName": "codex"},
                ],
            })
        );
    }

    #[test]
    fn an_unreachable_environment_is_not_ready_and_a_failed_one_is_rejected() {
        let unreachable = map_environment_resolve_error(EnvironmentResolveError::Unreachable {
            environment_id: "env-1".to_owned(),
            status: "connect refused".to_owned(),
        });
        assert_eq!(unreachable.kind, AgentApiErrorKind::EnvironmentNotReady);

        let failed = map_environment_resolve_error(EnvironmentResolveError::Failed {
            environment_id: "env-1".to_owned(),
            message: "boot failed".to_owned(),
        });
        assert_eq!(failed.kind, AgentApiErrorKind::Rejected);
    }
}
