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

pub fn project_text(line: &[u8]) -> Result<Option<AcpTextChunk>, AcpError> {
    let frame: Value = serde_json::from_slice(line).map_err(|e| AcpError::Frame(e.to_string()))?;
    if frame["method"] != "session/update" || frame.get("id").is_some() {
        return Ok(None);
    }
    let update = &frame["params"]["update"];
    let role = match update["sessionUpdate"].as_str() {
        Some("agent_message_chunk") => AcpTextRole::Assistant,
        Some("user_message_chunk") => AcpTextRole::User,
        _ => return Ok(None),
    };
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
