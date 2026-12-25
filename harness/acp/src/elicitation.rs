//! Form elicitation (`elicitation/create`, ACP unstable). The agent asks the
//! user to fill a flat form that follows MCP's restricted elicitation schema.
//! Only forms within a bounded subset reach the caller; anything else is
//! refused at the protocol boundary so durable state stays small.
//!
//! Forms come in two delivery styles. A detached form (Codex's
//! `_meta.codex.delivery: "async"`) does not hold the agent's turn; every other
//! form is treated as holding it. Either way the driver answers a form that is
//! still open when the prompt ends, because nothing can answer it later.

use super::*;
use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
use std::collections::BTreeMap;

pub(crate) const METHOD: &str = "elicitation/create";

/// Most fields one form may request.
pub const MAX_ELICITATION_FIELDS: usize = 16;
/// Longest message, title, description, choice value or choice label.
pub const MAX_ELICITATION_TEXT_BYTES: usize = 4000;
/// Most options one choice field may offer.
pub const MAX_ELICITATION_CHOICES: usize = 32;
/// Longest field identifier.
pub const MAX_ELICITATION_FIELD_ID_BYTES: usize = 128;
/// Largest serialized [`AcpElicitation`].
pub const MAX_ELICITATION_BYTES: usize = 64 * 1024;
/// Most forms open at once; further forms are cancelled on arrival.
pub const MAX_PENDING_ELICITATIONS: usize = 8;

/// A form the agent asks the user to fill.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpElicitation {
    pub request_id: AcpRequestId,
    pub message: String,
    /// Fields in the order the agent declared them.
    pub fields: Vec<AcpFormField>,
    /// The agent does not wait for the answer; the form does not hold the turn.
    pub detached: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpFormField {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub required: bool,
    pub kind: AcpFieldKind,
    /// The choice field this text field adds the responder's own answer to.
    /// See [`own_answer_question`] for the conventions recognised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_for: Option<String>,
}

