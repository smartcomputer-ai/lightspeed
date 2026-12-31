//! What run preparation resolved about a run's model.
//!
//! These facts come from outside the harness (a model catalog, a provider's model
//! listing, deployment files) and are recorded on the accepted run, so planning and
//! replay read them from the log and never ask anyone again.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    CompactionPolicy, ContextEntryInput, DomainError, ModelSelection,
    media::{MediaKind, input_media_kind},
};

/// A kind of input a model reads. A model that is described at all reads text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelInputType {
    Text,
    Image,
    Pdf,
    Audio,
}

/// Values the run's model supplies for settings its session and run leave unset.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSettingDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionPolicy>,
}

impl ModelSettingDefaults {
    pub fn is_empty(&self) -> bool {
        self.reasoning_effort.is_none()
            && self.max_output_tokens.is_none()
            && self.compaction.is_none()
    }
}

/// What run preparation resolved about the run's model. A fact about the run rather
/// than a request from its caller, so it sits beside `run_config` and outside
/// submission identity: a retried submission that resolves different facts is still
/// the same submission. Every field is optional, and an absent one is unknown.
///
/// Flattened into the run records that carry it, so a run recorded when the input
/// limit was the only fact (a top-level `input_limit_tokens`) decodes unchanged.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunModelFacts {
    /// The input capacity of the run's model. Absent when nothing describes it, or
    /// when the session declares a limit for that model, which then applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limit_tokens: Option<u32>,
    /// What the run's model reads. Absent when nothing describes the model; adapters
    /// then keep the media route of their dialect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_types: Option<BTreeSet<ModelInputType>>,
    /// Settings the model supplies where the session and run leave them unset.
    #[serde(default, skip_serializing_if = "ModelSettingDefaults::is_empty")]
    pub model_defaults: ModelSettingDefaults,
}

impl RunModelFacts {
    pub fn is_empty(&self) -> bool {
        self.input_limit_tokens.is_none()
            && self.input_types.is_none()
            && self.model_defaults.is_empty()
    }

    /// Whether `kind` media is known to be unreadable by the run's model. Nothing is
    /// refused when the model's input types are unknown.
    pub fn refuses(&self, kind: MediaKind) -> bool {
        let Some(types) = &self.input_types else {
            return false;
        };
        let needed = match kind {
            MediaKind::Image => ModelInputType::Image,
            MediaKind::Document => ModelInputType::Pdf,
        };
        !types.contains(&needed)
    }
}

/// Structural checks on the facts a run request carries. Run preparation resolves
/// them, so a failure here is a defect in what prepared the run, and the run is
/// refused rather than recorded with facts that planning cannot use.
pub(crate) fn validate_run_model_facts(
    facts: &RunModelFacts,
    run_model: &ModelSelection,
) -> Result<(), DomainError> {
    if facts.input_limit_tokens == Some(0) {
        return Err(DomainError::InvariantViolation(
            "input_limit_tokens must be positive".to_owned(),
        ));
    }
    if let Some(types) = &facts.input_types
        && !types.contains(&ModelInputType::Text)
    {
        return Err(DomainError::InvariantViolation(
            "input_types must include text when set".to_owned(),
        ));
    }
    let defaults = &facts.model_defaults;
    if defaults.max_output_tokens == Some(0) {
        return Err(DomainError::InvariantViolation(
            "the model's default max_output_tokens must be positive".to_owned(),
        ));
    }
    if defaults
        .reasoning_effort
        .as_ref()
        .is_some_and(|effort| effort.trim().is_empty())
    {
        return Err(DomainError::InvariantViolation(
            "the model's default reasoning_effort must be a non-empty string when set".to_owned(),
        ));
    }
    if let Some(policy) = &defaults.compaction {
        crate::validate_compaction_for_api_kind(policy, &run_model.api_kind).map_err(|error| {
            DomainError::InvariantViolation(format!(
                "the model's default compaction does not suit this run: {}",
                error.message()
            ))
        })?;
    }
    Ok(())
}

