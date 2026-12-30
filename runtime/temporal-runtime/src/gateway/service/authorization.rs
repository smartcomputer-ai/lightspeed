//! Shared-service admission. Every handler authorizes by its method name:
//! a request must address this universe; internal work for a bot or a delegated session is held to
//! the controller rules, from the target's own row. Deciding what
//! a person may do belongs to whoever asserts actors.
pub(crate) use super::controller::ControllerContext;
use super::controller::authorize_controller;
use super::*;
use crate::gateway::request_context::RequestContext;
use store_pg::ResourceAccess;

tokio::task_local! {
    static CONTROLLER: ControllerContext;
}

pub(crate) async fn with_controller_authority<F: Future>(
    authority: ControllerContext,
    future: F,
) -> F::Output {
    CONTROLLER.scope(authority, future).await
}

/// Only the authority performing this write can establish name provenance.
/// A controller takes precedence over any surrounding request.
pub(super) fn session_name_source(
    name: Option<&str>,
) -> Option<harness::storage::DisplayNameSource> {
    use harness::storage::DisplayNameSource;
    name?;
    if let Ok(source) = CONTROLLER.try_with(|controller| match &controller.actor {
        ResourceRef::Bot(_) => Some(DisplayNameSource::System),
        ResourceRef::Session(_) => Some(DisplayNameSource::Agent),
        _ => None,
    }) {
        return source;
    }
    let caller = crate::gateway::request_context::request_context().ok()?;
    let actor = caller.actor.as_deref()?;
    // Platform also forwards service and deployment principals.
    (caller.token_name.as_deref() == Some("platform")
        && !actor.trim().is_empty()
        && !actor.starts_with("serviceUser:")
        && !actor.starts_with("deploymentWorkload:"))
    .then_some(DisplayNameSource::User)
}

fn denied() -> AgentApiError {
    AgentApiError::forbidden()
}
fn access_error(error: store_pg::AccessStoreError) -> AgentApiError {
    AgentApiError::internal(error.to_string())
}

impl GatewayAgentApi {
    /// Cascade deletion checks every session of the retention tree.
    pub(super) async fn authorize_session_subtree(
        &self,
        session: &str,
        method: &str,
    ) -> Result<(), AgentApiError> {
        let ids = self
            .access_store()
            .session_deletion_targets(self.universe_id(), session)
            .await
            .map_err(access_error)?;
        for id in ids {
            self.authorize_method(method, Some(ResourceRef::Session(id)))
                .await?;
        }
        Ok(())
    }

    pub(super) async fn may_control_session(
        &self,
        session: &SessionId,
    ) -> Result<bool, AgentApiError> {
        self.permitted(
            MethodAccess::Universe(UniverseAction::ControlSession),
            Some(&ResourceRef::Session(session.as_str().to_owned())),
        )
        .await
    }

    /// A bot's poll trigger leases exactly the credential its admitted
    /// configuration names, under the bot's own controller authority.
    pub(crate) async fn lease_bot_poll_credential(
        &self,
        params: CredentialLeaseParams,
    ) -> Result<CredentialLeaseResponse, AgentApiError> {
        use ::bots::BotTriggerStore as _;
        let authority = CONTROLLER.try_with(Clone::clone).map_err(|_| denied())?;
        let ResourceRef::Bot(ref id) = authority.actor else {
            return Err(denied());
        };
        if authority.universe_id != self.universe_id() {
            return Err(denied());
        }
        let bot_id = api::BotId::try_new(id.clone()).map_err(|_| denied())?;
        let triggers = self
            .store
            .list_bot_triggers(&bot_id)
            .await
            .map_err(crate::bots::map_bot_error)?;
        let configured = triggers.iter().any(|trigger| {
            matches!(&trigger.document.spec,
            BotTriggerSpec::Poll { source: PollSource::Http { auth: Some(auth), .. }, .. }
            if auth.credential_id == params.credential_id && auth.audience == params.audience)
        });
        if !configured {
            return Err(denied());
        }
        self.lease_credential_token(params).await
    }

    /// A controller context for an actor that exists: a bot is its own
    /// root; a delegated session follows its root.
    async fn controller_context(
        &self,
        actor: ResourceRef,
        cause: String,
    ) -> Result<ControllerContext, AgentApiError> {
        let access = self.target_access(&actor).await?.ok_or_else(denied)?;
        Ok(ControllerContext {
            universe_id: self.universe_id(),
            actor,
            root: access.root,
            cause,
            asked_by: None,
        })
    }

