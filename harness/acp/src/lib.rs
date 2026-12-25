//! Deterministic client side of the Agent Client Protocol (ACP) v1 over a
//! line-framed stdio JSON-RPC 2.0 stream, for one supervised agent instance.
//! The crate performs no I/O: callers feed it journaled frames and execute the
//! commands and transcript operations it returns.
//!
//! Supported subset:
//! - Client requests: `initialize` (advertising boolean configuration
//!   options and form elicitation), `authenticate`, `session/new`,
//!   `session/load`, `session/set_config_option`, `session/prompt` with text
//!   blocks, the `session/cancel` notification, and the `_session/steering`
//!   extension for active-turn input.
//! - Agent callbacks: `session/request_permission` and form-mode
//!   `elicitation/create` within a bounded flat-form subset (forms outside it
//!   get an "invalid params" error). Every other callback gets a JSON-RPC
//!   "method not found" error.
//! - Notifications: `session/update` with `agent_message_chunk`,
//!   `agent_thought_chunk`, `user_message_chunk`, `tool_call`,
//!   `tool_call_update` and `config_option_update`. Other updates are accepted
//!   and ignored.
//!
//! [`AcpDriver`] interprets control semantics. [`TranscriptFold`] coalesces
//! conversation updates into transcript items. [`PromptBudget`] and
//! [`AcpCommand::encode`] assemble prompt and steering frames within a byte
//! limit, so user input never enters driver state.
//!
//! The caller persists each outbound command before sending it, scopes its
//! operation ID to the instance, and commits driver progress with the imported
//! journal cursor.

use harness::external::ExternalConfigValue;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fmt::{Display, Formatter};
use thiserror::Error;

mod config_options;
mod elicitation;
mod inbound;
mod prompt;
mod steering;
mod tool_display;
mod transcript;
pub use config_options::{
    ConfigControl, ConfigOption, MAX_CONFIG_BYTES, SelectChoice, SelectEntry,
};
use elicitation::PendingElicitation;
pub use elicitation::{
    AcpChoice, AcpElicitation, AcpElicitationResponse, AcpFieldKind, AcpFormField,
    MAX_ELICITATION_BYTES, MAX_ELICITATION_CHOICES, MAX_ELICITATION_FIELD_ID_BYTES,
    MAX_ELICITATION_FIELDS, MAX_ELICITATION_TEXT_BYTES, MAX_PENDING_ELICITATIONS,
};
pub use prompt::{NoteFit, PromptBudget, input_block_bytes};
use tool_display::tool_display;
pub use transcript::{
    Content, FoldStep, ToolStep, TranscriptFold, TranscriptOp, tool_call_item_id,
};
mod projection;
pub use projection::{AcpTextChunk, AcpTextRole, project_text};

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

/// A client request whose failure the agent reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcpMethod {
    Initialize,
    Authenticate,
    NewSession,
    LoadSession,
    SetConfigOption,
    Prompt,
}

impl AcpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::Authenticate => "authenticate",
            Self::NewSession => "session/new",
            Self::LoadSession => "session/load",
            Self::SetConfigOption => "session/set_config_option",
            Self::Prompt => "session/prompt",
        }
    }
}

impl Display for AcpMethod {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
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

impl AcpPermission {
    /// The offered option that allows this one call, if any.
    pub fn allow_once(&self) -> Option<&str> {
        self.option_of_kind("allow_once")
    }

    /// The offered option that rejects this one call, if any.
    pub fn reject_once(&self) -> Option<&str> {
        self.option_of_kind("reject_once")
    }

    fn option_of_kind(&self, kind: &str) -> Option<&str> {
        self.options
            .iter()
            .find(|option| option.kind == kind)
            .map(|option| option.option_id.as_str())
    }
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
    /// A conversation update; its content is read by [`TranscriptFold`],
    /// not by the driver. Restore replay is omitted from the live transcript;
    /// it can contain the entire retained history.
    Update {
        replay: bool,
    },
    PermissionRequested(AcpPermission),
    PermissionExpired {
        request_id: AcpRequestId,
    },
    ElicitationRequested(AcpElicitation),
    /// The driver answered or dropped an open form itself (prompt end,
    /// cancellation or interruption); the agent no longer holds it.
    ElicitationClosed {
        request_id: AcpRequestId,
    },
    PromptEnded {
        stop_reason: String,
        /// The agent ended the turn because the client cancelled it.
        cancelled: bool,
    },
    SteeringAccepted {
        request_id: u64,
    },
    SteeringRejected {
        request_id: u64,
        reason: String,
    },
    RequestFailed {
        method: AcpMethod,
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
    #[error("unknown elicitation request")]
    Elicitation,
    #[error("invalid answer for elicitation field {0:?}")]
    ElicitationField(String),
    #[error("invalid ACP frame: {0}")]
    Frame(String),
    #[error("ACP command sequence exhausted")]
    Exhausted,
    #[error("only prompt and steering commands carry user input")]
    Input,
    #[error("invalid stored tool call snapshot: {0}")]
    ToolSnapshot(String),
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
/// permission and form facts. Conversation content never enters driver state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpDriver {
    phase: Phase,
    counter: u64,
    load_session: bool,
    auth_methods: Vec<String>,
    session_id: Option<String>,
    permissions: Vec<PendingPermission>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    elicitations: Vec<PendingElicitation>,
    supports_steering: bool,
    pending_steers: BTreeSet<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    config_options: Option<config_options::Catalog>,
}

impl AcpDriver {
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Advertises boolean configuration options (select options need no
    /// capability) and form elicitation. URL elicitation is never advertised.
    pub fn initialize(&mut self) -> Result<AcpCommand, AcpError> {
        if self.phase != Phase::New {
            return Err(AcpError::Phase("initialize"));
        }
        let (id, command) = self.request(
            AcpMethod::Initialize.as_str(),
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "session": {"configOptions":{"boolean":{}}},
                    "elicitation": {"form":{}}
                },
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
        let (id, command) = self.request(
            AcpMethod::Authenticate.as_str(),
            json!({"methodId":method_id}),
        )?;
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
            self.request(AcpMethod::LoadSession.as_str(), params)?
        } else {
            self.request(AcpMethod::NewSession.as_str(), params)?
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
        value: &ExternalConfigValue,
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
        let mut params = json!({"sessionId":self.session_id, "configId":id});
        match value {
            ExternalConfigValue::String(value) => params["value"] = json!(value),
            ExternalConfigValue::Boolean(value) => {
                params["value"] = json!(value);
                params["type"] = json!("boolean");
            }
        }
        let (request_id, command) = self.request(AcpMethod::SetConfigOption.as_str(), params)?;
        self.phase = Phase::SettingConfig(request_id);
        Ok(command)
    }

    /// Start a turn. The command carries no input; the sender supplies the
    /// text blocks through [`AcpCommand::encode`].
    pub fn prompt(&mut self) -> Result<AcpCommand, AcpError> {
        // A steer targets the adapter's running turn. Starting the next turn
        // before the previous turn's steers settle could redirect that input.
        if self.phase != Phase::Ready || self.has_pending_steers() {
            return Err(AcpError::Phase("session/prompt"));
        }
        let (id, command) = self.request(
            AcpMethod::Prompt.as_str(),
            json!({"sessionId":self.session_id, "prompt":[]}),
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
            self.close_elicitations(&mut transition)?;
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
        facts.extend(
            self.elicitations
                .drain(..)
                .map(|e| AcpFact::ElicitationClosed {
                    request_id: e.into_request_id(),
                }),
        );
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