/// Why `model` cannot read input the request attaches, or `None` when it can or when
/// what it reads is unknown. Names the media types refused, as the adapters word the
/// same refusal when they meet it at request time.
pub fn unreadable_input_message(
    facts: &RunModelFacts,
    model: &str,
    input: &[ContextEntryInput],
) -> Option<String> {
    let types = facts.input_types.as_ref()?;
    let limitation = match (
        types.contains(&ModelInputType::Image),
        types.contains(&ModelInputType::Pdf),
    ) {
        (false, false) => "accepts text only",
        (true, false) => "does not accept PDFs",
        (false, true) => "does not accept images",
        (true, true) => return None,
    };
    let mut media_types = Vec::<String>::new();
    let mut count = 0usize;
    for entry in input {
        let Some(kind) = input_media_kind(entry) else {
            continue;
        };
        if !facts.refuses(kind) {
            continue;
        }
        count += 1;
        let media_type = entry
            .content
            .media_type
            .as_deref()
            .map(crate::media::normalized_media_type)
            .unwrap_or_else(|| kind.label().to_owned());
        if !media_types.contains(&media_type) {
            media_types.push(media_type);
        }
    }
    match count {
        0 => None,
        1 => Some(format!(
            "{model} {limitation}, so the attached {} cannot be sent",
            media_types.join(", ")
        )),
        count => Some(format!(
            "{model} {limitation}, so the {count} attachments ({}) cannot be sent",
            media_types.join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlobRef, ContentRef, ContextEntryKind, ContextMessageRole, ProviderApiKind};

    fn attachment(media_type: &str) -> ContextEntryInput {
        ContextEntryInput {
            origin: None,
            kind: ContextEntryKind::Message {
                role: ContextMessageRole::User,
            },
            content: ContentRef {
                content_ref: BlobRef::from_bytes(media_type.as_bytes()),
                media_type: Some(media_type.to_owned()),
                provider_kind: None,
            },
            preview: None,
            provenance_ref: None,
            token_estimate: None,
        }
    }

    fn facts(types: &[ModelInputType]) -> RunModelFacts {
        RunModelFacts {
            input_types: Some(types.iter().copied().collect()),
            ..RunModelFacts::default()
        }
    }

    fn model(api_kind: ProviderApiKind) -> ModelSelection {
        ModelSelection {
            api_kind,
            provider_id: "openai".to_owned(),
            model: "gpt-test".to_owned(),
        }
    }

    #[test]
    fn unknown_input_types_refuse_nothing() {
        let facts = RunModelFacts::default();
        assert!(!facts.refuses(MediaKind::Image));
        assert!(!facts.refuses(MediaKind::Document));
        assert_eq!(
            unreadable_input_message(&facts, "m", &[attachment("application/pdf")]),
            None
        );
    }

    #[test]
    fn known_input_types_name_what_the_model_cannot_read() {
        let images_only = facts(&[ModelInputType::Text, ModelInputType::Image]);
        assert!(!images_only.refuses(MediaKind::Image));
        assert!(images_only.refuses(MediaKind::Document));
        assert_eq!(
            unreadable_input_message(
                &images_only,
                "deepseek-v4",
                &[attachment("image/png"), attachment("application/pdf")]
            )
            .as_deref(),
            Some(
                "deepseek-v4 does not accept PDFs, so the attached application/pdf cannot be sent"
            )
        );
        let text_only = facts(&[ModelInputType::Text]);
        assert_eq!(
            unreadable_input_message(
                &text_only,
                "m",
                &[attachment("image/png"), attachment("application/pdf")]
            )
            .as_deref(),
            Some(
                "m accepts text only, so the 2 attachments (image/png, application/pdf) cannot be sent"
            )
        );
        assert_eq!(
            unreadable_input_message(&text_only, "m", &[attachment("text/plain")]),
            None
        );
    }

    #[test]
    fn invalid_model_facts_are_refused() {
        let completions = model(ProviderApiKind::OpenAiCompletions);
        assert!(validate_run_model_facts(&RunModelFacts::default(), &completions).is_ok());
        for facts in [
            RunModelFacts {
                input_limit_tokens: Some(0),
                ..RunModelFacts::default()
            },
            facts(&[]),
            facts(&[ModelInputType::Image]),
            RunModelFacts {
                model_defaults: ModelSettingDefaults {
                    max_output_tokens: Some(0),
                    ..ModelSettingDefaults::default()
                },
                ..RunModelFacts::default()
            },
            RunModelFacts {
                model_defaults: ModelSettingDefaults {
                    reasoning_effort: Some("  ".to_owned()),
                    ..ModelSettingDefaults::default()
                },
                ..RunModelFacts::default()
            },
            RunModelFacts {
                model_defaults: ModelSettingDefaults {
                    compaction: Some(CompactionPolicy::ProviderTriggered {
                        compact_threshold_tokens: None,
                    }),
                    ..ModelSettingDefaults::default()
                },
                ..RunModelFacts::default()
            },
        ] {
            assert!(
                validate_run_model_facts(&facts, &completions).is_err(),
                "{facts:?} should be refused"
            );
        }
        let triggered = RunModelFacts {
            model_defaults: ModelSettingDefaults {
                compaction: Some(CompactionPolicy::ProviderTriggered {
                    compact_threshold_tokens: None,
                }),
                ..ModelSettingDefaults::default()
            },
            ..RunModelFacts::default()
        };
        assert!(
            validate_run_model_facts(&triggered, &model(ProviderApiKind::OpenAiResponses)).is_ok()
        );
    }

    #[test]
    fn input_types_serialize_in_snake_case_and_order() {
        let facts = facts(&[
            ModelInputType::Pdf,
            ModelInputType::Text,
            ModelInputType::Image,
        ]);
        assert_eq!(
            serde_json::to_value(&facts).unwrap(),
            serde_json::json!({ "input_types": ["text", "image", "pdf"] })
        );
        assert_eq!(
            serde_json::to_value(RunModelFacts::default()).unwrap(),
            serde_json::json!({})
        );
    }
}
