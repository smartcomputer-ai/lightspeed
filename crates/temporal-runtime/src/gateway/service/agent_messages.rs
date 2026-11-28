use harness::{
    ToolInvocationCallRequest,
    storage::{SessionEngine, SessionLifecycleStatus, SessionRecord, SubagentOriginAgent},
};
use tools::agent_message::{AgentMessageDelivery, AgentMessageOutput};

use super::*;

impl GatewayAgentApi {
    /// The admitted tool call supplies the sender and its pinned grant. The
    /// store supplies the immutable relationship, independently of model input.
    pub(crate) async fn send_agent_message(
        &self,
        request: &ToolInvocationCallRequest,
        to: &str,
        text: &str,
    ) -> Result<AgentMessageOutput, AgentApiError> {
        let sender = self.load_session_record(&request.session_id).await?;
        if sender.engine != SessionEngine::Core {
            return Err(AgentApiError::new(
                AgentApiErrorKind::SessionCapabilityUnavailable,
                "only native Lightspeed sessions can send agent messages",
            ));
        }
        let upward = to == "parent";
        let recipient_id = if upward {
            sender
                .origin
                .as_ref()
                .ok_or_else(outside_relationship)?
                .parent_session_id
                .clone()
        } else {
            SessionId::try_new(to).map_err(|_| outside_relationship())?
        };
        let recipient = self
            .store
            .load_session(&recipient_id)
            .await
            .map_err(map_session_store_error)?
            .ok_or_else(outside_relationship)?;
        let owner = message_owner(&sender, &recipient, upward)?;
        let delivery = match recipient.engine {
            SessionEngine::Core => AgentMessageDelivery::NextModelStep,
            SessionEngine::External => AgentMessageDelivery::NextPrompt,
        };
        let receipt = AgentMessageOutput {
            session_id: recipient_id.to_string(),
            delivery,
        };

        let key = message_key(request);
        let body = format!(
            "Message from agent {} (run {}):\n{text}",
            sender.session_id, request.run_id
        );
        let mut entry = input::user_message_input(BlobRef::from_bytes(body.as_bytes()));
        entry.origin = Some(format!("agent:{}", sender.session_id));

        // Snapshot before consulting the immutable receipt. An admission based
        // on this revision cannot race past another delivery and its compaction.
        let after_seq = recipient
            .head
            .as_ref()
            .map_or(0, |position| position.seq.as_u64());
        if self
            .agent_message_applied(&recipient_id, &key, &entry, 0)
            .await?
        {
            return Ok(receipt);
        }
        if sender.lifecycle_status != SessionLifecycleStatus::Open {
            return Err(AgentApiError::rejected("agent message sender is not open"));
        }
        if recipient.lifecycle_status != SessionLifecycleStatus::Open || recipient.head.is_none() {
            return Err(AgentApiError::rejected(
                "agent message recipient is not open",
            ));
        }
        let owner_record = if owner == &recipient_id {
            recipient.clone()
        } else if owner == &sender.session_id {
            sender.clone()
        } else {
            self.load_session_record(owner).await?
        };
        let owner_state = self.load_core_state(owner_record).await?.state;
        if owner_state.lifecycle.status != CoreAgentStatus::Open {
            return Err(AgentApiError::rejected("agent message parent is not open"));
        }
        let features = owner_state.lifecycle.config.as_ref().map(|c| &c.features);
        for child in [&sender, &recipient]
            .into_iter()
            .filter(|s| &s.session_id != owner)
        {
            let binding = &child
                .origin
                .as_ref()
                .ok_or_else(outside_relationship)?
                .agent;
            require_binding(
                binding,
                features.and_then(|f| f.subagents.as_ref()),
                features.and_then(|f| f.environments.as_ref()),
            )?;
            if owner == &sender.session_id {
                require_binding(
                    binding,
                    request.subagents_policy.as_ref(),
                    request.environment_policy.as_ref(),
                )?;
            }
        }

        self.store
            .put_bytes(body.into_bytes())
            .await
            .map_err(map_blob_store_error)?;
        let revision = if owner == &recipient_id {
            owner_state.context.revision
        } else {
            self.message_revision(&recipient).await?
        };
        if let Err(error) = self
            .append_agent_message(&recipient_id, revision, &key, &entry, after_seq)
            .await
            && !self
                .agent_message_applied(&recipient_id, &key, &entry, after_seq)
                .await?
        {
            // A session can close between its commit and our workflow query.
            return Err(error);
        }
        Ok(receipt)
    }

    async fn message_revision(&self, record: &SessionRecord) -> Result<u64, AgentApiError> {
        Ok(match record.engine {
            SessionEngine::Core => {
                self.load_core_state(record.clone())
                    .await?
                    .state
                    .context
                    .revision
            }
            SessionEngine::External => record
                .head
                .as_ref()
                .map_or(0, |position| position.seq.as_u64()),
        })
    }

