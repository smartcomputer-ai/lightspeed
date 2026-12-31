//! JSON that satisfies the caller's schema.
//!
//! The caller may use all of JSON Schema. The strict modes of the providers take only a
//! part of it and refuse the rest, so [`strict_copy`] says whether a schema is in that part.
//! Any other schema goes into the instructions. The answer is checked in both cases.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use tools::model_call::AnswerSchema;

use super::ModelCallError;

/// Whose rules a strict schema has to follow.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Rules {
    OpenAi,
    Anthropic,
}

/// Objects nested deeper than this are refused by OpenAI.
const MAX_DEPTH: usize = 10;
/// Values that may be of several types. Anthropic compiles no more of them.
const MAX_UNIONS: usize = 16;
/// Values of all enums together at OpenAI.
const MAX_ENUM_VALUES: usize = 1000;

pub(super) fn instruction(schema: &Value) -> String {
    // Models like to put a list into an object.
    let outermost = match &schema["type"] {
        Value::String(kind) if kind != "object" => {
            format!(" Its outermost value is of type {kind}, not an object.")
        }
        _ => String::new(),
    };
    format!(
        "Answer with JSON only: no other text and no code fence.{outermost} The JSON must satisfy this JSON Schema:\n{schema}"
    )
}

pub(super) fn is_object(schema: &Value) -> bool {
    schema["type"] == "object"
}

/// The schema for a provider's strict mode, or `None` if that would refuse it or lose
/// something.
///
/// Objects are closed where the caller left that open, because both strict modes ask for
/// it. An answer without additional properties satisfies the caller's schema too. Optional
/// properties are never made required: `null` in their place would break the schema, and
/// older Claude models skip them although there is a value.
pub(super) fn strict_copy(schema: &Value, rules: Rules) -> Option<Value> {
    if !is_object(schema) {
        return None;
    }
    let mut strict = Strict {
        rules,
        unions: 0,
        enum_values: 0,
        references: BTreeSet::new(),
        definitions: BTreeMap::new(),
    };
    let copy = strict.copy(schema, 0)?;
    let known = |name: &String| strict.definitions.contains_key(name);
    let fits = strict.unions <= MAX_UNIONS
        && strict.enum_values <= MAX_ENUM_VALUES
        && strict.references.iter().all(known)
        && strict.definitions.values().flatten().all(known)
        && !is_recursive(strict.definitions);
    fits.then_some(copy)
}

struct Strict {
    rules: Rules,
    unions: usize,
    enum_values: usize,
    /// The definitions that the part being copied refers to.
    references: BTreeSet<String>,
    /// The same for each definition.
    definitions: BTreeMap<String, BTreeSet<String>>,
}

impl Strict {
    fn copy(&mut self, schema: &Value, depth: usize) -> Option<Value> {
        let schema = schema.as_object()?;
        let openai = self.rules == Rules::OpenAi;
        let names = |name: &str| match &schema.get("type") {
            Some(Value::String(one)) => one == name,
            Some(Value::Array(types)) => types.iter().any(|one| one == name),
            _ => false,
        };
        let is_object = names("object");
        if depth > MAX_DEPTH || (schema.contains_key("properties") && !is_object) {
            return None;
        }
        let mut copy = Map::new();
        for (keyword, value) in schema {
            let value = match keyword.as_str() {
                // Notes that change no answer.
                "$schema" | "$comment" | "default" | "examples" | "additionalProperties" => {
                    if keyword == "additionalProperties" && value != &Value::Bool(false) {
                        return None;
                    }
                    continue;
                }
                "title" | "description" | "minLength" | "maxLength" => value.clone(),
                "type" => {
                    self.unions += usize::from(value.is_array());
                    value.clone()
                }
                "enum" => {
                    let values = value.as_array()?;
                    if values
                        .iter()
                        .any(|value| value.is_array() || value.is_object())
                    {
                        return None;
                    }
                    self.enum_values += values.len();
                    value.clone()
                }
                "const" if !value.is_array() && !value.is_object() => value.clone(),
                "required" => value.clone(),
                "properties" => self.copy_each(value, depth + 1)?,
                "items" => self.copy(value, depth)?,
                "anyOf" => {
                    self.unions += 1;
                    let branches = value.as_array()?.iter();
                    Value::Array(
                        branches
                            .map(|branch| self.copy(branch, depth))
                            .collect::<Option<_>>()?,
                    )
                }
                "$ref" => {
                    let target = value.as_str()?;
                    let name = target
                        .strip_prefix("#/$defs/")
                        .or_else(|| target.strip_prefix("#/definitions/"))?;
                    self.references.insert(name.to_owned());
                    value.clone()
                }
                "$defs" | "definitions" if depth == 0 => {
                    let outer = std::mem::take(&mut self.references);
                    let mut copies = Map::new();
                    for (name, definition) in value.as_object()? {
                        copies.insert(name.clone(), self.copy(definition, 1)?);
                        let references = std::mem::take(&mut self.references);
                        self.definitions.insert(name.clone(), references);
                    }
                    self.references = outer;
                    Value::Object(copies)
                }
                "format"
                    if value.as_str().is_some_and(|format| {
                        matches!(
                            format,
                            "date-time"
                                | "time"
                                | "date"
                                | "duration"
                                | "email"
                                | "hostname"
                                | "ipv4"
                                | "ipv6"
                                | "uuid"
                        )
                    }) =>
                {
                    value.clone()
                }
                "minItems" if openai || value.as_u64().is_some_and(|least| least <= 1) => {
                    value.clone()
                }
                "maxItems" | "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum"
                | "multipleOf"
                    if openai =>
                {
                    value.clone()
                }
                _ => return None,
            };
            copy.insert(keyword.clone(), value);
        }
        let stands_alone = ["$ref", "anyOf"]
            .into_iter()
            .find(|keyword| copy.contains_key(*keyword));
        match stands_alone {
            Some(alone)
                if copy
                    .keys()
                    .any(|keyword| keyword != alone && !is_note(keyword, alone)) =>
            {
                return None;
            }
            None if !copy.contains_key("type") => return None,
            _ => {}
        }
        if is_object {
            let properties = copy.get("properties")?.as_object()?;
            let required = copy.get("required")?.as_array()?;
            let complete = !properties.is_empty()
                && required.len() == properties.len()
                && required.iter().all(|name| {
                    name.as_str()
                        .is_some_and(|name| properties.contains_key(name))
                });
            if !complete {
                return None;
            }
            copy.insert("additionalProperties".to_owned(), Value::Bool(false));
        }
        let is_mixed = copy.get("type").is_some_and(Value::is_array);
        let is_fixed = copy.contains_key("enum") || copy.contains_key("const");
        if (names("array") && !copy.contains_key("items")) || (!openai && is_mixed && is_fixed) {
            return None;
        }
        Some(Value::Object(copy))
    }

