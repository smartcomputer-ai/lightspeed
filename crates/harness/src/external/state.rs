//! Durable controller state of an external session, folded from its log.
//!
//! The session workflow applies every event it appends, and a restarted
//! workflow folds the stored log, so both always agree on what the log
//! records. Protocol correlation (the driver's request ids, pending steering
//! requests, delivery attempts) is not durable and is not part of this state.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use super::{ExternalConfigValue, ExternalEvent};
use crate::{
    Attribution, CommandRejection, InteractionField, RunSource, RunTerminalNotifyIntent,
    SessionPosition, SubmissionId,
};

/// The environment binding chosen when the session opened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalBinding {
    pub environment_id: String,
    pub agent_id: String,
    pub driver: String,
    pub cwd: Option<String>,
}

/// An open interaction and the run that raised it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalPendingInteraction {
    pub run_id: u64,
    pub blocking: bool,
    /// Detached forms need their fields to validate answers after a restart.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<InteractionField>,
}

/// An accepted run that has not reached a terminal event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalRunRecord {
    pub id: u64,
    pub submission_id: Option<SubmissionId>,
    pub source: RunSource,
    pub requested_by: Option<Attribution>,
    pub notify: Vec<RunTerminalNotifyIntent>,
    pub cancellation_requested: bool,
}

/// The most recently launched agent process. It stays recorded until it is
/// confirmed stopped, so a later start or cleanup can still stop it by id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalInstanceRecord {
    pub id: String,
    /// The controller gave up on this process. It may still be running.
    pub lost: Option<String>,
    /// This process opened or loaded the recorded conversation. Until it has,
    /// what it writes about the conversation is a replay of retained history.
    pub bound: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalSessionState {
    pub head: Option<SessionPosition>,
    pub binding: Option<ExternalBinding>,
    pub config_revision: u64,
    pub config_overrides: BTreeMap<String, ExternalConfigValue>,
    /// Highest accepted run id.
    pub next_run: u64,
    pub queued: VecDeque<ExternalRunRecord>,
    pub active: Option<ExternalRunRecord>,
    /// Number of agent processes launched; the next instance id derives from it.
    pub generation: u64,
    pub instance: Option<ExternalInstanceRecord>,
    /// The agent's own conversation id, loaded again by later processes.
    pub conversation: Option<String>,
    /// Whether the last negotiated agent advertised conversation loading.
    pub can_restore: bool,
    pub supports_steering: bool,
    /// Number of interactions recorded; interaction ids count from it.
    pub interactions: u64,
    /// Open interactions and the run that raised them.
    pub pending_interactions: BTreeMap<String, ExternalPendingInteraction>,
    /// Highest committed note and highest note assigned to a prompt dispatch.
    /// Note content stays in the session log.
    pub last_agent_message: u64,
    pub dispatched_agent_message: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatched_identity: Option<crate::BlobRef>,
    /// Set once the agent's conversation can no longer be loaded. Later runs
    /// are refused; the session stays readable and closable.
    pub conversation_lost: Option<String>,
    pub closed: bool,
}

