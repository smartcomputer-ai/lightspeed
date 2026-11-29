use super::*;

pub(crate) const STEERING_METHOD: &str = "_session/steering";

pub(super) fn supports_active_turn_steering(result: &Value) -> bool {
    let steering = &result["_meta"]["steering"];
    if steering["supported"] != true {
        return false;
    }
    if let Some(behaviors) = steering.get("idleBehaviors") {
        return behaviors
            .as_array()
            .is_some_and(|values| values.iter().any(|v| v == "promptRequired"));
    }
    // These adapters also advertised the extension on releases that silently
    // started a detached turn if the target ended before the steer arrived.
    // They identify the idle policy only by their implementation version.
    let info = &result["agentInfo"];
    let minimum = match info["name"].as_str() {
        Some("@agentclientprotocol/codex-acp") => semver::Version::new(2, 4, 0),
        // 0.65.0 keeps the original prompt open until the steer settles.
        Some("@agentclientprotocol/claude-agent-acp") => semver::Version::new(0, 65, 0),
        _ => return false,
    };
    info["version"]
        .as_str()
        .and_then(|s| semver::Version::parse(s).ok())
        .is_some_and(|version| version >= minimum)
}

impl AcpDriver {
    pub fn supports_steering(&self) -> bool {
        self.supports_steering
    }

    pub fn has_pending_steers(&self) -> bool {
        !self.pending_steers.is_empty()
    }

    /// Inject input into the running turn. Like [`AcpDriver::prompt`], the
    /// command carries no input until [`AcpCommand::encode`].
    pub fn steer(&mut self) -> Result<(u64, AcpCommand), AcpError> {
        if !self.supports_steering {
            return Err(AcpError::Unsupported("active-turn steering"));
        }
        if !matches!(
            self.phase,
            Phase::Prompting {
                cancelling: false,
                ..
            }
        ) {
            return Err(AcpError::Phase(STEERING_METHOD));
        }
        let (id, command) = self.request(
            STEERING_METHOD,
            json!({
                "sessionId": self.session_id,
                "prompt": [],
                "_meta": {"steering":{"idleBehavior":"promptRequired"}}
            }),
        )?;
        self.pending_steers.insert(id);
        Ok((id, command))
    }

    pub(super) fn steering_response(
        &mut self,
        request_id: u64,
        result: &Value,
        error: Option<(i64, &str)>,
    ) -> Result<AcpTransition, AcpError> {
        let fact =
            if let Some((code, message)) = error {
                AcpFact::SteeringRejected {
                    request_id,
                    reason: format!("{message} ({code})"),
                }
            } else {
                match result["outcome"].as_str() {
                    Some("injected") => AcpFact::SteeringAccepted { request_id },
                    Some("promptRequired") => AcpFact::SteeringRejected {
                        request_id,
                        reason: "The run can no longer accept steering.".into(),
                    },
                    Some("failed") => AcpFact::SteeringRejected {
                        request_id,
                        reason: "The agent could not apply the steering message.".into(),
                    },
                    // A detached turn has no correlated completion. Fence the
                    // instance just as for any other protocol violation.
                    Some("startedNewTurn") => return Err(AcpError::Frame(
                        "steering started an untracked turn despite the requested idle behavior"
                            .into(),
                    )),
                    _ => return Err(AcpError::Frame("invalid steering response outcome".into())),
                }
            };
        self.pending_steers.remove(&request_id);
        Ok(AcpTransition {
            facts: vec![fact],
            commands: vec![],
        })
    }
}
