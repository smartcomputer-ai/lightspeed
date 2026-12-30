//! Configuration choices reported by one ACP conversation. New control types
//! can coexist with controls that this client understands.

use harness::external::ExternalConfigValue as ConfigValue;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigOption {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(flatten)]
    pub control: ConfigControl,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum ConfigControl {
    Select {
        current_value: String,
        options: Vec<SelectEntry>,
    },
    Boolean {
        current_value: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SelectEntry {
    Choice(SelectChoice),
    Group {
        group: String,
        name: String,
        options: Vec<SelectChoice>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectChoice {
    pub value: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl ConfigOption {
    pub fn current_value(&self) -> ConfigValue {
        match &self.control {
            ConfigControl::Boolean { current_value } => ConfigValue::Boolean(*current_value),
            ConfigControl::Select { current_value, .. } => {
                ConfigValue::String(current_value.clone())
            }
        }
    }

    pub fn accepts(&self, value: &ConfigValue) -> bool {
        match (&self.control, value) {
            (ConfigControl::Boolean { .. }, ConfigValue::Boolean(_)) => true,
            (ConfigControl::Select { options, .. }, ConfigValue::String(value)) => {
                options.iter().any(|entry| match entry {
                    SelectEntry::Choice(choice) => choice.value == *value,
                    SelectEntry::Group { options, .. } => {
                        options.iter().any(|choice| choice.value == *value)
                    }
                })
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for ConfigOption {
    /// The ID with the values that it takes.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let values = match &self.control {
            ConfigControl::Boolean { .. } => vec!["true", "false"],
            ConfigControl::Select { options, .. } => options
                .iter()
                .flat_map(|entry| match entry {
                    SelectEntry::Choice(choice) => std::slice::from_ref(choice),
                    SelectEntry::Group { options, .. } => options,
                })
                .map(|choice| choice.value.as_str())
                .collect(),
        };
        write!(f, "{} ({})", self.id, values.join(", "))
    }
}

/// Maximum serialized settings payload retained in a session or workflow checkpoint.
pub const MAX_CONFIG_BYTES: usize = 128 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Catalog {
    Options(Vec<ConfigOption>),
    TooLarge,
}

// Discard ambiguous duplicate IDs so a setter always identifies one control.
pub(super) fn supported_options(options: &[Value]) -> Catalog {
    let mut remaining = MAX_CONFIG_BYTES - 2; // JSON array brackets
    let mut seen = BTreeSet::new();
    let mut duplicates = BTreeSet::new();
    let mut result = Vec::new();
    for raw in options {
        let Ok(option) = ConfigOption::deserialize(raw) else {
            continue;
        };
        if option.id.trim().is_empty() || option.id.contains('\0') {
            continue;
        }
        if !seen.insert(option.id.clone()) {
            duplicates.insert(option.id);
            continue;
        }
        let size = serde_json::to_vec(&option)
            .expect("serializable ACP descriptor")
            .len()
            + 1;
        let Some(next) = remaining.checked_sub(size) else {
            return Catalog::TooLarge;
        };
        remaining = next;
        result.push(option);
    }
    result.retain(|option| !duplicates.contains(&option.id));
    Catalog::Options(result)
}
