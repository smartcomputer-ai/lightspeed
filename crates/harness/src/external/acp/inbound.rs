//! Interpret one journaled JSON-RPC frame. Unknown notifications carry no
//! control semantics; the original payload remains available to readers.

use super::*;
use std::collections::BTreeSet;

fn invalid(reason: &str) -> AcpError {
    AcpError::Frame(reason.to_owned())
}

fn text<'a>(object: &'a Value, key: &str) -> Result<&'a str, AcpError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(key))
}

impl AcpDriver {
    pub fn receive(&mut self, line: &[u8]) -> Result<AcpTransition, AcpError> {
        let frame: Value =
            serde_json::from_slice(line).map_err(|e| AcpError::Frame(e.to_string()))?;
        if frame["jsonrpc"] != "2.0" || !frame.is_object() {
            return Err(invalid("expected a JSON-RPC 2.0 object"));
        }
        if self.phase == Phase::Interrupted {
            return Ok(AcpTransition::default());
        }
        if let Some(method) = frame.get("method") {
            let method = method.as_str().ok_or_else(|| invalid("method"))?;
            if frame.get("result").is_some() || frame.get("error").is_some() {
                return Err(invalid("request with response fields"));
            }
            if let Some(id) = frame.get("id") {
                let id: AcpRequestId =
                    serde_json::from_value(id.clone()).map_err(|_| invalid("request id"))?;
                return self.callback(id, method, &frame["params"]);
            }
            return self.notification(method, &frame["params"]);
        }
        self.response(&frame)
    }

    fn notification(&mut self, method: &str, params: &Value) -> Result<AcpTransition, AcpError> {
        let mut transition = AcpTransition::default();
        if method == "session/update" {
            let session = text(params, "sessionId")?;
            text(&params["update"], "sessionUpdate")?;
            // Agents may announce commands before session/new replies.
            // Any early updates and the eventual response must agree.
            match self.session_id() {
                Some(expected) if expected == session => {}
                None if matches!(self.phase, Phase::Opening(_)) => {
                    self.session_id = Some(session.to_owned());
                }
                _ => return Err(invalid("update for an unbound session")),
            }
            transition.facts.push(AcpFact::Update {
                replay: matches!(self.phase, Phase::Loading(_)),
            });
        }
        Ok(transition)
    }

