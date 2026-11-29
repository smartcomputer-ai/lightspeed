//! Deterministic ACP v1 stdio driver for one supervised instance. The caller
//! persists each outbound command before sending it, scopes its operation ID
//! to the instance, and commits driver progress with the imported journal cursor.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use thiserror::Error;

mod config_options;
mod inbound;
mod steering;
pub use config_options::{
    ConfigControl, ConfigOption, ConfigValue, MAX_CONFIG_BYTES, SelectChoice, SelectEntry,
};
mod projection;
pub use projection::{
    AcpTextChunk, AcpTextRole, AcpTranscriptPart, project_text, project_transcript_part,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpCommand {
    pub operation_id: String,
    pub frame: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AcpTransition {
    pub commands: Vec<AcpCommand>,
    pub facts: Vec<AcpFact>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AcpRequestId {
    Number(i64),
    String(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpPermissionOption {
    pub option_id: String,
    pub kind: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpPermission {
    pub request_id: AcpRequestId,
    pub tool_call_id: String,
    pub title: Option<String>,
    pub options: Vec<AcpPermissionOption>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PendingPermission {
    request_id: AcpRequestId,
    option_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcpFact {
    Initialized {
        load_session: bool,
        auth_methods: Vec<String>,
    },
    Authenticated,
    ConfigOptionSet,
    ConversationBound {
        session_id: String,
        restored: bool,
    },
    /// The payload stays in the raw batch. Restore replay is omitted from
    /// the live transcript; it can contain the entire retained history.
    Update {
        replay: bool,
    },
    PermissionRequested(AcpPermission),
    PermissionExpired {
        request_id: AcpRequestId,
    },
    PromptEnded {
        stop_reason: String,
    },
    SteeringAccepted {
        request_id: u64,
    },
    SteeringRejected {
        request_id: u64,
        reason: String,
    },
    RequestFailed {
        method: String,
        code: i64,
        message: String,
    },
    Interrupted {
        prompt_active: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum AcpError {
    #[error("ACP command {0} is unavailable in the current phase")]
    Phase(&'static str),
    #[error("the agent did not advertise {0}")]
    Unsupported(&'static str),
    #[error("unknown or unsupported ACP configuration option or value")]
    ConfigOption,
    #[error("unknown permission request or option")]
    Permission,
    #[error("invalid ACP frame: {0}")]
    Frame(String),
    #[error("ACP command sequence exhausted")]
    Exhausted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
enum Phase {
    #[default]
    New,
    Initializing(u64),
    Initialized,
    Authenticating(u64),
    Opening(u64),
    Loading(u64),
    SettingConfig(u64),
    Ready,
    Prompting {
        id: u64,
        cancelling: bool,
    },
    Interrupted,
}

/// Serializable state contains negotiation, correlation, and pending
/// permission facts. Conversation content remains in the native journal.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpDriver {
    phase: Phase,
    counter: u64,
    load_session: bool,
    auth_methods: Vec<String>,
    session_id: Option<String>,
    permissions: Vec<PendingPermission>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    supports_steering: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pending_steers: BTreeSet<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    config_options: Option<config_options::Catalog>,
}

impl AcpDriver {
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn initialize(&mut self) -> Result<AcpCommand, AcpError> {
        self.initialize_with_capabilities(json!({}))
    }

    pub fn initialize_with_config_options(&mut self) -> Result<AcpCommand, AcpError> {
        self.initialize_with_capabilities(json!({"session":{"configOptions":{"boolean":{}}}}))
    }

    fn initialize_with_capabilities(
        &mut self,
        capabilities: Value,
    ) -> Result<AcpCommand, AcpError> {
        if self.phase != Phase::New {
            return Err(AcpError::Phase("initialize"));
        }
        let (id, command) = self.request(
            "initialize",
            json!({
                "protocolVersion": 1, "clientCapabilities": capabilities,
                "clientInfo": {"name":"lightspeed","version":"1"}
            }),
        )?;
        self.phase = Phase::Initializing(id);
        Ok(command)
    }

    pub fn authenticate(&mut self, method_id: &str) -> Result<AcpCommand, AcpError> {
        if self.phase != Phase::Initialized {
            return Err(AcpError::Phase("authenticate"));
        }
        if !self.auth_methods.iter().any(|id| id == method_id) {
            return Err(AcpError::Unsupported("authentication method"));
        }
        let (id, command) = self.request("authenticate", json!({"methodId":method_id}))?;
        self.phase = Phase::Authenticating(id);
        Ok(command)
    }

    pub fn open(
        &mut self,
        cwd: &str,
        restore_session_id: Option<&str>,
    ) -> Result<AcpCommand, AcpError> {
        if self.phase != Phase::Initialized {
            return Err(AcpError::Phase("session/new or session/load"));
        }
        let mut params = json!({"cwd":cwd, "mcpServers":[]});
        let (id, command) = if let Some(session_id) = restore_session_id {
            if !self.load_session {
                return Err(AcpError::Unsupported("loadSession"));
            }
            params["sessionId"] = json!(session_id);
            self.request("session/load", params)?
        } else {
            self.request("session/new", params)?
        };
        self.session_id = restore_session_id.map(str::to_owned);
        self.phase = if restore_session_id.is_some() {
            Phase::Loading(id)
        } else {
            Phase::Opening(id)
        };
        Ok(command)
    }

    pub fn config_options(&self) -> &[ConfigOption] {
        match self.config_options.as_ref() {
            Some(config_options::Catalog::Options(options)) => options,
            _ => &[],
        }
    }

    pub fn config_options_too_large(&self) -> bool {
        matches!(self.config_options, Some(config_options::Catalog::TooLarge))
    }

    /// Journal interpretation needs only the protocol state. Omitting the
    /// catalog makes an ordinary poll independent of its serialized size.
    pub fn clear_config_checkpoint(&mut self) {
        self.config_options = None;
    }

    /// A response or notification can replace the catalog with an empty list.
    /// Only absence means this import carried no configuration update.
    pub fn inherit_config_options(&mut self, previous: &mut AcpDriver) {
        if self.config_options.is_none() {
            self.config_options = previous.config_options.take();
        }
    }

    pub fn set_config_option(
        &mut self,
        id: &str,
        value: &ConfigValue,
    ) -> Result<AcpCommand, AcpError> {
        if self.phase != Phase::Ready {
            return Err(AcpError::Phase("session/set_config_option"));
        }
        if !self
            .config_options()
            .iter()
            .any(|option| option.id == id && option.accepts(value))
        {
            return Err(AcpError::ConfigOption);
        }
        let mut params = json!({"sessionId":self.session_id, "configId":id, "value":value});
        if matches!(value, ConfigValue::Boolean(_)) {
            params["type"] = json!("boolean");
        }
        let (request_id, command) = self.request("session/set_config_option", params)?;
        self.phase = Phase::SettingConfig(request_id);
        Ok(command)
    }

    pub fn prompt(&mut self, text: &str) -> Result<AcpCommand, AcpError> {
        // A steer targets the adapter's running turn. Starting the next turn
        // before the previous turn's steers settle could redirect that input.
        if self.phase != Phase::Ready || self.has_pending_steers() {
            return Err(AcpError::Phase("session/prompt"));
        }
        let (id, command) = self.request(
            "session/prompt",
            json!({
                "sessionId":self.session_id, "prompt":[{"type":"text","text":text}]
            }),
        )?;
        self.phase = Phase::Prompting {
            id,
            cancelling: false,
        };
        Ok(command)
    }

    pub fn decide(
        &mut self,
        request_id: &AcpRequestId,
        option_id: Option<&str>,
    ) -> Result<AcpCommand, AcpError> {
        let index = self
            .permissions
            .iter()
            .position(|p| &p.request_id == request_id)
            .ok_or(AcpError::Permission)?;
        let outcome = if let Some(option_id) = option_id {
            if !self.permissions[index]
                .option_ids
                .iter()
                .any(|id| id == option_id)
            {
                return Err(AcpError::Permission);
            }
            json!({"outcome":"selected","optionId":option_id})
        } else {
            json!({"outcome":"cancelled"})
        };
        let command =
            self.command(json!({"jsonrpc":"2.0","id":request_id,"result":{"outcome":outcome}}))?;
        self.permissions.remove(index);
        Ok(command)
    }

    pub fn cancel(&mut self) -> Result<AcpTransition, AcpError> {
        let Phase::Prompting { id, cancelling } = self.phase else {
            return Err(AcpError::Phase("session/cancel"));
        };
        let mut transition = AcpTransition::default();
        if !cancelling {
            transition.commands.push(self.command(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.session_id}}))?);
            self.phase = Phase::Prompting {
                id,
                cancelling: true,
            };
            self.expire_permissions(&mut transition)?;
        }
        Ok(transition)
    }

    /// Loss of the instance or uncertain command delivery fences this
    /// driver. A fresh generation can restore history and accept a new run.
    pub fn interrupt(&mut self) -> AcpTransition {
        if self.phase == Phase::Interrupted {
            return AcpTransition::default();
        }
        let prompt_active = matches!(self.phase, Phase::Prompting { .. });
        self.phase = Phase::Interrupted;
        self.pending_steers.clear();
        let mut facts: Vec<_> = self
            .permissions
            .drain(..)
            .map(|p| AcpFact::PermissionExpired {
                request_id: p.request_id,
            })
            .collect();
        facts.push(AcpFact::Interrupted { prompt_active });
        AcpTransition {
            facts,
            commands: Vec::new(),
        }
    }

    fn expire_permissions(&mut self, transition: &mut AcpTransition) -> Result<(), AcpError> {
        let ids: Vec<_> = self
            .permissions
            .iter()
            .map(|p| p.request_id.clone())
            .collect();
        for request_id in ids {
            transition.commands.push(self.decide(&request_id, None)?);
            transition
                .facts
                .push(AcpFact::PermissionExpired { request_id });
        }
        Ok(())
    }

    fn command(&mut self, frame: Value) -> Result<AcpCommand, AcpError> {
        self.counter = self.counter.checked_add(1).ok_or(AcpError::Exhausted)?;
        Ok(AcpCommand {
            operation_id: format!("acp-{}", self.counter),
            frame,
        })
    }

    fn request(&mut self, method: &str, params: Value) -> Result<(u64, AcpCommand), AcpError> {
        let id = self.counter.checked_add(1).ok_or(AcpError::Exhausted)?;
        let command =
            self.command(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        Ok((id, command))
    }
}

#[cfg(test)]
mod tests;