    /// Only the worker adapter constructs this authority. Bind it to the
    /// Temporal controller identity, not a session's display metadata.
    pub(crate) async fn bot_activity_authority(
        &self,
        workflow_id: &str,
        requested_bot: Option<&api::BotId>,
    ) -> Result<ControllerContext, AgentApiError> {
        let prefix = format!("{}/bot-", self.universe_id());
        let id = if let Some(id) = workflow_id.strip_prefix(&prefix) {
            let id = api::BotId::try_new(id.to_owned()).map_err(|_| denied())?;
            if requested_bot.is_some_and(|requested| requested != &id) {
                return Err(denied());
            }
            id
        } else {
            let id = requested_bot.ok_or_else(denied)?;
            if !workflow_id.starts_with(&format!("{}/botfire-{}-", self.universe_id(), id)) {
                return Err(denied());
            }
            id.clone()
        };
        self.controller_context(
            ResourceRef::Bot(id.as_str().to_owned()),
            workflow_id.to_owned(),
        )
        .await
    }

    /// Authority of a delegated child over itself. The delegation service
    /// has already bound the child to its admitted parent invocation; this
    /// only confirms the session was created as a delegation, which only the
    /// runtime does. `asked_by` is the parent's run, if its agent asked for this.
    pub(crate) async fn delegated_session_authority(
        &self,
        session: &SessionId,
        asked_by: Option<(SessionId, RunId)>,
    ) -> Result<ControllerContext, AgentApiError> {
        let access = self
            .access_store()
            .session_access(self.universe_id(), session.as_str())
            .await
            .map_err(access_error)?
            .filter(|access| access.parent.is_some())
            .ok_or_else(denied)?;
        Ok(ControllerContext {
            universe_id: self.universe_id(),
            cause: format!("delegated session {session}"),
            actor: access.resource,
            root: access.root,
            asked_by,
        })
    }

    /// Authority of a session whose agent calls a tool. It reads its own root and what is
    /// shared, and controls itself and its children.
    pub(super) async fn agent_authority(
        &self,
        session: &SessionId,
        run_id: RunId,
    ) -> Result<ControllerContext, AgentApiError> {
        let context = self
            .controller_context(
                ResourceRef::Session(session.to_string()),
                format!("agent of session {session}"),
            )
            .await?;
        Ok(ControllerContext {
            asked_by: Some((session.clone(), run_id)),
            ..context
        })
    }

    pub(crate) fn access_store(&self) -> store_pg::PgAccessStore {
        store_pg::PgAccessStore::new(self.store.pool().clone())
            .with_changes(self.store.changes().clone())
    }

    /// The caller's context, which must address this universe-bound service.
    pub(super) fn caller(&self) -> Result<RequestContext, AgentApiError> {
        let context = crate::gateway::request_context::request_context()?;
        if context.scope
            != (AccessScope::Universe {
                universe_id: self.universe_id(),
            })
        {
            return Err(denied());
        }
        Ok(context)
    }

    /// The access facts of a target: a session's or bot's from its row
    /// (`None` when it does not exist); any other resource belongs to the
    /// universe.
    pub(super) async fn target_access(
        &self,
        target: &ResourceRef,
    ) -> Result<Option<ResourceAccess>, AgentApiError> {
        let store = self.access_store();
        match target {
            ResourceRef::Session(id) => store.session_access(self.universe_id(), id).await,
            ResourceRef::Bot(id) => store.bot_access(self.universe_id(), id).await,
            other => Ok(Some(ResourceAccess::shared(other.clone(), None))),
        }
        .map_err(access_error)
    }