    fn callback(
        &mut self,
        id: AcpRequestId,
        method: &str,
        params: &Value,
    ) -> Result<AcpTransition, AcpError> {
        let mut transition = AcpTransition::default();
        if method != "session/request_permission" {
            transition
                .commands
                .push(self.error_reply(&id, -32601, "Unknown method")?);
            return Ok(transition);
        }
        if self.permissions.iter().any(|p| p.request_id == id) {
            // Reusing a live id would let one response resolve two requests.
            return Err(invalid("duplicate outstanding permission id"));
        }
        if self.session_id.is_none() || params["sessionId"].as_str() != self.session_id() {
            transition
                .commands
                .push(self.error_reply(&id, -32602, "Unknown session")?);
        } else if !matches!(
            self.phase,
            Phase::Prompting {
                cancelling: false,
                ..
            }
        ) {
            transition.commands.push(self.command(
                json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}}),
            )?);
        } else {
            let subject = &params["toolCall"];
            let options =
                serde_json::from_value::<Vec<AcpPermissionOption>>(params["options"].clone());
            let tool_call_id = subject.get("toolCallId").and_then(Value::as_str);
            match (tool_call_id, options) {
                (Some(tool_call_id), Ok(options))
                    if !options.is_empty()
                        && options.iter().all(|o| !o.option_id.is_empty())
                        && options
                            .iter()
                            .map(|o| &o.option_id)
                            .collect::<BTreeSet<_>>()
                            .len()
                            == options.len() =>
                {
                    let permission = AcpPermission {
                        request_id: id,
                        tool_call_id: tool_call_id.to_owned(),
                        title: subject["title"].as_str().map(str::to_owned),
                        options,
                    };
                    self.permissions.push(PendingPermission {
                        request_id: permission.request_id.clone(),
                        option_ids: permission
                            .options
                            .iter()
                            .map(|option| option.option_id.clone())
                            .collect(),
                    });
                    transition
                        .facts
                        .push(AcpFact::PermissionRequested(permission));
                }
                _ => transition.commands.push(self.error_reply(
                    &id,
                    -32602,
                    "Invalid permission parameters",
                )?),
            }
        }
        Ok(transition)
    }

    fn error_reply(
        &mut self,
        id: &AcpRequestId,
        code: i64,
        message: &str,
    ) -> Result<AcpCommand, AcpError> {
        self.command(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}))
    }

    fn response(&mut self, frame: &Value) -> Result<AcpTransition, AcpError> {
        let (id, method) = match self.phase {
            Phase::Initializing(id) => (id, "initialize"),
            Phase::Authenticating(id) => (id, "authenticate"),
            Phase::Opening(id) => (id, "session/new"),
            Phase::Loading(id) => (id, "session/load"),
            Phase::Prompting { id, .. } => (id, "session/prompt"),
            _ => return Err(invalid("response without an outstanding request")),
        };
        if frame["id"].as_u64() != Some(id) {
            return Err(invalid("unmatched response id"));
        }
        let mut transition = AcpTransition::default();
        if let Some(error) = frame.get("error") {
            if frame.get("result").is_some() {
                return Err(invalid("response has both result and error"));
            }
            let code = error["code"]
                .as_i64()
                .ok_or_else(|| invalid("error.code"))?;
            let message = text(error, "message")?.to_owned();
            self.phase = match self.phase {
                Phase::Initializing(_) => Phase::Interrupted,
                Phase::Prompting { .. } => {
                    self.expire_permissions(&mut transition)?;
                    Phase::Ready
                }
                _ => {
                    self.session_id = None;
                    Phase::Initialized
                }
            };
            transition.facts.push(AcpFact::RequestFailed {
                method: method.to_owned(),
                code,
                message,
            });
            return Ok(transition);
        }
        let result = frame
            .get("result")
            .ok_or_else(|| invalid("response missing result"))?;
        let fact = match self.phase {
            Phase::Initializing(_) => {
                if result["protocolVersion"].as_u64() != Some(1) {
                    return Err(AcpError::Unsupported("ACP v1"));
                }
                let load_session =
                    result["agentCapabilities"]
                        .get("loadSession")
                        .map_or(Ok(false), |v| {
                            v.as_bool()
                                .ok_or_else(|| invalid("loadSession must be a boolean"))
                        })?;
                let auth_methods: Vec<String> = match result.get("authMethods") {
                    None => Vec::new(),
                    Some(v) => v
                        .as_array()
                        .ok_or_else(|| invalid("authMethods"))?
                        .iter()
                        .map(|m| text(m, "id").map(str::to_owned))
                        .collect::<Result<_, _>>()?,
                };
                self.phase = Phase::Initialized;
                self.load_session = load_session;
                self.auth_methods = auth_methods.clone();
                AcpFact::Initialized {
                    load_session,
                    auth_methods,
                }
            }
            Phase::Authenticating(_) => {
                self.phase = Phase::Initialized;
                AcpFact::Authenticated
            }
            Phase::Opening(_) | Phase::Loading(_) => {
                let restored = matches!(self.phase, Phase::Loading(_));
                let session_id = if restored {
                    self.session_id
                        .clone()
                        .ok_or_else(|| invalid("load without session id"))?
                } else {
                    text(result, "sessionId")?.to_owned()
                };
                if self.session_id().is_some_and(|known| known != session_id) {
                    return Err(invalid("bound session differs from journal updates"));
                }
                self.session_id = Some(session_id.clone());
                self.phase = Phase::Ready;
                AcpFact::ConversationBound {
                    session_id,
                    restored,
                }
            }
            Phase::Prompting { .. } => {
                let stop_reason = text(result, "stopReason")?.to_owned();
                self.expire_permissions(&mut transition)?;
                self.phase = Phase::Ready;
                AcpFact::PromptEnded { stop_reason }
            }
            _ => unreachable!("matched a pending response"),
        };
        transition.facts.push(fact);
        Ok(transition)
    }
}
