//! A model's tool-call arguments, checked before any tool reads them.
//!
//! Every tool takes one JSON object. A model can still send anything: an object
//! cut off midway, an empty string, an array. Providers pass that on as they got
//! it, and the runtime stores it unchanged. Such a call fails before it reaches a
//! tool, with a message that shows the model what it sent and what was expected.

use serde_json::Value;

/// The most bytes of malformed arguments a failure quotes back to the model.
const EXCERPT_BYTES: usize = 512;

/// Whether `arguments` is one JSON object, the only shape a tool call may carry.
pub fn is_json_object(arguments: &[u8]) -> bool {
    matches!(
        serde_json::from_slice::<Value>(arguments),
        Ok(Value::Object(_))
    )
}

/// Why a call cannot run with `arguments`, in words for the model, or `None`
/// when they are one JSON object.
pub fn malformed_arguments_message(arguments: &[u8]) -> Option<String> {
    let problem = match serde_json::from_slice::<Value>(arguments) {
        Ok(Value::Object(_)) => return None,
        Ok(value) => format!("these are a JSON {}", json_kind(&value)),
        Err(error) => format!("these are not valid JSON ({error})"),
    };
    Some(format!(
        "Tool arguments must be one JSON object, but {problem}, so the tool was not called. \
         Arguments received: {}\nCall the tool again with one JSON object as its arguments.",
        excerpt(&String::from_utf8_lossy(arguments)),
    ))
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn excerpt(text: &str) -> String {
    if text.is_empty() {
        return "(nothing)".to_owned();
    }
    if text.len() <= EXCERPT_BYTES {
        return text.to_owned();
    }
    let mut end = EXCERPT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… ({} bytes in all)", &text[..end], text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_pass_and_everything_else_is_refused_with_what_was_sent() {
        assert!(malformed_arguments_message(br#"{"path":"README.md"}"#).is_none());
        assert!(malformed_arguments_message(b" {} ").is_none());

        let production = br#"{"jql\n</parameter": "", "key\n</parameter": "#;
        let message = malformed_arguments_message(production).expect("cut off");
        assert!(message.contains("not valid JSON (EOF while parsing a value"));
        assert!(message.contains(r#"{"jql\n</parameter": "", "key\n</parameter": "#));
        assert!(message.contains("the tool was not called"));

        for (arguments, kind) in [
            (&b"[]"[..], "a JSON array"),
            (b"\"text\"", "a JSON string"),
            (b"null", "a JSON null"),
            (b"7", "a JSON number"),
        ] {
            let message = malformed_arguments_message(arguments).expect("not an object");
            assert!(message.contains(kind), "{message}");
        }
        assert!(
            malformed_arguments_message(b"")
                .expect("empty")
                .contains("Arguments received: (nothing)")
        );
    }

    #[test]
    fn long_arguments_are_quoted_up_to_a_bound_on_a_character_boundary() {
        let long = format!("{{\"text\": \"{}", "é".repeat(EXCERPT_BYTES));
        let message = malformed_arguments_message(long.as_bytes()).expect("cut off");
        assert!(message.contains(&format!("… ({} bytes in all)", long.len())));
        assert!(message.len() < EXCERPT_BYTES + 400);
    }

    #[test]
    fn only_objects_are_json_objects() {
        assert!(is_json_object(b"{}"));
        for arguments in [&b""[..], b"[]", b"null", b"not-json", br#"{"a":"#] {
            assert!(!is_json_object(arguments));
        }
    }
}