    async fn agent_message_applied(
        &self,
        session_id: &SessionId,
        key: &ContextEntryKey,
        entry: &ContextEntryInput,
        after_seq: u64,
    ) -> Result<bool, AgentApiError> {
        match self
            .store
            .first_applied_context_content(session_id, key, after_seq)
            .await
            .map_err(map_session_store_error)?
        {
            None => Ok(false),
            Some(content) if content == entry.content.content_ref => Ok(true),
            Some(_) => Err(AgentApiError::conflict(
                "agent message invocation already delivered different text",
            )),
        }
    }

    async fn append_agent_message(
        &self,
        session_id: &SessionId,
        mut revision: u64,
        key: &ContextEntryKey,
        entry: &ContextEntryInput,
        after_seq: u64,
    ) -> Result<(), AgentApiError> {
        let mut changes = self.store.changes().subscribe(
            self.universe_id(),
            store_pg::changes::ChangeKind::Session,
            session_id.as_str(),
        );
        let started = Instant::now();
        let mut pending: Option<String> = None;
        loop {
            if self
                .agent_message_applied(session_id, key, entry, after_seq)
                .await?
            {
                return Ok(());
            }
            if started.elapsed() >= self.operation_timeout {
                return Err(AgentApiError::operation_pending(
                    "agent message delivery is still pending",
                ));
            }
            if let Some(token) = &pending {
                if let Some(status) = self.query_status_optional(session_id).await? {
                    if let Some(rejection) = workflow::admission_failure(&status, token)
                        .and_then(|failure| failure.rejection.as_ref())
                    {
                        match rejection.kind {
                            harness::CommandRejectionKind::RevisionConflict => {
                                revision = self
                                    .message_revision(&self.load_session_record(session_id).await?)
                                    .await?;
                                pending = None;
                                continue;
                            }
                            harness::CommandRejectionKind::ActiveWork => {
                                return Err(AgentApiError::operation_pending(
                                    "agent message delivery is waiting for recipient compaction",
                                ));
                            }
                            _ => {}
                        }
                    }
                    check_command_status(&status, token)?;
                } else {
                    return Err(self
                        .classify_workflow_interaction_not_found(session_id)
                        .await);
                }
            } else {
                pending = Some(
                    self.submit_core_command(
                        session_id,
                        CoreAgentCommand::UpsertContext {
                            expected_revision: Some(revision),
                            key: key.clone(),
                            entry: entry.clone(),
                        },
                    )
                    .await?,
                );
                continue;
            }
            store_pg::changes::wait_for_change(&mut changes, self.poll_interval).await;
        }
    }
}

/// The parent that granted the relationship. Session IDs supplied by the model
/// are addresses only. Both endpoints are checked against durable origins.
fn message_owner<'a>(
    sender: &'a SessionRecord,
    recipient: &'a SessionRecord,
    upward: bool,
) -> Result<&'a SessionId, AgentApiError> {
    if sender.session_id != recipient.session_id {
        let sender_parent = sender.origin.as_ref().map(|o| &o.parent_session_id);
        let recipient_parent = recipient.origin.as_ref().map(|o| &o.parent_session_id);
        if upward && sender_parent == Some(&recipient.session_id) {
            return Ok(&recipient.session_id);
        }
        if !upward
            && let Some(parent) = recipient_parent
            && (*parent == sender.session_id || sender_parent == Some(parent))
        {
            return Ok(parent);
        }
    }
    Err(outside_relationship())
}

fn outside_relationship() -> AgentApiError {
    AgentApiError::rejected(
        "agent messages can only address parent or an open direct child or sibling by session ID",
    )
}

fn require_binding(
    binding: &SubagentOriginAgent,
    grant: Option<&harness::SubagentsFeature>,
    environments: Option<&harness::EnvironmentsFeature>,
) -> Result<(), AgentApiError> {
    if grant.is_some_and(|grant| binding.permitted_by(grant, environments)) {
        Ok(())
    } else {
        Err(AgentApiError::rejected(
            "child's delegate binding is no longer granted",
        ))
    }
}

fn message_key(request: &ToolInvocationCallRequest) -> ContextEntryKey {
    let identity = serde_json::to_vec(&(
        &request.session_id,
        request.run_id,
        request.turn_id,
        request.batch_id,
        &request.call.call_id,
    ))
    .expect("typed tool call identity serializes");
    let digest = BlobRef::from_bytes(&identity);
    ContextEntryKey::new(format!(
        "runtime.agent_message.{}",
        &digest.as_str()["sha256:".len()..]
    ))
}
