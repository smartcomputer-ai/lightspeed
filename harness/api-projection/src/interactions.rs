//! Conversions between harness interaction records and their public views.

use std::collections::BTreeMap;

use api::{
    InteractionAction, InteractionChoiceView, InteractionFieldInputView, InteractionFieldView,
    InteractionKind, InteractionValue,
};

/// Orders interaction ids by their counter; `interaction_10` sorts after `interaction_9`.
pub fn interaction_number(id: &harness::InteractionId) -> u64 {
    id.as_str()
        .strip_prefix("interaction_")
        .and_then(|number| number.parse().ok())
        .unwrap_or(u64::MAX)
}

pub fn interaction_kind_to_api(kind: harness::InteractionKind) -> InteractionKind {
    match kind {
        harness::InteractionKind::Approval => InteractionKind::Approval,
        harness::InteractionKind::Input => InteractionKind::Input,
    }
}

pub fn interaction_action_to_api(action: harness::InteractionAction) -> InteractionAction {
    match action {
        harness::InteractionAction::Accept => InteractionAction::Accept,
        harness::InteractionAction::Decline => InteractionAction::Decline,
    }
}

pub fn interaction_action_from_api(action: InteractionAction) -> harness::InteractionAction {
    match action {
        InteractionAction::Accept => harness::InteractionAction::Accept,
        InteractionAction::Decline => harness::InteractionAction::Decline,
    }
}

pub fn interaction_field_to_api(field: &harness::InteractionField) -> InteractionFieldView {
    InteractionFieldView {
        id: field.id.clone(),
        title: field.title.clone(),
        description: field.description.clone(),
        required: field.required,
        input: match &field.input {
            harness::InteractionFieldInput::Text { max_length } => {
                InteractionFieldInputView::Text {
                    max_length: *max_length,
                }
            }
            harness::InteractionFieldInput::Number {
                integer,
                minimum,
                maximum,
            } => InteractionFieldInputView::Number {
                integer: *integer,
                minimum: minimum.clone(),
                maximum: maximum.clone(),
            },
            harness::InteractionFieldInput::Boolean => InteractionFieldInputView::Boolean,
            harness::InteractionFieldInput::Choice {
                options,
                multiple,
                allow_other,
            } => InteractionFieldInputView::Choice {
                options: options
                    .iter()
                    .map(|option| InteractionChoiceView {
                        value: option.value.clone(),
                        label: option.label.clone(),
                    })
                    .collect(),
                multiple: *multiple,
                allow_other: *allow_other,
            },
        },
    }
}

pub fn interaction_value_to_api(value: &harness::InteractionValue) -> InteractionValue {
    match value {
        harness::InteractionValue::Boolean(value) => InteractionValue::Boolean(*value),
        harness::InteractionValue::Number(value) => InteractionValue::Number(value.clone()),
        harness::InteractionValue::Text(value) => InteractionValue::Text(value.clone()),
        harness::InteractionValue::List(values) => InteractionValue::List(values.clone()),
    }
}

pub fn interaction_value_from_api(value: &InteractionValue) -> harness::InteractionValue {
    match value {
        InteractionValue::Boolean(value) => harness::InteractionValue::Boolean(*value),
        InteractionValue::Number(value) => harness::InteractionValue::Number(value.clone()),
        InteractionValue::Text(value) => harness::InteractionValue::Text(value.clone()),
        InteractionValue::List(values) => harness::InteractionValue::List(values.clone()),
    }
}

pub fn interaction_values_to_api(
    values: &harness::InteractionValues,
) -> BTreeMap<String, InteractionValue> {
    values
        .iter()
        .map(|(key, value)| (key.clone(), interaction_value_to_api(value)))
        .collect()
}

pub fn interaction_values_from_api(
    values: &BTreeMap<String, InteractionValue>,
) -> harness::InteractionValues {
    values
        .iter()
        .map(|(key, value)| (key.clone(), interaction_value_from_api(value)))
        .collect()
}

pub fn interaction_field_from_api(field: &InteractionFieldView) -> harness::InteractionField {
    harness::InteractionField {
        id: field.id.clone(),
        title: field.title.clone(),
        description: field.description.clone(),
        required: field.required,
        input: match &field.input {
            InteractionFieldInputView::Text { max_length } => {
                harness::InteractionFieldInput::Text {
                    max_length: *max_length,
                }
            }
            InteractionFieldInputView::Number {
                integer,
                minimum,
                maximum,
            } => harness::InteractionFieldInput::Number {
                integer: *integer,
                minimum: minimum.clone(),
                maximum: maximum.clone(),
            },
            InteractionFieldInputView::Boolean => harness::InteractionFieldInput::Boolean,
            InteractionFieldInputView::Choice {
                options,
                multiple,
                allow_other,
            } => harness::InteractionFieldInput::Choice {
                options: options
                    .iter()
                    .map(|option| harness::InteractionChoice {
                        value: option.value.clone(),
                        label: option.label.clone(),
                    })
                    .collect(),
                multiple: *multiple,
                allow_other: *allow_other,
            },
        },
    }
}