/// The answer a field takes. Text answers are JSON strings, numbers JSON
/// numbers, booleans JSON booleans, a single choice the chosen value and a
/// multiple choice an array of chosen values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum AcpFieldKind {
    /// Lengths count Unicode scalar values, as JSON Schema does.
    Text {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_length: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_length: Option<u32>,
    },
    Number {
        integer: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minimum: Option<serde_json::Number>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        maximum: Option<serde_json::Number>,
    },
    Boolean,
    Choice {
        options: Vec<AcpChoice>,
        multiple: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpChoice {
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// The user's answer to a form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum AcpElicitationResponse {
    /// Answered fields by id; optional fields may be omitted.
    Accept {
        content: BTreeMap<String, Value>,
    },
    Decline,
    Cancel,
}

/// What the driver retains to validate an answer. Choice labels and all
/// display text stay out of driver state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingElicitation {
    request_id: AcpRequestId,
    detached: bool,
    fields: Vec<FieldRule>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FieldRule {
    id: String,
    required: bool,
    kind: AcpFieldKind,
}

impl From<&AcpElicitation> for PendingElicitation {
    fn from(form: &AcpElicitation) -> Self {
        Self {
            request_id: form.request_id.clone(),
            detached: form.detached,
            fields: form
                .fields
                .iter()
                .map(|field| FieldRule {
                    id: field.id.clone(),
                    required: field.required,
                    kind: match &field.kind {
                        AcpFieldKind::Choice { options, multiple } => AcpFieldKind::Choice {
                            options: options
                                .iter()
                                .map(|choice| AcpChoice {
                                    value: choice.value.clone(),
                                    label: None,
                                })
                                .collect(),
                            multiple: *multiple,
                        },
                        kind => kind.clone(),
                    },
                })
                .collect(),
        }
    }
}

impl PendingElicitation {
    pub(crate) fn into_request_id(self) -> AcpRequestId {
        self.request_id
    }

    pub(crate) fn is_request(&self, id: &AcpRequestId) -> bool {
        self.request_id == *id
    }

    fn validate(&self, content: &BTreeMap<String, Value>) -> Result<(), AcpError> {
        let invalid = |id: &str| AcpError::ElicitationField(id.to_owned());
        if let Some(unknown) = content
            .keys()
            .find(|key| !self.fields.iter().any(|field| &field.id == *key))
        {
            return Err(invalid(unknown));
        }
        for field in &self.fields {
            match content.get(&field.id) {
                None if field.required => return Err(invalid(&field.id)),
                None => {}
                Some(value) if !field.kind.accepts(value) => return Err(invalid(&field.id)),
                Some(_) => {}
            }
        }
        Ok(())
    }
}

impl AcpFieldKind {
    fn accepts(&self, value: &Value) -> bool {
        match (self, value) {
            (
                Self::Text {
                    min_length,
                    max_length,
                },
                Value::String(text),
            ) => {
                let length = text.chars().count();
                min_length.is_none_or(|min| length >= min as usize)
                    && max_length.is_none_or(|max| length <= max as usize)
            }
            (
                Self::Number {
                    integer,
                    minimum,
                    maximum,
                },
                Value::Number(number),
            ) => {
                let value = number.as_f64();
                (!integer || number.is_i64() || number.is_u64())
                    && minimum.as_ref().is_none_or(|min| value >= min.as_f64())
                    && maximum.as_ref().is_none_or(|max| value <= max.as_f64())
            }
            (Self::Boolean, Value::Bool(_)) => true,
            (Self::Choice { options, multiple }, value) => {
                let offered = |v: &Value| {
                    v.as_str()
                        .is_some_and(|v| options.iter().any(|o| o.value == v))
                };
                match (multiple, value) {
                    (false, Value::String(_)) => offered(value),
                    (true, Value::Array(values)) => {
                        values.iter().all(offered)
                            && values
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<BTreeSet<_>>()
                                .len()
                                == values.len()
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }
}

/// Why a form is refused; sent to the agent as an invalid-params error.
type Refusal = &'static str;

fn bounded(text: &str) -> Result<String, Refusal> {
    if text.len() > MAX_ELICITATION_TEXT_BYTES {
        return Err("Elicitation text too long");
    }
    Ok(text.to_owned())
}

/// Display text is optional; a value of the wrong type is ignored, as the
/// schema's default-on-error rule prescribes.
fn display(object: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, Refusal> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(bounded)
        .transpose()
}

fn length(object: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u32>, Refusal> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .map(Some)
            .ok_or("Invalid string length bound"),
    }
}

fn bound(
    object: &serde_json::Map<String, Value>,
    key: &str,
    integer: bool,
) -> Result<Option<serde_json::Number>, Refusal> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) if !integer || n.is_i64() || n.is_u64() => Ok(Some(n.clone())),
        Some(_) => Err("Invalid numeric bound"),
    }
}

fn choices(options: Vec<AcpChoice>) -> Result<Vec<AcpChoice>, Refusal> {
    if options.is_empty() || options.len() > MAX_ELICITATION_CHOICES {
        return Err("Unsupported number of choices");
    }
    if options
        .iter()
        .map(|o| &o.value)
        .collect::<BTreeSet<_>>()
        .len()
        != options.len()
    {
        return Err("Duplicate choice values");
    }
    Ok(options)
}

/// `[{const, title}]`, as in `oneOf` and titled multi-select `anyOf`.
fn titled(options: &Value) -> Result<Vec<AcpChoice>, Refusal> {
    options
        .as_array()
        .ok_or("Invalid choice list")?
        .iter()
        .map(|option| {
            let option = option.as_object().ok_or("Invalid choice")?;
            Ok(AcpChoice {
                value: bounded(
                    option
                        .get("const")
                        .and_then(Value::as_str)
                        .ok_or("Invalid choice")?,
                )?,
                label: display(option, "title")?,
            })
        })
        .collect::<Result<_, _>>()
        .and_then(choices)
}

/// `enum` values with optional legacy `enumNames` labels.
fn enumerated(object: &serde_json::Map<String, Value>) -> Result<Vec<AcpChoice>, Refusal> {
    let values = object["enum"].as_array().ok_or("Invalid choice list")?;
    let labels = match object.get("enumNames") {
        None | Some(Value::Null) => None,
        Some(Value::Array(labels)) if labels.len() == values.len() => Some(labels),
        Some(_) => return Err("Invalid enumNames"),
    };
    values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            Ok(AcpChoice {
                value: bounded(value.as_str().ok_or("Invalid choice")?)?,
                label: match labels {
                    Some(labels) => {
                        Some(bounded(labels[index].as_str().ok_or("Invalid enumNames")?)?)
                    }
                    None => None,
                },
            })
        })
        .collect::<Result<_, _>>()
        .and_then(choices)
}