    fn copy_each(&mut self, schemas: &Value, depth: usize) -> Option<Value> {
        let copies = schemas
            .as_object()?
            .iter()
            .map(|(name, schema)| Some((name.clone(), self.copy(schema, depth)?)))
            .collect::<Option<Map<_, _>>>()?;
        Some(Value::Object(copies))
    }
}

/// OpenAI takes nothing next to `$ref`.
fn is_note(keyword: &str, alone: &str) -> bool {
    alone == "anyOf" && matches!(keyword, "title" | "description")
}

/// Whether a definition leads back to itself. Takes away definitions that refer to nothing
/// that is left, until none is left or none can go.
fn is_recursive(mut definitions: BTreeMap<String, BTreeSet<String>>) -> bool {
    loop {
        let left = definitions.keys().cloned().collect::<BTreeSet<_>>();
        definitions.retain(|_, references| !references.is_disjoint(&left));
        if definitions.len() == left.len() {
            return !left.is_empty();
        }
    }
}

/// Refuses a schema that no answer can be checked against.
pub(super) fn shape(schema: &Value) -> Result<AnswerSchema, ModelCallError> {
    AnswerSchema::check(schema).map_err(super::refused)
}

/// Reads the answer and checks it against the caller's own schema, which takes a moment for
/// a large one.
pub(super) async fn checked(
    text: String,
    schema: Value,
    shape: AnswerSchema,
) -> Result<Value, ModelCallError> {
    tokio::task::spawn_blocking(move || check(text, &schema, shape))
        .await
        .map_err(|error| {
            ModelCallError::invalid_output(format!("the answer could not be checked: {error}"))
        })?
}

fn check(text: String, schema: &Value, shape: AnswerSchema) -> Result<Value, ModelCallError> {
    let invalid = |message: String, text: String| {
        Err(ModelCallError::invalid_output(message).with_partial_text(text))
    };
    let answer = match serde_json::from_str::<Value>(without_fence(&text)) {
        Ok(answer) => answer,
        Err(error) => return invalid(format!("the answer is no JSON: {error}"), text),
    };
    let validator = match jsonschema::validator_for(schema) {
        Ok(validator) => validator,
        Err(error) => {
            return Err(ModelCallError::invalid_request(format!(
                "input.schema is no valid JSON Schema: {error}"
            )));
        }
    };
    if validator.is_valid(&answer) {
        return Ok(answer);
    }
    // Looking for the place doubles its work with every level of a recursive schema.
    // Whether an answer is valid is remembered for each part of it.
    if shape.is_recursive {
        return invalid("the answer doesn't match input.schema".to_owned(), text);
    }
    let failure = validator.validate(&answer).err().map(|error| {
        let path = error.instance_path().to_string();
        let place = if path.is_empty() { "the answer" } else { &path };
        format!(
            "the answer doesn't match input.schema at {place}: {}",
            error.masked()
        )
    });
    invalid(
        failure.unwrap_or_else(|| "the answer doesn't match input.schema".to_owned()),
        text,
    )
}

