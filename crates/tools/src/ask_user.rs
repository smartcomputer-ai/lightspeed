//! A question for whoever answers the session, asked without waiting. The
//! harness keeps it open as a non-blocking interaction; the answer reaches the
//! session later as input.

use std::collections::BTreeSet;

use crate::{ToolError, ToolResult, definitions::output_schema_for, runtime::FunctionDefinition};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const ASK_USER_TOOL_ID: &str = "interaction.ask_user";
/// Options one question may offer.
pub const MAX_ASK_USER_OPTIONS: usize = 10;
/// The id of the one field an answer fills.
pub const ANSWER_FIELD_ID: &str = "answer";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskUserArgs {
    pub question: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub multiple: bool,
}

impl AskUserArgs {
    pub fn validate(&self) -> ToolResult<()> {
        let invalid = |message: String| Err(ToolError::InvalidRequest { message });
        if let Err(message) = harness::validate_interaction_message(&self.question) {
            return invalid(format!("question: {message}"));
        }
        if self.options.len() > MAX_ASK_USER_OPTIONS {
            return invalid(format!("offer at most {MAX_ASK_USER_OPTIONS} options"));
        }
        if self.multiple && self.options.is_empty() {
            return invalid("multiple requires options".to_owned());
        }
        let mut seen = BTreeSet::new();
        for option in &self.options {
            if option.trim().is_empty() {
                return invalid("options must not be empty".to_owned());
            }
            if !seen.insert(option.as_str()) {
                return invalid(format!("option `{option}` is repeated"));
            }
        }
        harness::validate_interaction_fields(&self.fields()).or_else(invalid)
    }

    /// The one field an answer fills: a choice among the options, open to the
    /// responder's own words, or free text when there are no options.
    pub fn fields(&self) -> Vec<harness::InteractionField> {
        let input = if self.options.is_empty() {
            harness::InteractionFieldInput::Text { max_length: None }
        } else {
            harness::InteractionFieldInput::Choice {
                options: self
                    .options
                    .iter()
                    .map(|option| harness::InteractionChoice {
                        value: option.clone(),
                        label: None,
                    })
                    .collect(),
                multiple: self.multiple,
                allow_other: true,
            }
        };
        vec![harness::InteractionField {
            id: ANSWER_FIELD_ID.to_owned(),
            title: None,
            description: None,
            required: true,
            input,
        }]
    }

    pub fn effect(&self) -> harness::ToolEffect {
        harness::interaction_request_effect(&self.question, &self.fields())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AskUserStatus {
    /// The question is open; its answer arrives later as a user message.
    Posted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct AskUserOutput {
    pub status: AskUserStatus,
}

pub const ASK_USER_RECEIPT: &str = "Question posted. The answer arrives later as a user message, starting a new run if none is active. Continue with work that does not depend on it, or end your turn.";

pub(crate) fn definition() -> FunctionDefinition {
    FunctionDefinition::new(
        "ask_user",
        "Ask the user a question without waiting for the answer. The question stays open after this run ends, and the answer arrives later as a user message. Offer options when a few answers are likely; the user can always answer in their own words. Ask only what you cannot reasonably decide yourself, and do not repeat the question in your reply.",
        json!({
            "type": "object",
            "properties": {
                "question": { "type": "string", "minLength": 1, "description": "The question, complete enough to answer without other context." },
                "options": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "maxItems": MAX_ASK_USER_OPTIONS,
                    "description": "Suggested answers to choose from."
                },
                "multiple": { "type": "boolean", "description": "Whether several options may be chosen. Requires options." }
            },
            "required": ["question"],
            "additionalProperties": false
        }),
    )
    .with_output_schema(output_schema_for::<AskUserOutput>())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(question: &str, options: &[&str], multiple: bool) -> AskUserArgs {
        AskUserArgs {
            question: question.to_owned(),
            options: options.iter().map(|option| (*option).to_owned()).collect(),
            multiple,
        }
    }

    #[test]
    fn a_question_with_options_offers_them_and_the_responders_own_words() {
        let ask = args("Which pattern?", &["Glider", "Blinker"], false);
        ask.validate().expect("valid");
        let fields = ask.fields();
        assert_eq!(fields.len(), 1);
        assert!(matches!(
            &fields[0].input,
            harness::InteractionFieldInput::Choice {
                options,
                multiple: false,
                allow_other: true,
            } if options.len() == 2
        ));
        assert_eq!(ask.effect().kind, harness::INTERACTION_REQUEST_EFFECT_KIND);
        assert!(matches!(
            args("Anything else?", &[], false).fields()[0].input,
            harness::InteractionFieldInput::Text { .. }
        ));
    }

    #[test]
    fn questions_and_options_are_bounded() {
        assert!(args(" ", &[], false).validate().is_err());
        assert!(args("Pick", &[], true).validate().is_err());
        assert!(args("Pick", &["a", "a"], false).validate().is_err());
        assert!(args("Pick", &[""], false).validate().is_err());
        let many = (0..=MAX_ASK_USER_OPTIONS)
            .map(|index| index.to_string())
            .collect::<Vec<_>>();
        let many = many.iter().map(String::as_str).collect::<Vec<_>>();
        assert!(args("Pick", &many, false).validate().is_err());
        assert!(
            args(
                &"x".repeat(harness::MAX_INTERACTION_TEXT_BYTES + 1),
                &[],
                false
            )
            .validate()
            .is_err()
        );
    }
}
