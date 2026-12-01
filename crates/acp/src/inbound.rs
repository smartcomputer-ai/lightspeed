//! Interpret one journaled JSON-RPC frame for its control semantics. Unknown
//! notifications carry none; conversation content is read separately into
//! transcript items.

use super::*;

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
                return self.callback(id, method, &frame["params"], line);
            }
            return self.notification(method, &frame["params"]);
        }
        self.response(&frame)
    }

    fn notification(&mut self, method: &str, params: &Value) -> Result<AcpTransition, AcpError> {
        let mut transition = AcpTransition::default();
        if method == "session/update" {
            let session = text(params, "sessionId")?;
            let update = &params["update"];
            let kind = text(update, "sessionUpdate")?;
            // Agents may announce commands before session/new replies.
            // Any early updates and the eventual response must agree.
            match self.session_id() {
                Some(expected) if expected == session => {}
                None if matches!(self.phase, Phase::Opening(_)) => {
                    self.session_id = Some(session.to_owned());
                }
                _ => return Err(invalid("update for an unbound session")),
            }
            if kind == "config_option_update" {
                self.config_options = Some(config_options::supported_options(
                    update["configOptions"]
                        .as_array()
                        .ok_or_else(|| invalid("configOptions"))?,
                ));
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
        line: &[u8],
    ) -> Result<AcpTransition, AcpError> {
        let mut transition = AcpTransition::default();
        if method != "session/request_permission" && method != elicitation::METHOD {
            transition
                .commands
                .push(self.error_reply(&id, -32601, "Unknown method")?);
            return Ok(transition);
        }
        if self.permissions.iter().any(|p| p.request_id == id)
            || self.elicitations.iter().any(|e| e.is_request(&id))
        {
            // Reusing a live id would let one response resolve two requests.
            return Err(invalid("duplicate outstanding callback id"));
        }
        if method == elicitation::METHOD {
            return self.elicitation_callback(id, params, line);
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

    pub(crate) fn error_reply(
        &mut self,
        id: &AcpRequestId,
        code: i64,
        message: &str,
    ) -> Result<AcpCommand, AcpError> {
        self.command(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}))
    }

    fn response(&mut self, frame: &Value) -> Result<AcpTransition, AcpError> {
        let error = if let Some(error) = frame.get("error") {
            if frame.get("result").is_some() {
                return Err(invalid("response has both result and error"));
            }
            let code = error["code"]
                .as_i64()
                .ok_or_else(|| invalid("error.code"))?;
            Some((code, text(error, "message")?))
        } else {
            None
        };
        if let Some(id) = frame["id"].as_u64()
            && self.pending_steers.contains(&id)
        {
            return self.steering_response(id, &frame["result"], error);
        }
        let (id, method) = match self.phase {
            Phase::Initializing(id) => (id, AcpMethod::Initialize),
            Phase::Authenticating(id) => (id, AcpMethod::Authenticate),
            Phase::Opening(id) => (id, AcpMethod::NewSession),
            Phase::Loading(id) => (id, AcpMethod::LoadSession),
            Phase::SettingConfig(id) => (id, AcpMethod::SetConfigOption),
            Phase::Prompting { id, .. } => (id, AcpMethod::Prompt),
            _ => return Err(invalid("response without an outstanding request")),
        };
        if frame["id"].as_u64() != Some(id) {
            return Err(invalid("unmatched response id"));
        }
        let mut transition = AcpTransition::default();
        if let Some((code, message)) = error {
            self.phase = match self.phase {
                Phase::Initializing(_) => Phase::Interrupted,
                Phase::SettingConfig(_) => Phase::Ready,
                Phase::Prompting { .. } => {
                    self.expire_permissions(&mut transition)?;
                    self.close_elicitations(&mut transition)?;
                    Phase::Ready
                }
                _ => {
                    self.session_id = None;
                    Phase::Initialized
                }
            };
            transition.facts.push(AcpFact::RequestFailed {
                method,
                code,
                message: message.to_owned(),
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
                self.supports_steering = steering::supports_active_turn_steering(result);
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
                if let Some(options) = result["configOptions"].as_array() {
                    self.config_options = Some(config_options::supported_options(options));
                }
                self.session_id = Some(session_id.clone());
                self.phase = Phase::Ready;
                AcpFact::ConversationBound {
                    session_id,
                    restored,
                }
            }
            Phase::SettingConfig(_) => {
                self.config_options = Some(config_options::supported_options(
                    result["configOptions"]
                        .as_array()
                        .ok_or_else(|| invalid("setter response missing configOptions"))?,
                ));
                self.phase = Phase::Ready;
                AcpFact::ConfigOptionSet
            }
            Phase::Prompting { .. } => {
                let stop_reason = text(result, "stopReason")?.to_owned();
                self.expire_permissions(&mut transition)?;
                // A detached form outlives the agent's turn, but the adapter
                // ignores a dismissal after its turn ended; a blocking form
                // cannot still be waiting. Either way nothing answers later.
                self.close_elicitations(&mut transition)?;
                self.phase = Phase::Ready;
                AcpFact::PromptEnded {
                    cancelled: stop_reason == "cancelled",
                    stop_reason,
                }
            }
            _ => unreachable!("matched a pending response"),
        };
        transition.facts.push(fact);
        Ok(transition)
    }
}
