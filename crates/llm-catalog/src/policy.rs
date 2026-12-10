//! Allow and deny lists, the use an API kind puts a model to, and refusals.

use crate::format::TRANSCRIPTION_API_KIND;
use crate::pattern::ModelPattern;
use std::fmt;

/// What a model is used for, from the API kind it is called through.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModelUse {
    /// An agent run, which needs tool calling.
    Agent,
    /// Speech to text.
    Transcription,
}

impl ModelUse {
    pub fn for_api_kind(api_kind: &str) -> Self {
        if api_kind == TRANSCRIPTION_API_KIND {
            Self::Transcription
        } else {
            Self::Agent
        }
    }
}

/// A provider's `allow` and `deny` lists applied to one model id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderPolicyOutcome {
    Allowed,
    /// The provider has an allow list and no pattern in it matches.
    NotInAllowList,
    /// A pattern of the provider's deny list matches; the first one listed.
    InDenyList {
        pattern: String,
    },
}

/// Why a model may not be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelRefusal {
    pub cause: RefusalCause,
    /// The operator's reason for a `denied` model.
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefusalCause {
    /// The catalog marks the model `denied`.
    Denied,
    /// The provider has an allow list that does not match the model.
    NotInAllowList,
    /// The provider's deny list matches the model.
    InDenyList { pattern: String },
    /// The model explicitly lacks tool calling, which agent runs need.
    NoToolSupport,
}

impl fmt::Display for ModelRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.cause {
            RefusalCause::Denied => {
                f.write_str("the model catalog denies this model")?;
                if let Some(reason) = &self.reason {
                    write!(f, ": {reason}")?;
                }
                Ok(())
            }
            RefusalCause::NotInAllowList => {
                f.write_str("the model is not in its provider's allow list")
            }
            RefusalCause::InDenyList { pattern } => {
                write!(
                    f,
                    "the model matches {pattern:?} in its provider's deny list"
                )
            }
            RefusalCause::NoToolSupport => {
                f.write_str("the model does not support tool calling, which agent runs need")
            }
        }
    }
}

/// The effective `allow` and `deny` lists of one provider. A later file that
/// sets either list replaces the earlier one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProviderPolicy {
    pub(crate) allow: Option<Vec<ModelPattern>>,
    pub(crate) deny: Option<Vec<ModelPattern>>,
}

impl ProviderPolicy {
    pub(crate) fn outcome(&self, lower_model_id: &str) -> ProviderPolicyOutcome {
        if let Some(pattern) = self
            .deny
            .iter()
            .flatten()
            .find(|pattern| pattern.match_lower(lower_model_id).is_some())
        {
            return ProviderPolicyOutcome::InDenyList {
                pattern: pattern.as_str().to_owned(),
            };
        }
        match &self.allow {
            Some(allow)
                if !allow
                    .iter()
                    .any(|pattern| pattern.match_lower(lower_model_id).is_some()) =>
            {
                ProviderPolicyOutcome::NotInAllowList
            }
            _ => ProviderPolicyOutcome::Allowed,
        }
    }
}
