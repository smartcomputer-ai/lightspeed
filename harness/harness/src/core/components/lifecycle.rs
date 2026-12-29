use serde::{Deserialize, Serialize};

use crate::{ConfigOrigin, ConfigRefusal, CoreAgentState, DomainError, SessionConfig};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Opened {
        config: SessionConfig,
        origin: ConfigOrigin,
    },
    ConfigChanged {
        config: SessionConfig,
        revision: u64,
        origin: ConfigOrigin,
    },
    /// A newer configuration did not fit, and the session keeps the one it has.
    ConfigRefused {
        origin: ConfigOrigin,
        message: String,
    },
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    New,
    Open,
    Closed,
}

pub type CoreAgentLifecycleEvent = Event;
pub type CoreAgentStatus = Status;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LifecycleState {
    pub status: Status,
    pub config: Option<SessionConfig>,
    pub config_revision: u64,
    /// What `config` was made from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<ConfigOrigin>,
    /// The last newer configuration that did not fit, until another one does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<ConfigRefusal>,
}

impl Default for LifecycleState {
    fn default() -> Self {
        Self {
            status: Status::New,
            config: None,
            config_revision: 0,
            origin: None,
            refused: None,
        }
    }
}

pub(crate) fn apply_event(state: &mut CoreAgentState, event: &Event) -> Result<(), DomainError> {
    match event {
        Event::Opened { config, origin } => {
            if state.lifecycle.status != Status::New {
                return Err(DomainError::InvariantViolation(
                    "session can only be opened from new state".into(),
                ));
            }
            state.lifecycle.status = Status::Open;
            state.lifecycle.config = Some(config.clone());
            state.lifecycle.config_revision = 0;
            state.lifecycle.origin = Some(origin.clone());
            Ok(())
        }
        Event::ConfigChanged {
            config,
            revision,
            origin,
        } => {
            if state.lifecycle.status != Status::Open {
                return Err(DomainError::InvariantViolation(
                    "session config can only change while open".into(),
                ));
            }
            let expected = state
                .lifecycle
                .config_revision
                .checked_add(1)
                .ok_or_else(|| {
                    DomainError::InvariantViolation("config revision exhausted".into())
                })?;
            if *revision != expected {
                return Err(DomainError::InvariantViolation(format!(
                    "expected config revision {}, got {}",
                    expected, revision
                )));
            }
            crate::core::components::config::validate_recorded_config_update(state, config)?;
            state.lifecycle.config = Some(config.clone());
            state.lifecycle.config_revision = *revision;
            state.lifecycle.origin = Some(origin.clone());
            state.lifecycle.refused = None;
            Ok(())
        }
        Event::ConfigRefused { origin, message } => {
            if state.lifecycle.status != Status::Open {
                return Err(DomainError::InvariantViolation(
                    "session config can only be refused while open".into(),
                ));
            }
            state.lifecycle.refused = Some(ConfigRefusal {
                origin: origin.clone(),
                message: message.clone(),
            });
            Ok(())
        }
        Event::Closed => {
            if state.lifecycle.status != Status::Open {
                return Err(DomainError::InvariantViolation(
                    "only open sessions can be closed".into(),
                ));
            }
            if state.runs.active.is_some()
                || !state.runs.queued.is_empty()
                || state.promises.pending_followups().next().is_some()
            {
                return Err(DomainError::InvariantViolation(
                    "session cannot close with active work".into(),
                ));
            }
            state.lifecycle.status = Status::Closed;
            Ok(())
        }
    }
}
