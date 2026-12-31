//! Whether the schema that a caller wants an answer in can be checked at all.

use std::collections::HashMap;

use serde_json::Value;

use super::invalid;
use crate::{ToolError, ToolResult};

/// Parts that a schema has once every reference is written out. An answer may have to be
/// held against each of them, so definitions that refer to each other twice, level by
/// level, would keep the check busy for hours.
const MAX_PARTS: usize = 100_000;
/// Objects, lists and references inside each other.
const MAX_DEPTH: usize = 256;

/// A schema that an answer can be checked against in a reasonable time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnswerSchema {
    /// Whether a definition leads back to itself.
    pub is_recursive: bool,
}

impl AnswerSchema {
    /// Refuses what is no JSON Schema, too large, or refers to something outside of it.
    pub fn check(schema: &Value) -> ToolResult<Self> {
        if !schema.is_object() {
            return Err(invalid("input.schema must be a JSON Schema object"));
        }
        let mut measure = Measure {
            root: schema,
            targets: HashMap::new(),
            is_recursive: false,
        };
        measure.size(schema, 0)?;
        jsonschema::validator_for(schema)
            .map_err(|error| invalid(format!("input.schema is no valid JSON Schema: {error}")))?;
        Ok(Self {
            is_recursive: measure.is_recursive,
        })
    }
}

fn too_large() -> ToolError {
    invalid(
        "input.schema is too large: with every $ref written out it has too many parts, or they are too deep inside each other",
    )
}

#[derive(Clone, Copy, Default)]
struct Size {
    parts: usize,
    depth: usize,
}

struct Measure<'a> {
    root: &'a Value,
    /// By the pointer of a reference. `None` while its target is being measured.
    targets: HashMap<String, Option<Size>>,
    is_recursive: bool,
}

impl Measure<'_> {
    fn size(&mut self, part: &Value, depth: usize) -> ToolResult<Size> {
        let mut size = Size { parts: 1, depth: 0 };
        let mut add = |inner: Size| {
            size.parts = size.parts.saturating_add(inner.parts);
            size.depth = size.depth.max(inner.depth + 1);
            if size.parts > MAX_PARTS || depth + size.depth > MAX_DEPTH {
                return Err(too_large());
            }
            Ok(())
        };
        // Before going further down, which takes room on the stack.
        if depth > MAX_DEPTH {
            return Err(too_large());
        }
        match part {
            Value::Array(items) => {
                for item in items {
                    add(self.size(item, depth + 1)?)?;
                }
            }
            Value::Object(fields) => {
                let is_root = std::ptr::eq(part, self.root);
                for (name, value) in fields {
                    match (name.as_str(), value) {
                        ("$ref", Value::String(target)) => add(self.target(target, depth + 1)?)?,
                        // Both would change what a reference means.
                        ("$dynamicRef" | "$recursiveRef", Value::String(_)) => {
                            return Err(invalid(format!(
                                "input.schema can't use {name}. Use $ref"
                            )));
                        }
                        ("$id", Value::String(_)) if !is_root => {
                            return Err(invalid("input.schema can have an $id only at the top"));
                        }
                        // They count where something refers to them.
                        ("$defs" | "definitions", _) if is_root => {}
                        _ => add(self.size(value, depth + 1)?)?,
                    }
                }
            }
            _ => {}
        }
        Ok(size)
    }

    fn target(&mut self, reference: &str, depth: usize) -> ToolResult<Size> {
        match self.targets.get(reference) {
            Some(Some(size)) => return Ok(*size),
            Some(None) => {
                self.is_recursive = true;
                return Ok(Size::default());
            }
            None => {}
        }
        let root = self.root;
        let target = reference
            .strip_prefix('#')
            .and_then(|pointer| percent_encoding::percent_decode_str(pointer).decode_utf8().ok())
            .and_then(|pointer| root.pointer(&pointer))
            .ok_or_else(|| {
                invalid(format!(
                    "input.schema refers to {reference}, which it doesn't have. A $ref looks like #/$defs/Name"
                ))
            })?;
        // The root is measured already, from the start.
        if std::ptr::eq(target, root) {
            self.is_recursive = true;
            return Ok(Size::default());
        }
        self.targets.insert(reference.to_owned(), None);
        let size = self.size(target, depth)?;
        self.targets.insert(reference.to_owned(), Some(size));
        Ok(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, json};

    /// Every definition refers twice to the next one.
    fn doubling(levels: usize) -> Value {
        let mut definitions = Map::new();
        for level in 0..levels {
            let next = json!({ "$ref": format!("#/$defs/L{}", level + 1) });
            definitions.insert(format!("L{level}"), json!({ "allOf": [next, next] }));
        }
        definitions.insert(format!("L{levels}"), json!({ "type": "object" }));
        json!({ "type": "object", "allOf": [{ "$ref": "#/$defs/L0" }], "$defs": definitions })
    }

    #[test]
    fn a_schema_that_grows_with_every_level_is_refused_at_once() {
        AnswerSchema::check(&doubling(8)).unwrap();
        let started = std::time::Instant::now();
        for levels in [26, 40, 60] {
            let error = AnswerSchema::check(&doubling(levels)).unwrap_err();
            assert!(error.to_string().contains("too large"), "{error}");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn a_long_chain_of_references_is_refused_in_any_order() {
        for reversed in [false, true] {
            let name = |index: usize| {
                let index = if reversed { 5000 - index } else { index };
                format!("L{index:04}")
            };
            let mut definitions = Map::new();
            let mut properties = Map::new();
            for index in 0..5000 {
                let next = json!({ "$ref": format!("#/$defs/{}", name(index + 1)) });
                definitions.insert(name(index), next.clone());
                properties.insert(name(index), next);
            }
            definitions.insert(name(5000), json!({ "type": "string" }));
            let schema =
                json!({ "type": "object", "properties": properties, "$defs": definitions });
            assert!(AnswerSchema::check(&schema).is_err());
        }
    }

    #[test]
    fn plain_and_recursive_references_work() {
        let is_recursive = |schema: Value| AnswerSchema::check(&schema).unwrap().is_recursive;
        let item = json!({ "$ref": "#/$defs/An%20item" });
        assert!(!is_recursive(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.com/order",
            "type": "object",
            "properties": { "first": item, "second": item },
            "$defs": { "An item": { "type": "object", "properties": { "$id": { "type": "string" } } } }
        })));
        let node = json!({ "$ref": "#/$defs/Node" });
        for schema in [
            json!({
                "type": "object",
                "properties": { "tree": node },
                "$defs": { "Node": { "type": "object", "properties": { "left": node, "right": node } } }
            }),
            json!({ "type": "object", "properties": { "next": { "$ref": "#" } } }),
        ] {
            assert!(is_recursive(schema));
        }
    }

    #[test]
    fn a_reference_that_is_not_in_the_schema_is_named() {
        for (schema, said) in [
            (json!({ "$ref": "#/$defs/Missing" }), "#/$defs/Missing"),
            (
                json!({ "$ref": "https://example.com/x.json" }),
                "https://example.com/x.json",
            ),
            (json!({ "$dynamicRef": "#node" }), "$dynamicRef"),
            (
                json!({ "properties": { "a": { "$id": "b", "type": "string" } } }),
                "$id",
            ),
            (json!({ "type": 7 }), "no valid JSON Schema"),
            (json!([]), "must be a JSON Schema object"),
        ] {
            let error = AnswerSchema::check(&schema).unwrap_err().to_string();
            assert!(error.contains(said), "{error}");
        }
    }
}
