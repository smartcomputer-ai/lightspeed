//! Function-call arguments, as a model sends them and as a later request replays them.

/// The arguments to store for a function call. Absent or blank arguments mean
/// none, which some servers send for a tool without parameters. Anything else
/// is kept as sent, even when it is not JSON: the runtime refuses such a call
/// before it reaches a tool and tells the model why.
pub(crate) fn observed(arguments: Option<&str>) -> &str {
    match arguments {
        Some(text) if !text.trim().is_empty() => text,
        _ => "{}",
    }
}

/// Make an earlier call's arguments safe to send again. Servers that render
/// history through a chat template (vLLM, and providers built on it) parse
/// every replayed call's arguments as an object and refuse the whole request
/// otherwise, so one malformed call would fail every later request of the
/// session. Anything but one JSON object is replayed as `{}`: the call's
/// failed result already tells the model what it sent. The stored call keeps
/// the original.
pub(crate) fn replayable(arguments: &mut Option<String>) {
    if !arguments
        .as_deref()
        .is_some_and(|text| tools::arguments::is_json_object(text.as_bytes()))
    {
        *arguments = Some("{}".to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_arguments_are_none_and_everything_else_is_kept() {
        assert_eq!(observed(None), "{}");
        assert_eq!(observed(Some("")), "{}");
        assert_eq!(observed(Some("  \n")), "{}");
        assert_eq!(observed(Some("[]")), "[]");
        assert_eq!(observed(Some(r#"{"a":"#)), r#"{"a":"#);
    }

    #[test]
    fn only_json_objects_are_replayed_as_sent() {
        for (arguments, expected) in [
            (Some(r#"{ "path": "/" }"#), r#"{ "path": "/" }"#),
            (
                Some(r#"{"jql\n</parameter": "", "key\n</parameter": "#),
                "{}",
            ),
            (Some(""), "{}"),
            (Some("[]"), "{}"),
            (Some("null"), "{}"),
            (None, "{}"),
        ] {
            let mut replayed = arguments.map(str::to_owned);
            replayable(&mut replayed);
            assert_eq!(replayed.as_deref(), Some(expected), "{arguments:?}");
        }
    }
}