    /// A bot may finish rotating one of its own sessions after its row was
    /// removed. With no row, ordinary session/close cannot establish control.
    /// Stop the orphaned workflow before the controller advances generation.
    pub(crate) async fn retire_missing_owned_bot_session(
        &self,
        session_id: &str,
    ) -> Result<bool, AgentApiError> {
        let Some(controller) = self.current_controller() else {
            return Ok(false);
        };
        let ResourceRef::Bot(bot_id) = controller.actor else {
            return Ok(false);
        };
        let bot_id = api::BotId::try_new(bot_id).map_err(|_| denied())?;
        if !::bots::ids::is_bot_session(&bot_id, session_id) {
            return Ok(false);
        }
        let missing = self
            .access_store()
            .session_access(self.universe_id(), session_id)
            .await
            .map_err(access_error)?
            .is_none();
        if !missing {
            return Ok(false);
        }
        let session_id = SessionId::try_new(session_id.to_owned()).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid session id: {error}"))
        })?;
        let handle = self.workflow_handle(&session_id);
        match handle.describe(WorkflowDescribeOptions::default()).await {
            Ok(description) if description.status() != WorkflowExecutionStatus::Running => {}
            Ok(_) => match handle
                .terminate(
                    WorkflowTerminateOptions::builder()
                        .reason("bot session row was removed before reset")
                        .build(),
                )
                .await
            {
                Ok(_) | Err(WorkflowInteractionError::NotFound(_)) => {}
                Err(error) => return Err(map_workflow_interaction_error(error)),
            },
            Err(WorkflowInteractionError::NotFound(_)) => {}
            Err(error) => return Err(map_workflow_interaction_error(error)),
        }
        Ok(true)
    }

    /// The audience a session or bot view carries.
    pub(super) async fn access_summary(
        &self,
        resource: &ResourceRef,
    ) -> Result<ResourceAccessSummary, AgentApiError> {
        self.target_access(resource)
            .await?
            .map(|access| access.audience)
            .ok_or_else(|| not_found(resource))
    }

    /// The internal controller this request runs as, if any.
    pub(super) fn current_controller(&self) -> Option<ControllerContext> {
        CONTROLLER.try_with(Clone::clone).ok()
    }

    /// What a list of sessions is narrowed to for the current work: the
    /// request's own filter, and for internal work shared work and its own
    /// root only.
    pub(super) fn access_filter(
        &self,
        mut requested: store_pg::AccessFilter,
    ) -> store_pg::AccessFilter {
        if let Some(controller) = self.current_controller() {
            requested.within_root = Some(controller.root);
        }
        requested
    }

    pub(crate) async fn authorize_method(
        &self,
        method: &str,
        resource: Option<ResourceRef>,
    ) -> Result<(), AgentApiError> {
        let requirement = api::method_access(method).ok_or_else(denied)?;
        self.authorize_requirement(method, requirement, resource)
            .await
    }

    /// Admit a request to this universe for `method` under `requirement`,
    /// which a vault method on the universe's own vault derives from its
    /// vault action.
    pub(crate) async fn authorize_requirement(
        &self,
        method: &str,
        requirement: MethodAccess,
        resource: Option<ResourceRef>,
    ) -> Result<(), AgentApiError> {
        let Some(controller) = self.current_controller() else {
            self.caller()?;
            return Ok(());
        };
        if self
            .permits_controller(&controller, requirement, resource.as_ref())
            .await?
        {
            return Ok(());
        }
        // A refusal of internal work is a runtime fault worth a log line.
        tracing::warn!(
            target: "temporal_runtime",
            %method,
            cause = %controller.cause,
            "internal controller was refused"
        );
        Err(denied())
    }

    /// Whether the current caller, request or internal controller, meets a
    /// requirement; handlers use it for rules beyond their method's own.
    pub(super) async fn permitted(
        &self,
        requirement: MethodAccess,
        target: Option<&ResourceRef>,
    ) -> Result<bool, AgentApiError> {
        match self.current_controller() {
            Some(controller) => Ok(self
                .permits_controller(&controller, requirement, target)
                .await?),
            None => self.caller().map(|_| true),
        }
    }

    /// Internal work's permission on a requirement. A session that does not
    /// exist yet is decided as no target, which is how a bot starting its
    /// session resolves.
    async fn permits_controller(
        &self,
        controller: &ControllerContext,
        requirement: MethodAccess,
        target: Option<&ResourceRef>,
    ) -> Result<bool, AgentApiError> {
        let MethodAccess::Universe(action) = requirement else {
            return Ok(false);
        };
        if controller.universe_id != self.universe_id() {
            return Ok(false);
        }
        let access = match target {
            Some(target) => self.target_access(target).await?,
            None => None,
        };
        Ok(authorize_controller(controller, action, access.as_ref()))
    }

    /// Who a change is attributed to: internal work names its controller; a
    /// request, its actor, else its token, else the local caller.
    pub(super) fn attribution(&self) -> Result<Attribution, AgentApiError> {
        Ok(match self.current_controller() {
            Some(ControllerContext {
                asked_by: Some((session_id, run_id)),
                ..
            }) => Attribution::Session {
                session_id: session_id.to_string(),
                run_id: api_run_id(run_id),
            },
            Some(controller) => Attribution::Internal {
                component: controller.actor.kind().into(),
                cause: controller.cause,
            },
            None => self.caller()?.attribution(),
        })
    }

    /// The attribution as harness commands record it.
    pub(super) fn requested_by(&self) -> Result<Option<harness::Attribution>, AgentApiError> {
        Ok(Some(recorded_attribution(self.attribution()?)))
    }

    /// Record who started a session, once its row exists. A request's root
    /// is unshared unless it asked otherwise; a bot's session belongs to the
    /// bot; a delegated child follows its root and is not stamped.
    pub(super) async fn record_session_creator(
        &self,
        session: &SessionId,
        visibility: Option<Visibility>,
    ) -> Result<(), AgentApiError> {
        match self.current_controller() {
            Some(controller) => match controller.actor {
                ResourceRef::Bot(bot) => {
                    self.access_store()
                        .stamp_bot_session(
                            self.universe_id(),
                            session.as_str(),
                            &Attribution::Internal {
                                component: "controller".into(),
                                cause: controller.cause,
                            },
                            &bot,
                        )
                        .await
                }
                _ => Ok(()),
            },
            None => {
                self.access_store()
                    .stamp_session(
                        self.universe_id(),
                        session.as_str(),
                        &self.caller()?.attribution(),
                        Some(visibility.unwrap_or(Visibility::Restricted)),
                    )
                    .await
            }
        }
        .map_err(access_error)
    }

    /// Record who created a bot, once its row exists.
    pub(super) async fn record_bot_creator(&self, bot: &api::BotId) -> Result<(), AgentApiError> {
        let created_by = self.caller()?.attribution();
        self.access_store()
            .stamp_bot(self.universe_id(), bot.as_str(), &created_by)
            .await
            .map_err(access_error)
    }
}

