//! Project known conversation text from a native ACP frame at read time.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcpTextRole {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpTextChunk {
    pub role: AcpTextRole,
    pub text: String,
    pub message_id: Option<String>,
}

/// Native facts a reader needs to group streamed assistant text into messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcpTranscriptPart {
    Text(AcpTextChunk),
    /// Tool work, reasoning or user input interrupted the stream of assistant text.
    Boundary,
}

pub fn project_text(line: &[u8]) -> Result<Option<AcpTextChunk>, AcpError> {
    let frame = parse_frame(line)?;
    let Some(update) = session_update(&frame) else {
        return Ok(None);
    };
    match update["sessionUpdate"].as_str() {
        Some("agent_message_chunk") => text_chunk(update, AcpTextRole::Assistant),
        Some("user_message_chunk") => text_chunk(update, AcpTextRole::User),
        _ => Ok(None),
    }
}

/// A prompt response and administrative notifications leave the current text
/// stream alone. The caller uses each boundary and any native message ID to
/// group the text across journal pages.
pub fn project_transcript_part(line: &[u8]) -> Result<Option<AcpTranscriptPart>, AcpError> {
    let frame = parse_frame(line)?;
    if frame["method"] == "session/request_permission"
        && (frame["id"].is_string() || frame["id"].is_i64())
    {
        return Ok(Some(AcpTranscriptPart::Boundary));
    }
    let Some(update) = session_update(&frame) else {
        return Ok(None);
    };
    match update["sessionUpdate"].as_str() {
        Some("tool_call" | "tool_call_update" | "agent_thought_chunk" | "user_message_chunk") => {
            Ok(Some(AcpTranscriptPart::Boundary))
        }
        Some("agent_message_chunk") => Ok(text_chunk(update, AcpTextRole::Assistant)?
            .filter(|chunk| !chunk.text.is_empty())
            .map(AcpTranscriptPart::Text)),
        _ => Ok(None),
    }
}

fn parse_frame(line: &[u8]) -> Result<Value, AcpError> {
    serde_json::from_slice(line).map_err(|error| AcpError::Frame(error.to_string()))
}

fn session_update(frame: &Value) -> Option<&Value> {
    (frame["method"] == "session/update" && frame.get("id").is_none())
        .then(|| &frame["params"]["update"])
}

fn text_chunk(update: &Value, role: AcpTextRole) -> Result<Option<AcpTextChunk>, AcpError> {
    let content = &update["content"];
    if content["type"] != "text" {
        return Ok(None);
    }
    let text = content["text"]
        .as_str()
        .ok_or_else(|| AcpError::Frame("expected text content".into()))?;
    Ok(Some(AcpTextChunk {
        role,
        text: text.to_owned(),
        message_id: update["messageId"].as_str().map(str::to_owned),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(payload: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": "s", "update": payload}
        }))
        .unwrap()
    }

    #[test]
    fn transcript_keeps_native_message_ids_and_whitespace_but_omits_empty_text() {
        for (id, text) in [(Some("message-1"), "answer"), (None, " ")] {
            let mut payload = json!({
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}
            });
            if let Some(id) = id {
                payload["messageId"] = json!(id);
            }
            assert_eq!(
                project_transcript_part(&update(payload)).unwrap(),
                Some(AcpTranscriptPart::Text(AcpTextChunk {
                    role: AcpTextRole::Assistant,
                    text: text.into(),
                    message_id: id.map(str::to_owned)
                }))
            );
        }
        let empty = update(
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":""}}),
        );
        assert!(project_transcript_part(&empty).unwrap().is_none());
        assert_eq!(project_text(&empty).unwrap().unwrap().text, "");
    }

    #[test]
    fn transcript_separates_work_and_user_input_from_assistant_messages() {
        for kind in [
            "tool_call",
            "tool_call_update",
            "agent_thought_chunk",
            "user_message_chunk",
        ] {
            let line =
                update(json!({"sessionUpdate":kind,"content":{"type":"text","text":"other"}}));
            assert_eq!(
                project_transcript_part(&line).unwrap(),
                Some(AcpTranscriptPart::Boundary)
            );
            if kind == "user_message_chunk" {
                assert_eq!(
                    project_text(&line).unwrap().unwrap().role,
                    AcpTextRole::User
                );
            }
        }
        for id in [json!(2), json!("permission-2")] {
            let line = serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission","params":{"sessionId":"s"}})).unwrap();
            assert_eq!(
                project_transcript_part(&line).unwrap(),
                Some(AcpTranscriptPart::Boundary)
            );
        }
    }

    #[test]
    fn transcript_ignores_administrative_updates_nontext_content_and_prompt_responses() {
        for line in [
            update(json!({"sessionUpdate":"available_commands_update", "availableCommands":[]})),
            update(json!({"sessionUpdate":"current_mode_update","currentModeId":"read"})),
            update(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"image"}})),
            br#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#.to_vec(),
            br#"{"jsonrpc":"2.0","method":"session/request_permission"}"#.to_vec(),
            br#"{"jsonrpc":"2.0","id":3,"method":"session/update","params":{"update":{"sessionUpdate":"tool_call"}}}"#.to_vec(),
        ] {
            assert_eq!(project_transcript_part(&line).unwrap(), None);
        }
        let malformed =
            update(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text"}}));
        assert!(matches!(
            project_transcript_part(&malformed),
            Err(AcpError::Frame(_))
        ));
    }
}
