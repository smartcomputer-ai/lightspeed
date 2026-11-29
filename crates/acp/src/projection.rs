//! Read conversation text from a single native ACP frame, for callers that
//! need message text without transcript items.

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
    fn text_keeps_role_native_message_ids_and_empty_text() {
        let line = update(json!({
            "sessionUpdate": "agent_message_chunk", "messageId": "message-1",
            "content": {"type": "text", "text": ""}
        }));
        assert_eq!(
            project_text(&line).unwrap(),
            Some(AcpTextChunk {
                role: AcpTextRole::Assistant,
                text: String::new(),
                message_id: Some("message-1".into()),
            })
        );
        let user = update(
            json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hi"}}),
        );
        assert_eq!(
            project_text(&user).unwrap().unwrap().role,
            AcpTextRole::User
        );
    }

    #[test]
    fn text_ignores_other_updates_nontext_content_and_requests() {
        for line in [
            update(json!({"sessionUpdate":"tool_call","content":{"type":"text","text":"x"}})),
            update(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"image"}})),
            br#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#.to_vec(),
            br#"{"jsonrpc":"2.0","id":3,"method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk"}}}"#.to_vec(),
        ] {
            assert_eq!(project_text(&line).unwrap(), None);
        }
        let malformed =
            update(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text"}}));
        assert!(matches!(project_text(&malformed), Err(AcpError::Frame(_))));
    }
}
