use harness::{
    ToolInvocationCallRequest,
    storage::{SessionEngine, SessionLifecycleStatus, SessionRecord},
};
use tools::agent_message::{AgentMessageDelivery, AgentMessageOutput};

use super::*;

impl GatewayAgentApi {
    /// The admitted tool call supplies the sender and what it may reach. The store supplies
    /// how both are related, independently of model input.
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
        let recipient_id = if to == "parent" {
            sender
                .origin
                .as_ref()
                .ok_or_else(|| {
                    AgentApiError::rejected("nobody started you, so you have no parent")
                })?
                .parent_session_id
                .clone()
        } else {
            let mut id = to.to_owned();
            crate::model_handles::resolve_session(Some(&self.store), &mut id).await?;
            SessionId::try_new(id)
                .map_err(|_| AgentApiError::rejected("to must be `parent` or a session ID"))?
        };
        if recipient_id == sender.session_id {
            return Err(AgentApiError::rejected(
                "a message to yourself is not possible",
            ));
        }
        // A parent is always there, and the others as far as the sender sees them.
        let reaches_all = request
            .agents_policy
            .as_ref()
            .is_some_and(|agents| agents.reach.is_some());
        let recipient = self
            .visible_agent(&sender, reaches_all, &recipient_id)
            .await?;
        let delivery = match recipient.engine {
            SessionEngine::Core => AgentMessageDelivery::NextModelStep,
            SessionEngine::External => AgentMessageDelivery::NextPrompt,
        };
        let receipt = AgentMessageOutput {
            session_id: recipient_id.to_string(),
            delivery,
        };

        let key = message_key(request);
        let sender_handle = self
            .store
            .resource_handle(store_pg::HandleKind::Session, sender.session_id.as_str())
            .await
            .map_err(crate::model_handles::store_error)?;
        let message = |from: &str| {
            format!(
                "Message from agent {from} (run {}):\n{text}",
                request.run_id
            )
        };
        let body = message(&sender_handle);
        // A retry after an upgrade can find a receipt written with the full ID.
        let previous = BlobRef::from_bytes(message(sender.session_id.as_str()).as_bytes());
        let mut entry = input::user_message_input(BlobRef::from_bytes(body.as_bytes()));
        entry.origin = Some(format!("agent:{}", sender.session_id));

        // Snapshot before consulting the immutable receipt. An admission based
        // on this revision cannot race past another delivery and its compaction.
        let after_seq = recipient
            .head
            .as_ref()
            .map_or(0, |position| position.seq.as_u64());
        if self
            .agent_message_applied(&recipient_id, &key, &entry, &previous, 0)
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
        self.store
            .put_bytes(body.into_bytes())
            .await
            .map_err(map_blob_store_error)?;
        let revision = self.message_revision(&recipient).await?;
        if let Err(error) = self
            .append_agent_message(&recipient_id, revision, &key, &entry, &previous, after_seq)
            .await
            && !self
                .agent_message_applied(&recipient_id, &key, &entry, &previous, after_seq)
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
        previous: &BlobRef,
        after_seq: u64,
    ) -> Result<bool, AgentApiError> {
        match self
            .store
            .first_applied_context_content(session_id, key, after_seq)
            .await
            .map_err(map_session_store_error)?
        {
            None => Ok(false),
            Some(content) if content == entry.content.content_ref || &content == previous => {
                Ok(true)
            }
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
        previous: &BlobRef,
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
                .agent_message_applied(session_id, key, entry, previous, after_seq)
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