fn field_kind(property: &serde_json::Map<String, Value>) -> Result<AcpFieldKind, Refusal> {
    Ok(match property.get("type").and_then(Value::as_str) {
        Some("string") => match (property.get("oneOf"), property.get("enum")) {
            (Some(_), Some(_)) => return Err("Ambiguous choice field"),
            (Some(options), None) => AcpFieldKind::Choice {
                options: titled(options)?,
                multiple: false,
            },
            (None, Some(_)) => AcpFieldKind::Choice {
                options: enumerated(property)?,
                multiple: false,
            },
            (None, None) => AcpFieldKind::Text {
                min_length: length(property, "minLength")?,
                max_length: length(property, "maxLength")?,
            },
        },
        Some(kind @ ("number" | "integer")) => {
            let integer = kind == "integer";
            AcpFieldKind::Number {
                integer,
                minimum: bound(property, "minimum", integer)?,
                maximum: bound(property, "maximum", integer)?,
            }
        }
        Some("boolean") => AcpFieldKind::Boolean,
        Some("array") => {
            let items = property
                .get("items")
                .and_then(Value::as_object)
                .ok_or("Invalid multi-select items")?;
            let options = if let Some(options) = items.get("anyOf") {
                titled(options)?
            } else if items.contains_key("enum")
                && items.get("type").is_none_or(|kind| kind == "string")
            {
                enumerated(items)?
            } else {
                return Err("Unsupported multi-select items");
            };
            AcpFieldKind::Choice {
                options,
                multiple: true,
            }
        }
        _ => return Err("Unsupported elicitation property type"),
    })
}

/// The declared order of the schema's properties. `serde_json::Value` maps
/// need not keep insertion order, so the order is read from the frame.
struct PropertyOrder(Vec<String>);

impl<'de> Deserialize<'de> for PropertyOrder {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Keys;
        impl<'de> Visitor<'de> for Keys {
            type Value = Vec<String>;
            fn expecting(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object of properties")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut keys = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    map.next_value::<IgnoredAny>()?;
                    keys.push(key);
                }
                Ok(keys)
            }
        }
        deserializer.deserialize_map(Keys).map(Self)
    }
}

#[derive(Deserialize)]
struct OrderFrame {
    params: OrderParams,
}

#[derive(Deserialize)]
struct OrderParams {
    #[serde(rename = "requestedSchema")]
    schema: OrderSchema,
}

#[derive(Deserialize)]
struct OrderSchema {
    #[serde(default)]
    properties: Option<PropertyOrder>,
}

