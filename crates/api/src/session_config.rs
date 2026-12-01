use super::*;

/// A session's configuration. The Lightspeed engine uses its existing sparse
/// document. An external engine stores selected values by the harness's option ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum SessionConfigDocument {
    External(ExternalSessionConfig),
    Core(Box<SessionConfig>),
}

impl SessionConfigDocument {
    pub fn as_core(&self) -> Option<&SessionConfig> {
        match self {
            Self::Core(config) => Some(config),
            Self::External(_) => None,
        }
    }

    pub fn into_core(self) -> Option<SessionConfig> {
        match self {
            Self::Core(config) => Some(*config),
            Self::External(_) => None,
        }
    }
}

impl From<SessionConfig> for SessionConfigDocument {
    fn from(config: SessionConfig) -> Self {
        Self::Core(Box::new(config))
    }
}

impl From<ExternalSessionConfig> for SessionConfigDocument {
    fn from(config: ExternalSessionConfig) -> Self {
        Self::External(config)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExternalSessionConfig {
    #[serde(rename = "type")]
    pub kind: ExternalSessionConfigKind,
    /// Explicit overrides. Omitted IDs follow the harness's settings.
    pub options: BTreeMap<String, ExternalOptionValue>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ExternalSessionConfigKind {
    #[default]
    External,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ExternalOptionValue {
    String(String),
    Boolean(bool),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionConfigOptionsParams {
    pub session_id: SessionId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfigOptionsResponse {
    pub config_revision: u64,
    pub config: ExternalSessionConfig,
    /// A previous write may have changed the harness before it failed. Save
    /// the desired configuration successfully before starting another run.
    #[serde(default)]
    pub requires_confirmation: bool,
    /// Settings advertised by this harness session, in its preferred order.
    pub options: Vec<SessionConfigOption>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SessionConfigOption {
    Select {
        id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        category: Option<String>,
        current_value: String,
        options: Vec<SessionConfigSelectEntry>,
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
pub enum SessionConfigSelectEntry {
    Choice(SessionConfigChoice),
    Group {
        group: String,
        name: String,
        options: Vec<SessionConfigChoice>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfigChoice {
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
        let mut document = json!({
            "configRevision": 3, "config": {"type": "external", "options": {}}, "options": []
        });
        let response: SessionConfigOptionsResponse = from_value(document.clone()).unwrap();
        assert!(!response.requires_confirmation);
        document["requiresConfirmation"] = json!(true);
        let response: SessionConfigOptionsResponse = from_value(document.clone()).unwrap();
        assert!(response.requires_confirmation);
        assert_eq!(to_value(response).unwrap(), document);
    }

    #[test]
    fn config_documents_preserve_native_and_harness_specific_wire_values() {
        for document in [
            json!({}),
            json!({"generation": {"reasoningEffort": "high"}}),
            json!({"type": "external", "options": {"vendor/custom": "true", "enabled": false}}),
        ] {
            let parsed: SessionConfigDocument = from_value(document.clone()).unwrap();
            assert_eq!(to_value(parsed).unwrap(), document);
        }
        for document in [
            json!({"type": "core", "options": {}}),
            json!({"options": {}}),
            json!({"type": "external", "options": {"field": 1}}),
            json!({"type": "external", "options": {}, "features": {}}),
        ] {
            assert!(from_value::<SessionConfigDocument>(document).is_err());
        }
    }
}