/// A request's attribution in the shape session events record. The harness
/// keeps its own mirror of the public type so that the event log does not
/// depend on the API crate.
pub(super) fn recorded_attribution(attribution: Attribution) -> harness::Attribution {
    match attribution {
        Attribution::Actor { id } => harness::Attribution::Actor { id },
        Attribution::Token { name } => harness::Attribution::Token { name },
        Attribution::Local => harness::Attribution::Local,
        Attribution::Internal { component, cause } => {
            harness::Attribution::Internal { component, cause }
        }
        Attribution::Session { session_id, run_id } => {
            harness::Attribution::Session { session_id, run_id }
        }
    }
}

/// Every one of `resources` exists in `universe`, or the first missing one
/// is not found.
pub(crate) async fn require_resources(
    store: &store_pg::PgAccessStore,
    universe: uuid::Uuid,
    resources: &[ResourceRef],
) -> Result<(), AgentApiError> {
    for resource in resources {
        if !store
            .resource_exists(universe, resource)
            .await
            .map_err(access_error)?
        {
            return Err(not_found(resource));
        }
    }
    Ok(())
}

/// A resource that does not exist: one text for every kind, naming only the
/// kind and the id that was supplied.
pub(crate) fn not_found(resource: &ResourceRef) -> AgentApiError {
    AgentApiError::not_found(format!("{} not found: {}", resource.label(), resource.id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn name_source_follows_the_writer_and_clears_with_the_name() {
        use crate::gateway::request_context::with_request_context;
        use harness::storage::DisplayNameSource::{Agent, System, User};
        let universe_id = uuid::Uuid::nil();
        let name = Some("Review");
        assert_eq!(session_name_source(name), None);
        for (token, actor, expected) in [
            (None, None, None),
            (Some("platform"), None, None),
            (Some("operator"), Some("alice"), None),
            (Some("platform"), Some("serviceUser:job"), None),
            (Some("platform"), Some("deploymentWorkload:job"), None),
            (Some("platform"), Some("alice"), Some(User)),
        ] {
            let context = RequestContext {
                scope: AccessScope::Universe { universe_id },
                token_name: token.map(String::from),
                actor: actor.map(String::from),
            };
            with_request_context(context, async {
                assert_eq!(session_name_source(name), expected);
                assert_eq!(session_name_source(None), None);
                for (actor, source) in [
                    (ResourceRef::Bot("triage".into()), System),
                    (ResourceRef::Session("parent".into()), Agent),
                ] {
                    let controller = ControllerContext {
                        universe_id,
                        root: actor.clone(),
                        actor,
                        cause: "test".into(),
                        asked_by: None,
                    };
                    with_controller_authority(controller, async {
                        assert_eq!(session_name_source(name), Some(source));
                        assert_eq!(session_name_source(None), None);
                    })
                    .await;
                }
            })
            .await;
        }
    }

    /// What a session event records for a request must read back, through
    /// the projection, as the attribution the request had.
    #[test]
    fn a_request_attribution_is_recorded_in_events_with_the_same_wire_shape() {
        for attribution in [
            Attribution::Actor {
                id: "user-1".into(),
            },
            Attribution::Token {
                name: "operator".into(),
            },
            Attribution::Local,
            Attribution::Internal {
                component: "controller".into(),
                cause: "bot".into(),
            },
            Attribution::Session {
                session_id: "parent".into(),
                run_id: "run_1".into(),
            },
        ] {
            assert_eq!(
                serde_json::to_value(recorded_attribution(attribution.clone())).unwrap(),
                serde_json::to_value(&attribution).unwrap()
            );
        }
        assert_eq!(
            recorded_attribution(Attribution::Token {
                name: "operator".into()
            }),
            harness::Attribution::Token {
                name: "operator".into()
            }
        );
    }
}
