use super::*;

/// Start a conversation with an agent that is installed on a machine. It has settings of its
/// own, so there is no profile and no configuration of ours.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExternalSessionStartParams {
    /// Retrying an id returns the session that is there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    /// Cannot contain NUL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Like the metadata of `session/start`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Hide the session this long after it was closed. Absent keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 3153600000000_u64))]
    pub delete_after_close_ms: Option<u64>,
    /// Audience of the new session. Absent means unshared until `session/share`; a retry keeps
    /// the original.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<AccessInput>,
    pub environment_id: EnvironmentId,
    /// One of the agents that `environments/agents/list` names.
    pub agent_id: String,
    /// Where the agent works. A relative one is below the root directory of the machine, and
    /// absent means that directory. It can't be changed later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    /// Options of the agent, by the ids that `session/external/read` names. Applied when the
    /// conversation starts.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, ExternalOptionValue>,
}

/// The agent of an external session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExternalSessionView {
    pub agent_id: String,
    pub environment_id: EnvironmentId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    /// The options that somebody set. The others follow the agent's own settings; see
    /// `session/external/read`.
    #[serde(default)]
    pub options: BTreeMap<String, ExternalOptionValue>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ExternalOptionValue {
    String(String),
    Boolean(bool),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExternalSessionReadParams {
    pub session_id: SessionId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExternalSessionReadResponse {
    pub revision: u64,
    /// The options that somebody set.
    pub options: BTreeMap<String, ExternalOptionValue>,
    /// A previous write may have changed the agent before it failed. Save the wanted options
    /// successfully before starting another run.
    #[serde(default)]
    pub requires_confirmation: bool,
    /// What the agent offers, with the current values, in its preferred order.
    pub available: Vec<ExternalOption>,
}

/// Replaces the options of an idle session. Leaving one out releases it, and the agent may keep
/// its current value. The same options leave the revision untouched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExternalSessionPutParams {
    pub session_id: SessionId,
    pub options: BTreeMap<String, ExternalOptionValue>,
    /// Refuse if the options have another revision; absent replaces unconditionally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExternalSessionPutResponse {
    pub session: SessionMutationView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ExternalOption {
    Select {
        id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        category: Option<String>,
        current_value: String,
        options: Vec<ExternalOptionEntry>,
    },
    Boolean {
        id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        category: Option<String>,
        current_value: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ExternalOptionEntry {
    Choice(ExternalOptionChoice),
    Group {
        group: String,
        name: String,
        options: Vec<ExternalOptionChoice>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExternalOptionChoice {
    pub value: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn options_expose_whether_the_next_run_requires_a_confirming_write() {
        let mut document = json!({ "revision": 3, "options": {}, "available": [] });
        let response: ExternalSessionReadResponse = from_value(document.clone()).unwrap();
        assert!(!response.requires_confirmation);
        document["requiresConfirmation"] = json!(true);
        let response: ExternalSessionReadResponse = from_value(document.clone()).unwrap();
        assert!(response.requires_confirmation);
        assert_eq!(to_value(response).unwrap(), document);
    }

    #[test]
    fn an_option_is_a_text_or_a_switch() {
        let put = |options| {
            from_value::<ExternalSessionPutParams>(json!({
                "sessionId": "session_1", "options": options
            }))
        };
        let options = json!({ "vendor/custom": "true", "enabled": false });
        let parsed = put(options.clone()).unwrap();
        assert_eq!(to_value(parsed.options).unwrap(), options);
        assert!(put(json!({ "field": 1 })).is_err());
    }

    #[test]
    fn an_external_session_has_no_profile_and_no_configuration_of_ours() {
        let start = json!({ "environmentId": "build", "agentId": "reviewer", "directory": "shop" });
        assert!(from_value::<ExternalSessionStartParams>(start.clone()).is_ok());
        for field in ["profile", "config", "environment", "integration", "command"] {
            let mut wrong = start.clone();
            wrong[field] = json!({});
            assert!(
                from_value::<ExternalSessionStartParams>(wrong).is_err(),
                "{field}"
            );
        }
    }
}
