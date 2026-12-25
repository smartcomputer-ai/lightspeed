//! Transcript display of an ACP tool call from its `kind`, `rawInput`,
//! `title` and `locations`.

use harness::external::{ExternalToolDisplay, ExternalToolGroup};
use serde_json::Value;

/// Characters kept from the verb, which may be an agent-supplied title.
const MAX_VERB_CHARS: usize = 512;
/// Characters kept from the target, such as a path or a command line.
const MAX_TARGET_CHARS: usize = 4_096;

/// Display a tool call or its accumulated snapshot. `None` when the agent
/// reported no activity kind.
pub(crate) fn tool_display(update: &Value) -> Option<ExternalToolDisplay> {
    use ExternalToolGroup::{Edit, Execute, Explore, Mcp, Other};

    let input = &update["rawInput"];
    let title = update["title"].as_str().filter(|s| !s.is_empty());
    let path = || {
        first_string(input, &["file_path", "path"])
            .or_else(|| first_string(&update["locations"][0], &["path"]))
    };
    let (group, verb, target) = match update["kind"].as_str()? {
        "read" => (Explore, "Read", path()),
        "search" => (
            Explore,
            "Search",
            first_string(input, &["query", "pattern"]),
        ),
        "fetch" => (Explore, "Fetch", first_string(input, &["url"])),
        "edit" => (Edit, "Edit", path()),
        "delete" => (Edit, "Delete", path()),
        "move" => (Edit, "Move", path()),
        "execute" if input["server"].is_string() && input["tool"].is_string() => (
            Mcp,
            input["server"].as_str()?,
            first_string(input, &["tool"]),
        ),
        "execute" => {
            let command = command_display(input);
            // A shell adapter may supply a more readable title with the shell
            // invocation stripped from the start of the raw command.
            let target = match (&command, title) {
                (Some(command), Some(title)) if command.ends_with(title) => Some(title.to_owned()),
                (None, Some(title)) => Some(title.to_owned()),
                _ => command,
            };
            (Execute, "Run", target)
        }
        _ => (Other, "Tool call", None),
    };
    // Some adapters supply only a descriptive title such as "List files in src".
    let verb = if target.is_none() {
        title.unwrap_or(verb)
    } else {
        verb
    };
    Some(ExternalToolDisplay {
        group,
        verb: verb.chars().take(MAX_VERB_CHARS).collect(),
        target: target.map(|s| s.chars().take(MAX_TARGET_CHARS).collect()),
    })
}

fn first_string(json: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| json_text(json.get(*key)?))
}

fn json_text(value: &Value) -> Option<String> {
    match value {
        Value::String(value) if !value.is_empty() => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn command_display(json: &Value) -> Option<String> {
    if let Some(command) = first_string(json, &["command", "cmd"]) {
        return Some(command);
    }
    let argv = json.get("argv")?.as_array()?;
    let parts = argv.iter().filter_map(json_text).collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn display_uses_the_reported_activity_and_preserves_custom_titles() {
        let read = tool_display(&json!({
            "kind":"read","title":"Read file","locations":[{"path":"/work/src/lib.rs"}]
        }))
        .unwrap();
        assert_eq!(read.group, ExternalToolGroup::Explore);
        assert_eq!(read.verb, "Read");
        assert_eq!(read.target.as_deref(), Some("/work/src/lib.rs"));
        let run = tool_display(&json!({
            "kind":"execute","title":"cargo test","rawInput":{"command":"/bin/zsh -lc cargo test"}
        }))
        .unwrap();
        assert_eq!(run.group, ExternalToolGroup::Execute);
        assert_eq!(run.target.as_deref(), Some("cargo test"));
        let custom = tool_display(&json!({"kind":"other","title":"Consult teammate"})).unwrap();
        assert_eq!(custom.group, ExternalToolGroup::Other);
        assert_eq!(custom.verb, "Consult teammate");
        assert_eq!(custom.target, None);
    }

    #[test]
    fn display_recognizes_mcp_calls_argv_commands_and_missing_kinds() {
        let mcp = tool_display(&json!({
            "kind":"execute","rawInput":{"server":"docs","tool":"search"}
        }))
        .unwrap();
        assert_eq!(
            (mcp.group, mcp.verb.as_str(), mcp.target.as_deref()),
            (ExternalToolGroup::Mcp, "docs", Some("search"))
        );
        let argv =
            tool_display(&json!({"kind":"execute","rawInput":{"argv":["ls","-la"]}})).unwrap();
        assert_eq!(argv.target.as_deref(), Some("ls -la"));
        let search =
            tool_display(&json!({"kind":"search","rawInput":{"pattern":"fn main"}})).unwrap();
        assert_eq!(
            (search.verb.as_str(), search.target.as_deref()),
            ("Search", Some("fn main"))
        );
        assert_eq!(tool_display(&json!({"title":"Untyped"})), None);
        let long =
            tool_display(&json!({"kind":"edit","rawInput":{"path":"x".repeat(5_000)}})).unwrap();
        assert_eq!(long.target.unwrap().len(), MAX_TARGET_CHARS);
    }
}