impl ExternalSessionState {
    /// Apply one committed event at its log position.
    pub fn apply(&mut self, position: &SessionPosition, event: &ExternalEvent) {
        self.head = Some(position.clone());
        match event {
            ExternalEvent::Opened {
                environment_id,
                agent_id,
                driver,
                cwd,
            } => {
                self.binding = Some(ExternalBinding {
                    environment_id: environment_id.clone(),
                    agent_id: agent_id.clone(),
                    driver: driver.clone(),
                    cwd: cwd.clone(),
                });
            }
            ExternalEvent::ConfigChanged { revision, options } => {
                self.config_revision = *revision;
                self.config_overrides = options.clone();
            }
            ExternalEvent::AgentMessageAccepted { .. } => {
                self.last_agent_message = position.seq.as_u64();
            }
            ExternalEvent::CommandDispatched {
                agent_messages: Some(notes),
                ..
            } => {
                self.dispatched_agent_message = self.dispatched_agent_message.max(notes.through);
                if let Some(identity) = &notes.identity {
                    self.dispatched_identity = Some(identity.clone());
                }
            }
            ExternalEvent::RunAccepted {
                run_id,
                submission_id,
                source,
                requested_by,
                notify_on_terminal,
                ..
            } => {
                self.next_run = self.next_run.max(*run_id);
                self.queued.push_back(ExternalRunRecord {
                    id: *run_id,
                    submission_id: submission_id.clone(),
                    source: source.clone(),
                    requested_by: requested_by.clone(),
                    notify: notify_on_terminal.clone(),
                    cancellation_requested: false,
                });
            }
            ExternalEvent::RunStarted { run_id } => {
                if let Some(index) = self.queued.iter().position(|run| run.id == *run_id) {
                    self.active = self.queued.remove(index);
                }
            }
            ExternalEvent::CancellationRequested { run_id, .. } => {
                if let Some(run) = self.run_mut(*run_id) {
                    run.cancellation_requested = true;
                }
            }
            ExternalEvent::RunCompleted { run_id, .. }
            | ExternalEvent::RunCancelled { run_id }
            | ExternalEvent::RunFailed { run_id, .. }
            | ExternalEvent::RunInterrupted { run_id, .. } => {
                if self.active.as_ref().is_some_and(|run| run.id == *run_id) {
                    self.active = None;
                } else {
                    self.queued.retain(|run| run.id != *run_id);
                }
                // Blocking interactions end with their run; the rest stay open.
                self.pending_interactions
                    .retain(|_, pending| !pending.blocking || pending.run_id != *run_id);
            }
            ExternalEvent::InteractionRequested {
                run_id,
                interaction_id,
                blocking,
                fields,
                ..
            } => {
                self.interactions = self.interactions.saturating_add(1);
                self.pending_interactions.insert(
                    interaction_id.clone(),
                    ExternalPendingInteraction {
                        run_id: *run_id,
                        blocking: *blocking,
                        fields: if *blocking {
                            Vec::new()
                        } else {
                            fields.clone()
                        },
                    },
                );
            }
            ExternalEvent::InteractionResponded { interaction_id, .. }
            | ExternalEvent::InteractionExpired { interaction_id, .. } => {
                self.pending_interactions.remove(interaction_id);
            }
            ExternalEvent::InstanceStarted { instance_id } => {
                self.generation = self.generation.saturating_add(1);
                self.instance = Some(ExternalInstanceRecord {
                    id: instance_id.clone(),
                    lost: None,
                    bound: false,
                });
                self.supports_steering = false;
            }
            ExternalEvent::InstanceStopped { instance_id } => {
                if self.instance.as_ref().is_some_and(|i| &i.id == instance_id) {
                    self.instance = None;
                }
                self.supports_steering = false;
            }
            ExternalEvent::InstanceLost {
                instance_id,
                reason,
            } => {
                if let Some(instance) = self.instance.as_mut().filter(|i| &i.id == instance_id) {
                    instance.lost = Some(reason.clone());
                }
                self.supports_steering = false;
            }
            ExternalEvent::CapabilitiesNegotiated {
                load_session,
                supports_steering,
                ..
            } => {
                self.can_restore = *load_session;
                self.supports_steering = *supports_steering;
            }
            ExternalEvent::ConversationBound {
                instance_id,
                conversation_id,
                ..
            } => {
                self.conversation = Some(conversation_id.clone());
                if let Some(instance) = self.instance.as_mut().filter(|i| &i.id == instance_id) {
                    instance.bound = true;
                }
            }
            ExternalEvent::ConversationLost { reason } => {
                self.conversation_lost = Some(reason.clone());
            }
            ExternalEvent::Closed {} => self.closed = true,
            _ => {}
        }
    }

    /// An accepted run that has not ended, active or queued.
    pub fn run(&self, run_id: u64) -> Option<&ExternalRunRecord> {
        self.active
            .iter()
            .chain(self.queued.iter())
            .find(|run| run.id == run_id)
    }

    fn run_mut(&mut self, run_id: u64) -> Option<&mut ExternalRunRecord> {
        self.active
            .iter_mut()
            .chain(self.queued.iter_mut())
            .find(|run| run.id == run_id)
    }

    /// Open blocking interactions of one run.
    pub fn pending_interactions_of(&self, run_id: u64) -> impl Iterator<Item = &str> {
        self.pending_interactions
            .iter()
            .filter(move |(_, pending)| pending.blocking && pending.run_id == run_id)
            .map(|(id, _)| id.as_str())
    }