/// Convert a form-mode request into the supported subset.
fn parse_form(
    request_id: AcpRequestId,
    params: &Value,
    line: &[u8],
) -> Result<AcpElicitation, Refusal> {
    let message = bounded(
        params
            .get("message")
            .and_then(Value::as_str)
            .ok_or("Missing elicitation message")?,
    )?;
    let schema = params
        .get("requestedSchema")
        .and_then(Value::as_object)
        .ok_or("Missing requestedSchema")?;
    if schema.get("type").is_some_and(|kind| kind != "object") {
        return Err("Elicitation schema must be an object");
    }
    let empty = serde_json::Map::new();
    let properties = match schema.get("properties") {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(properties)) => properties,
        Some(_) => return Err("Invalid elicitation properties"),
    };
    if properties.len() > MAX_ELICITATION_FIELDS {
        return Err("Too many elicitation fields");
    }
    let order = serde_json::from_slice::<OrderFrame>(line)
        .map_err(|_| "Invalid elicitation properties")?
        .params
        .schema
        .properties
        .map_or_else(Vec::new, |order| order.0);
    // A repeated key would leave the agent and the client reading different fields.
    if order.len() != properties.len() || order.iter().any(|id| !properties.contains_key(id)) {
        return Err("Duplicate elicitation property");
    }
    let required: BTreeSet<&str> = match schema.get("required") {
        None | Some(Value::Null) => BTreeSet::new(),
        Some(Value::Array(ids)) => ids
            .iter()
            .map(|id| {
                id.as_str()
                    .filter(|id| properties.contains_key(*id))
                    .ok_or("Unknown required field")
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err("Invalid required list"),
    };
    let fields = order
        .into_iter()
        .map(|id| {
            if id.is_empty() || id.len() > MAX_ELICITATION_FIELD_ID_BYTES {
                return Err("Invalid elicitation field id");
            }
            let property = properties[&id]
                .as_object()
                .ok_or("Invalid elicitation property")?;
            let note_for = own_answer_question(&id, property, properties);
            Ok(AcpFormField {
                title: display(property, "title")?,
                description: display(property, "description")?,
                required: required.contains(id.as_str()),
                kind: field_kind(property)?,
                note_for,
                id,
            })
        })
        .collect::<Result<_, _>>()?;
    let form = AcpElicitation {
        request_id,
        message,
        fields,
        detached: params["_meta"]["codex"]["delivery"] == "async",
    };
    if serde_json::to_vec(&form).map_or(true, |bytes| bytes.len() > MAX_ELICITATION_BYTES) {
        return Err("Elicitation form too large");
    }
    Ok(form)
}

impl AcpDriver {
    /// Answer an open form. Accepted content must fit the form's fields:
    /// known ids only, every required field present, and values of the
    /// field's answer type.
    pub fn respond_elicitation(
        &mut self,
        request_id: &AcpRequestId,
        response: AcpElicitationResponse,
    ) -> Result<AcpCommand, AcpError> {
        let index = self
            .elicitations
            .iter()
            .position(|e| e.request_id == *request_id)
            .ok_or(AcpError::Elicitation)?;
        let result = match response {
            AcpElicitationResponse::Accept { content } => {
                self.elicitations[index].validate(&content)?;
                json!({"action":"accept","content":content})
            }
            AcpElicitationResponse::Decline => json!({"action":"decline"}),
            AcpElicitationResponse::Cancel => json!({"action":"cancel"}),
        };
        let command = self.command(json!({"jsonrpc":"2.0","id":request_id,"result":result}))?;
        self.elicitations.remove(index);
        Ok(command)
    }

    /// Cancel every open form; nothing remains to answer it.
    pub(crate) fn close_elicitations(
        &mut self,
        transition: &mut AcpTransition,
    ) -> Result<(), AcpError> {
        let ids: Vec<_> = self
            .elicitations
            .iter()
            .map(|e| e.request_id.clone())
            .collect();
        for request_id in ids {
            transition
                .commands
                .push(self.respond_elicitation(&request_id, AcpElicitationResponse::Cancel)?);
            transition
                .facts
                .push(AcpFact::ElicitationClosed { request_id });
        }
        Ok(())
    }

    /// Whether a request-scoped form names a request this driver has in flight.
    fn outstanding_request(&self, id: &Value) -> bool {
        let Some(id) = id.as_u64() else {
            return false;
        };
        let current = match self.phase {
            Phase::Initializing(id)
            | Phase::Authenticating(id)
            | Phase::Opening(id)
            | Phase::Loading(id)
            | Phase::SettingConfig(id)
            | Phase::Prompting { id, .. } => Some(id),
            _ => None,
        };
        current == Some(id) || self.pending_steers.contains(&id)
    }

    pub(crate) fn elicitation_callback(
        &mut self,
        id: AcpRequestId,
        params: &Value,
        line: &[u8],
    ) -> Result<AcpTransition, AcpError> {
        let mut transition = AcpTransition::default();
        let refusal = if params["mode"] != "form" {
            Err("Unsupported elicitation mode")
        } else if let Some(session) = params.get("sessionId") {
            if self.session_id.is_none() || session.as_str() != self.session_id() {
                Err("Unknown session")
            } else {
                parse_form(id.clone(), params, line)
            }
        } else if let Some(request) = params.get("requestId") {
            if self.outstanding_request(request) {
                parse_form(id.clone(), params, line)
            } else {
                Err("Unknown request")
            }
        } else {
            Err("Missing elicitation scope")
        };
        let form = match refusal {
            Ok(form) => form,
            Err(reason) => {
                transition
                    .commands
                    .push(self.error_reply(&id, -32602, reason)?);
                return Ok(transition);
            }
        };
        let prompting = matches!(
            self.phase,
            Phase::Prompting {
                cancelling: false,
                ..
            }
        );
        if !prompting || self.elicitations.len() >= MAX_PENDING_ELICITATIONS {
            transition
                .commands
                .push(self.command(json!({"jsonrpc":"2.0","id":id,"result":{"action":"cancel"}}))?);
            return Ok(transition);
        }
        self.elicitations.push(PendingElicitation::from(&form));
        transition.facts.push(AcpFact::ElicitationRequested(form));
        Ok(transition)
    }
}

/// The choice field a text field adds an own answer to, by the conventions
/// agents use for a question's "Other" box: Codex marks a note with
/// `_meta.codex.role: "user_note"` and `questionId`; the JetBrains AIR
/// extension marks `_meta.jetbrains.air.customAnswer.questionId` (released
/// clients read `_meta._askUserQuestionCustomAnswer`); Claude otherwise names
/// the box `<question>_custom`. The question must be a choice field of the form.
fn own_answer_question(
    id: &str,
    property: &serde_json::Map<String, Value>,
    properties: &serde_json::Map<String, Value>,
) -> Option<String> {
    if property.get("type").and_then(Value::as_str) != Some("string") {
        return None;
    }
    let meta = property.get("_meta").unwrap_or(&Value::Null);
    let codex = &meta["codex"];
    let marked = if codex["role"] == "user_note" {
        codex["questionId"].as_str()
    } else {
        meta["jetbrains"]["air"]["customAnswer"]["questionId"]
            .as_str()
            .or_else(|| meta["_askUserQuestionCustomAnswer"]["questionId"].as_str())
    };
    let question = marked.or_else(|| id.strip_suffix("_custom"));
    question
        .filter(|question| *question != id)
        .filter(|question| {
            properties
                .get(*question)
                .and_then(Value::as_object)
                .is_some_and(|choice| {
                    choice.contains_key("oneOf")
                        || choice.contains_key("enum")
                        || choice.get("type").and_then(Value::as_str) == Some("array")
                })
        })
        .map(str::to_owned)
}
