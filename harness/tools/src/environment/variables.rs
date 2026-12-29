//! Variables of an environment that a command went without.
//!
//! One secret that cannot be delivered does not stop a command. A program may
//! then find another login on the machine and use that, so the model hears it
//! with the result of the command and not only when something fails.

use serde::{Deserialize, Serialize};

/// Most missing variables the text of one result names. The structured
/// result has all of them.
const MAX_NAMED_VARIABLES: usize = 20;

/// A variable of the environment that a command was started without.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MissingVariable {
    pub name: String,
    /// Why it is missing, such as `credential jira has expired`. Never
    /// holds a secret.
    pub reason: String,
}

impl MissingVariable {
    pub fn new(name: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            reason: reason.into(),
        }
    }
}

/// One sentence per missing variable, such as `Started without JIRA_TOKEN:
/// credential jira has expired.`
pub fn missing_variable_sentences(missing: &[MissingVariable]) -> Vec<String> {
    let mut sentences: Vec<_> = missing
        .iter()
        .take(MAX_NAMED_VARIABLES)
        .map(|variable| {
            let reason = variable
                .reason
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "Started without {}: {}.",
                variable.name,
                reason.trim_end_matches('.')
            )
        })
        .collect();
    if missing.len() > MAX_NAMED_VARIABLES {
        sentences.push(format!(
            "Started without {} more variables of this environment.",
            missing.len() - MAX_NAMED_VARIABLES
        ));
    }
    sentences
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_missing_variable_is_a_sentence_until_the_list_is_long() {
        assert!(missing_variable_sentences(&[]).is_empty());
        assert_eq!(
            missing_variable_sentences(&[
                MissingVariable::new("JIRA_TOKEN", "credential jira has expired"),
                MissingVariable::new("KEY", "it is gone.\nReally."),
            ]),
            [
                "Started without JIRA_TOKEN: credential jira has expired.",
                "Started without KEY: it is gone. Really.",
            ]
        );
        let many: Vec<_> = (0..MAX_NAMED_VARIABLES + 3)
            .map(|index| MissingVariable::new(format!("V{index}"), "gone"))
            .collect();
        let sentences = missing_variable_sentences(&many);
        assert_eq!(sentences.len(), MAX_NAMED_VARIABLES + 1);
        assert_eq!(
            sentences.last().unwrap(),
            "Started without 3 more variables of this environment."
        );
    }
}