    /// The agent process the controller still drives.
    pub fn live_instance(&self) -> Option<&str> {
        self.instance
            .as_ref()
            .filter(|instance| instance.lost.is_none())
            .map(|instance| instance.id.as_str())
    }

    /// The sender of a note reads the recipient head before it looks for a
    /// keyed receipt. An intervening note can invalidate that read; agent
    /// output cannot.
    pub fn check_agent_message_head(&self, observed: u64) -> Result<(), CommandRejection> {
        let head = self.head.as_ref().map_or(0, |head| head.seq.as_u64());
        if (self.last_agent_message..=head).contains(&observed) {
            Ok(())
        } else {
            let revision = if observed > head {
                head
            } else {
                self.last_agent_message
            };
            Err(CommandRejection::context_revision_conflict(
                observed, revision,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EventSeq, external::ExternalAgentMessageDispatch};

    fn at(seq: u64) -> SessionPosition {
        SessionPosition {
            seq: EventSeq::new(seq),
        }
    }

    fn fold(events: &[ExternalEvent]) -> ExternalSessionState {
        let mut state = ExternalSessionState::default();
        for (index, event) in events.iter().enumerate() {
            state.apply(&at(index as u64 + 1), event);
        }
        state
    }

    fn accepted(run_id: u64) -> ExternalEvent {
        ExternalEvent::RunAccepted {
            steering_target: None,
            run_id,
            submission_id: Some(SubmissionId::new(format!("s{run_id}"))),
            source: RunSource::Input { input: vec![] },
            requested_by: None,
            notify_on_terminal: vec![RunTerminalNotifyIntent {
                holder_workflow_id: "parent".into(),
                token: format!("t{run_id}"),
            }],
        }
    }

    fn opened() -> ExternalEvent {
        ExternalEvent::Opened {
            environment_id: "dev".into(),
            agent_id: "peer".into(),
            driver: "acp".into(),
            cwd: Some("/work".into()),
        }
    }

    #[test]
    fn runs_move_from_queue_to_active_and_leave_on_any_terminal() {
        let state = fold(&[
            opened(),
            accepted(1),
            accepted(2),
            accepted(3),
            ExternalEvent::RunStarted { run_id: 1 },
            ExternalEvent::CancellationRequested {
                run_id: 3,
                requested_by: None,
            },
            ExternalEvent::RunCancelled { run_id: 3 },
            ExternalEvent::CancellationRequested {
                run_id: 1,
                requested_by: None,
            },
        ]);
        assert_eq!(state.next_run, 3);
        let active = state.active.as_ref().unwrap();
        assert_eq!(active.id, 1);
        assert!(active.cancellation_requested);
        assert_eq!(active.notify[0].token, "t1");
        assert_eq!(state.queued.iter().map(|r| r.id).collect::<Vec<_>>(), [2]);
        assert_eq!(state.head, Some(at(8)));
        assert_eq!(
            state.binding.as_ref().unwrap().cwd.as_deref(),
            Some("/work")
        );

        let mut finished = state.clone();
        finished.apply(
            &at(9),
            &ExternalEvent::RunInterrupted {
                run_id: 1,
                reason: "lost".into(),
            },
        );
        assert!(finished.active.is_none());
        assert_eq!(finished.queued.len(), 1);
    }

    #[test]
    fn instances_stay_recorded_until_confirmed_stopped() {
        let mut state = fold(&[
            opened(),
            ExternalEvent::InstanceStarted {
                instance_id: "ls-1".into(),
            },
            ExternalEvent::CapabilitiesNegotiated {
                instance_id: "ls-1".into(),
                load_session: true,
                supports_steering: true,
            },
            ExternalEvent::ConversationBound {
                instance_id: "ls-1".into(),
                conversation_id: "conversation".into(),
                restored: false,
            },
        ]);
        assert_eq!(state.generation, 1);
        assert_eq!(state.live_instance(), Some("ls-1"));
        assert!(state.instance.as_ref().unwrap().bound);
        assert!(state.can_restore && state.supports_steering);
        state.apply(
            &at(5),
            &ExternalEvent::InstanceLost {
                instance_id: "ls-1".into(),
                reason: "environment unreachable".into(),
            },
        );
        assert_eq!(state.live_instance(), None);
        assert_eq!(state.instance.as_ref().unwrap().id, "ls-1");
        assert!(!state.supports_steering);
        // A stop of another id does not release the recorded process.
        state.apply(
            &at(6),
            &ExternalEvent::InstanceStopped {
                instance_id: "ls-0".into(),
            },
        );
        assert!(state.instance.is_some());
        state.apply(
            &at(7),
            &ExternalEvent::InstanceStopped {
                instance_id: "ls-1".into(),
            },
        );
        assert!(state.instance.is_none());
        assert_eq!(state.conversation.as_deref(), Some("conversation"));
        state.apply(
            &at(8),
            &ExternalEvent::ConversationLost {
                reason: "gone".into(),
            },
        );
        assert_eq!(state.conversation_lost.as_deref(), Some("gone"));
    }

    #[test]
    fn only_the_process_that_bound_the_conversation_counts_as_bound() {
        let bound = |id: &str| ExternalEvent::ConversationBound {
            instance_id: id.into(),
            conversation_id: "conversation".into(),
            restored: id != "ls-1",
        };
        let mut state = fold(&[
            opened(),
            ExternalEvent::InstanceStarted {
                instance_id: "ls-1".into(),
            },
            bound("ls-1"),
            ExternalEvent::InstanceStopped {
                instance_id: "ls-1".into(),
            },
            ExternalEvent::InstanceStarted {
                instance_id: "ls-2".into(),
            },
        ]);
        // The successor is loading the recorded conversation.
        assert_eq!(state.conversation.as_deref(), Some("conversation"));
        assert!(!state.instance.as_ref().unwrap().bound);
        // A late bind of an earlier process does not mark its successor.
        state.apply(&at(6), &bound("ls-1"));
        assert!(!state.instance.as_ref().unwrap().bound);
        state.apply(&at(7), &bound("ls-2"));
        assert!(state.instance.as_ref().unwrap().bound);
    }

    #[test]
    fn interactions_config_and_note_watermarks_follow_the_log() {
        let request = |id: &str, blocking: bool| ExternalEvent::InteractionRequested {
            run_id: 1,
            interaction_id: id.into(),
            kind: crate::InteractionKind::Approval,
            blocking,
            subject: "edit".into(),
            options: vec![],
            fields: vec![],
        };
        let note = ExternalEvent::AgentMessageAccepted {
            key: crate::ContextEntryKey::new("runtime.agent_message.a"),
            entry: crate::ContextEntryInput {
                origin: Some("agent:sender".into()),
                kind: crate::ContextEntryKind::Message {
                    role: crate::ContextMessageRole::User,
                },
                content: crate::ContentRef::text(crate::BlobRef::from_bytes(b"hi")),
                preview: None,
                provenance_ref: None,
                token_estimate: None,
            },
        };
        let state = fold(&[
            opened(),
            ExternalEvent::ConfigChanged {
                revision: 2,
                options: BTreeMap::from([("fast".into(), ExternalConfigValue::Boolean(true))]),
            },
            accepted(1),
            ExternalEvent::RunStarted { run_id: 1 },
            request("interaction_1", true),
            request("interaction_2", true),
            ExternalEvent::InteractionResponded {
                run_id: 1,
                interaction_id: "interaction_1".into(),
                action: crate::InteractionAction::Decline,
                option_id: None,
                values: Default::default(),
                note: None,
                responded_by: None,
                delivered_to: None,
                correlation_token: None,
            },
            note.clone(),
            note,
            ExternalEvent::CommandDispatched {
                submission_id: None,
                steering_input: None,
                run_id: Some(1),
                instance_id: "ls-1".into(),
                operation_id: "acp-3".into(),
                agent_messages: Some(ExternalAgentMessageDispatch {
                    identity: Some(crate::BlobRef::from_bytes(b"identity")),
                    through: 8,
                    undeliverable: vec![],
                    deferred: true,
                    max_message_bytes: 10,
                }),
            },
        ]);
        assert_eq!(state.config_revision, 2);
        assert_eq!(state.interactions, 2);
        let pending = |run_id, blocking| ExternalPendingInteraction {
            run_id,
            blocking,
            fields: vec![],
        };
        assert_eq!(
            state.pending_interactions,
            BTreeMap::from([("interaction_2".to_owned(), pending(1, true))])
        );
        assert_eq!(state.last_agent_message, 9);
        assert_eq!(state.dispatched_agent_message, 8);
        assert_eq!(
            state.dispatched_identity,
            Some(crate::BlobRef::from_bytes(b"identity"))
        );
        assert!(state.check_agent_message_head(9).is_ok());
        assert!(state.check_agent_message_head(10).is_ok());
        assert_eq!(
            state.check_agent_message_head(8).unwrap_err().kind,
            crate::CommandRejectionKind::RevisionConflict
        );
        assert!(state.check_agent_message_head(11).is_err());

        let mut done = state;
        done.apply(&at(10), &request("interaction_3", false));
        assert_eq!(
            done.pending_interactions_of(1).collect::<Vec<_>>(),
            ["interaction_2"],
            "only blocking interactions hold the run"
        );
        done.apply(
            &at(11),
            &ExternalEvent::RunCompleted {
                run_id: 1,
                output_ref: None,
                stop_reason: "end_turn".into(),
            },
        );
        assert_eq!(
            done.pending_interactions,
            BTreeMap::from([("interaction_3".to_owned(), pending(1, false))]),
            "a non-blocking interaction outlives its run"
        );
        done.apply(&at(12), &ExternalEvent::Closed {});
        assert!(done.closed);
    }

    #[test]
    fn a_lost_conversation_and_typed_failure_round_trip_the_codec() {
        let codec = crate::external::ExternalCodec;
        for event in [
            ExternalEvent::ConversationLost {
                reason: "reset".into(),
            },
            ExternalEvent::RunFailed {
                run_id: 2,
                reason: "reset".into(),
                failure: crate::external::ExternalRunFailure::ConversationLost,
            },
        ] {
            let stored = codec.encode_event(&event).unwrap();
            assert_eq!(codec.decode_event(&stored).unwrap(), event);
        }
        let mut state = fold(&[opened(), accepted(1), accepted(2)]);
        state.apply(
            &at(4),
            &ExternalEvent::ConversationLost {
                reason: "reset".into(),
            },
        );
        assert_eq!(state.conversation_lost.as_deref(), Some("reset"));
        // Runs stay accepted until each one is failed.
        assert_eq!(state.run(2).map(|run| run.id), Some(2));
        assert!(state.run(3).is_none());
    }

    #[test]
    fn pending_interactions_are_listed_per_run() {
        let mut state = ExternalSessionState::default();
        state.pending_interactions.insert(
            "interaction_1".into(),
            ExternalPendingInteraction {
                run_id: 1,
                blocking: true,
                fields: vec![],
            },
        );
        state.pending_interactions.insert(
            "interaction_2".into(),
            ExternalPendingInteraction {
                run_id: 2,
                blocking: true,
                fields: vec![],
            },
        );
        state.pending_interactions.insert(
            "interaction_3".into(),
            ExternalPendingInteraction {
                run_id: 1,
                blocking: true,
                fields: vec![],
            },
        );
        state.pending_interactions.insert(
            "interaction_4".into(),
            ExternalPendingInteraction {
                run_id: 1,
                blocking: false,
                fields: vec![],
            },
        );
        assert_eq!(
            state.pending_interactions_of(1).collect::<Vec<_>>(),
            ["interaction_1", "interaction_3"]
        );
    }

    #[test]
    fn detached_form_fields_survive_log_replay_and_serialized_rollover() {
        let field = InteractionField {
            id: "name".into(),
            title: Some("Project name".into()),
            description: None,
            required: true,
            input: crate::InteractionFieldInput::Text {
                max_length: Some(50),
            },
        };
        let events = [
            opened(),
            accepted(1),
            ExternalEvent::RunStarted { run_id: 1 },
            ExternalEvent::InteractionRequested {
                run_id: 1,
                interaction_id: "interaction_1".into(),
                kind: crate::InteractionKind::Input,
                blocking: false,
                subject: "What should we call the project?".into(),
                options: vec![],
                fields: vec![field.clone()],
            },
            ExternalEvent::RunCompleted {
                run_id: 1,
                output_ref: None,
                stop_reason: "end_turn".into(),
            },
            accepted(2),
        ];
        let state = fold(&events);
        let codec = crate::external::ExternalCodec;
        let decoded = events
            .iter()
            .map(|event| {
                codec
                    .decode_event(&codec.encode_event(event).unwrap())
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(fold(&decoded), state);
        assert!(state.active.is_none());
        assert_eq!(state.pending_interactions["interaction_1"].fields, [field]);
        let restored: ExternalSessionState =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert_eq!(restored, state);
    }
}