/// The text inside a code fence around the whole answer.
fn without_fence(text: &str) -> &str {
    let text = text.trim();
    text.strip_prefix("```")
        .and_then(|rest| rest.strip_suffix("```"))
        .and_then(|rest| rest.split_once('\n'))
        .filter(|(language, _)| language.trim().chars().all(char::is_alphanumeric))
        .map_or(text, |(_, inner)| inner.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn is_strict(schema: Value) -> [bool; 2] {
        [Rules::OpenAi, Rules::Anthropic].map(|rules| strict_copy(&schema, rules).is_some())
    }

    #[test]
    fn an_open_object_is_closed_for_strict_mode() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "items": { "type": "array", "items": { "$ref": "#/$defs/Item" } },
                "kind": { "type": ["string", "null"], "default": null }
            },
            "required": ["items", "kind"],
            "$defs": { "Item": { "type": "object", "properties": { "n": { "type": "integer" } }, "required": ["n"] } }
        });
        for rules in [Rules::OpenAi, Rules::Anthropic] {
            assert_eq!(
                strict_copy(&schema, rules).unwrap(),
                json!({
                    "type": "object",
                    "properties": {
                        "items": { "type": "array", "items": { "$ref": "#/$defs/Item" } },
                        "kind": { "type": ["string", "null"] }
                    },
                    "required": ["items", "kind"],
                    "additionalProperties": false,
                    "$defs": { "Item": { "type": "object", "properties": { "n": { "type": "integer" } }, "required": ["n"], "additionalProperties": false } }
                })
            );
        }
    }

    #[test]
    fn strict_mode_is_left_out_for_what_it_refuses_or_loses() {
        let with = |property: Value| json!({ "type": "object", "properties": { "a": property }, "required": ["a"] });
        assert_eq!(is_strict(with(json!({ "type": "string" }))), [true; 2]);
        for only_openai in [
            json!({ "type": "integer", "minimum": 1 }),
            json!({ "type": ["string", "null"], "enum": ["a", null] }),
        ] {
            assert_eq!(is_strict(with(only_openai)), [true, false]);
        }
        for refused in [
            json!({}),
            json!(true),
            json!({ "enum": ["a"] }),
            json!({ "type": "object" }),
            json!({ "type": "array" }),
            json!({ "type": "object", "properties": {}, "additionalProperties": { "type": "string" } }),
            json!({ "type": "object", "properties": { "b": { "type": "string" } } }),
            json!({ "oneOf": [{ "type": "string" }] }),
            json!({ "type": "string", "pattern": "^(?=a)" }),
            json!({ "type": "string", "format": "iban" }),
            json!({ "$ref": "#/$defs/Missing" }),
            json!({ "$ref": "#" }),
        ] {
            assert_eq!(is_strict(with(refused.clone())), [false; 2], "{refused}");
        }
        assert_eq!(
            is_strict(json!({ "type": "array", "items": { "type": "string" } })),
            [false; 2]
        );
        let recursive = json!({
            "type": "object",
            "properties": { "tree": { "$ref": "#/$defs/Node" } },
            "required": ["tree"],
            "$defs": { "Node": {
                "type": "object",
                "properties": { "children": { "type": "array", "items": { "$ref": "#/$defs/Node" } } },
                "required": ["children"]
            } }
        });
        assert_eq!(is_strict(recursive), [false; 2]);
    }

    #[test]
    fn only_a_fence_around_the_whole_answer_is_taken_off() {
        let schema = json!({ "type": "object", "required": ["a"] });
        for text in [
            "{\"a\":1}",
            " ```json\n{\"a\":1}\n``` ",
            "```\n{\"a\":1}```",
        ] {
            assert_eq!(
                check(text.to_owned(), &schema, shape(&schema).unwrap()).unwrap(),
                json!({ "a": 1 }),
                "{text}"
            );
        }
        for text in ["Here it is: {\"a\":1}", "{\"b\":1}", "", "```{\"a\":1}```x"] {
            let error = check(text.to_owned(), &schema, shape(&schema).unwrap()).unwrap_err();
            assert_eq!(
                error.kind,
                tools::model_call::ModelCallErrorKind::InvalidOutput
            );
            assert_eq!(error.partial_text.as_deref().unwrap_or(""), text);
        }
    }

    #[test]
    fn a_deep_answer_to_a_recursive_schema_is_checked_at_once() {
        let node = json!({ "$ref": "#/$defs/Node" });
        let half = json!({ "properties": { "next": node } });
        let schema = json!({
            "type": "object",
            "properties": { "tree": node },
            "$defs": { "Node": { "type": "object", "allOf": [half, half] } }
        });
        let nested = |innermost: Value| {
            let tree = (0..60).fold(innermost, |tree, _| json!({ "next": tree }));
            json!({ "tree": tree }).to_string()
        };
        let shape = shape(&schema).unwrap();
        let started = std::time::Instant::now();
        assert!(check(nested(json!({})), &schema, shape).is_ok());
        assert!(check(nested(json!(7)), &schema, shape).is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
}
