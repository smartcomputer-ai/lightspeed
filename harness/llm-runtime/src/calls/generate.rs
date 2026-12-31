//! One answer in text or JSON, with the APIs that also run agents.

use llm_clients::{
    ApiResponse, LlmApiError,
    anthropic::messages as am,
    openai::{completions as oai_c, responses as oai},
};
use serde_json::{Map, Value, json};
use tools::model_call::ModelCallErrorKind;

use super::{
    Call, InputPart, ModelCallAnswer, ModelCallError, ModelCallFacts, ModelCallReply, ModelRoute,
    Provider,
    parts::{Part, data_url},
    schema::{self, Rules},
};
use crate::{
    error::LlmAdapterError,
    media::{ImageRules, MediaInputs},
    openai_completions::{CompletionDialect, materialize_reasoning_effort},
    params::{
        ANTHROPIC_REASONING_EFFORT_TIERS, OPENAI_COMPLETIONS_REASONING_EFFORT_TIERS,
        OPENAI_REASONING_EFFORT_TIERS, anthropic_thinking_from_effort,
    },
};

/// Anthropic requires a limit, and thinking counts toward it. Other APIs are left to
/// their own, which is the most that the model can write.
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 32_768;
/// OpenAI requires a name for a schema. It means nothing here.
const SCHEMA_NAME: &str = "answer";

pub(super) fn options(route: &ModelRoute, facts: &ModelCallFacts) -> Map<String, Value> {
    let mut limit = json!({
        "type": "integer",
        "minimum": 1,
        "description": "Most tokens of the answer, thinking included. Left out, it is as long as it needs to be."
    });
    if let Some(most) = facts.max_output_tokens {
        limit["maximum"] = json!(most);
    }
    let mut options = Map::from_iter([("max_output_tokens".to_owned(), limit)]);
    let efforts = match &facts.reasoning_efforts {
        Some(efforts) => json!(efforts),
        None => json!(match route.api_kind.as_str() {
            am::API_KIND => ANTHROPIC_REASONING_EFFORT_TIERS,
            oai_c::API_KIND => OPENAI_COMPLETIONS_REASONING_EFFORT_TIERS,
            _ => OPENAI_REASONING_EFFORT_TIERS,
        }),
    };
    if efforts != json!([]) {
        options.insert(
            "reasoning_effort".to_owned(),
            json!({ "type": "string", "enum": efforts, "description": "How long the model thinks first." }),
        );
    }
    options
}

/// What came back, in the words that all three APIs share.
struct Reply {
    text: String,
    end: End,
    usage: Option<Value>,
}

enum End {
    Complete,
    /// Cut off at a length limit.
    Length,
    /// Declined, with the reason if there is one.
    Refused(Option<String>),
    /// Broke off, with the error object of the provider.
    Failed(Value),
}

pub(super) async fn call(
    call: Call<'_>,
    instructions: Option<String>,
    content: Vec<InputPart>,
    schema: Option<Value>,
) -> Result<ModelCallReply, ModelCallError> {
    let dialect = CompletionDialect::for_provider(&call.route.provider_id);
    let is_completions = call.route.api_kind == oai_c::API_KIND;
    let takes = call.media_inputs(if is_completions {
        dialect.media_inputs()
    } else {
        MediaInputs::ALL
    });
    // Before anybody pays for an answer that can't be checked.
    let shape = schema.as_ref().map(schema::shape).transpose()?;
    let mut parts = Vec::new();
    for (index, part) in content.into_iter().enumerate() {
        match call.part(index, part, takes, ImageRules::USUAL).await? {
            // Anthropic refuses blank text.
            Part::Text(text) if text.trim().is_empty() => {}
            Part::Image(image) => {
                // Positions in the answer count in the copy.
                if let Some(size) = &image.resize {
                    parts.push(Part::Text(format!(
                        "[the next image is shown at {}x{} of {}x{}]",
                        size.width, size.height, size.original_width, size.original_height
                    )));
                }
                parts.push(Part::Image(image));
            }
            part => parts.push(part),
        }
    }
    let request = Request {
        call,
        instructions,
        parts,
        schema: schema.as_ref(),
    };
    let (provider, sent) = match call.route.api_kind.as_str() {
        oai::API_KIND => request.responses().await?,
        am::API_KIND => request.messages().await?,
        _ => request.completions(dialect).await?,
    };
    let reply = sent.map_err(|error| call.failed(&provider, error))?;
    let model = &call.route.model;
    let failure = |kind, message: String| {
        Err(ModelCallError::new(kind, message).with_partial_text(reply.text.clone()))
    };
    match reply.end {
        End::Complete => {}
        End::Length if reply.text.trim().is_empty() => {
            return failure(
                ModelCallErrorKind::Truncated,
                format!(
                    "{model} reached its length limit before it wrote anything, because thinking counts too. Raise max_output_tokens or lower reasoning_effort"
                ),
            );
        }
        End::Length => {
            return failure(
                ModelCallErrorKind::Truncated,
                format!("the answer of {model} was cut off at its length limit"),
            );
        }
        End::Refused(reason) => {
            let reason = reason
                .map(|reason| format!(": {reason}"))
                .unwrap_or_default();
            return failure(
                ModelCallErrorKind::Refused,
                format!("{model} refused to answer{reason}"),
            );
        }
        End::Failed(error) => {
            return Err(call
                .reported_failure(&provider, &error)
                .with_partial_text(reply.text));
        }
    }
    if reply.text.trim().is_empty() {
        return Err(ModelCallError::invalid_output(format!(
            "{model} answered nothing"
        )));
    }
    let answer = match (schema, shape) {
        (Some(schema), Some(shape)) => {
            ModelCallAnswer::Json(schema::checked(reply.text, schema, shape).await?)
        }
        _ => ModelCallAnswer::Text(reply.text),
    };
    Ok(ModelCallReply {
        answer,
        usage: reply.usage,
    })
}

struct Request<'a> {
    call: Call<'a>,
    instructions: Option<String>,
    parts: Vec<Part>,
    schema: Option<&'a Value>,
}

/// The provider that was asked, and what it sent back.
type Sent = (Provider, Result<Reply, LlmApiError>);

impl Request<'_> {
    /// The instructions, with the schema where the API can't be given it.
    fn instructions(&self, with_schema: bool) -> Option<String> {
        let schema = self.schema.filter(|_| with_schema).map(schema::instruction);
        let instructions = self
            .instructions
            .clone()
            .filter(|text| !text.trim().is_empty());
        match (instructions, schema) {
            (Some(instructions), Some(schema)) => Some(format!("{instructions}\n\n{schema}")),
            (instructions, schema) => instructions.or(schema),
        }
    }

    /// OpenAI's own format for a schema. Without `strict` it takes any object schema.
    fn openai_format(&self) -> Option<Value> {
        let schema = self.schema.filter(|schema| schema::is_object(schema))?;
        let strict = schema::strict_copy(schema, Rules::OpenAi);
        Some(json!({
            "name": SCHEMA_NAME,
            "strict": strict.is_some(),
            "schema": strict.as_ref().unwrap_or(schema)
        }))
    }

    async fn responses(self) -> Result<Sent, ModelCallError> {
        let format = self.openai_format().map(|mut format| {
            format["type"] = json!("json_schema");
            json!({ "format": format })
        });
        let instructions = self.instructions(format.is_none()).map(Value::from);
        let content = self
            .parts
            .iter()
            .map(|part| match part {
                Part::Text(text) => oai::InputContent::InputText {
                    r#type: oai::InputContentType::InputText,
                    text: text.clone(),
                },
                Part::Image(image) => oai::InputContent::InputImage {
                    r#type: oai::InputImageContentType::InputImage,
                    image_url: image.data_url(),
                    detail: None,
                },
                Part::Pdf { name, base64 } => oai::InputContent::InputFile {
                    r#type: oai::InputFileContentType::InputFile,
                    filename: Some(name.clone()),
                    file_data: Some(data_url("application/pdf", base64)),
                    file_id: None,
                },
            })
            .collect();
        let request = oai::CreateResponseRequest {
            model: Some(self.call.route.model.clone()),
            input: Some(oai::ResponseInput::Items(vec![
                oai::ResponseInputItem::Message(oai::InputMessage {
                    role: oai::MessageRole::User,
                    content: oai::InputMessageContent::Parts(content),
                    extra: Default::default(),
                }),
            ])),
            instructions,
            text: format,
            reasoning: self
                .call
                .text_option("reasoning_effort")
                .map(|effort| oai::Reasoning {
                    effort: Some(effort),
                    ..Default::default()
                }),
            max_output_tokens: self.call.number_option("max_output_tokens"),
            store: Some(false),
            ..Default::default()
        };
        let provider = self.call.provider().await?;
        let client = &self.call.caller.responses;
        let sent = client
            .create_with_transport(request, provider.auth(), provider.endpoint())
            .await;
        Ok((provider, sent.map(response_reply)))
    }

    async fn completions(self, dialect: CompletionDialect) -> Result<Sent, ModelCallError> {
        // OpenRouter leaves the schema out without a word where a model can't be given
        // one, and other servers often take none, so those are told in words as well.
        let is_openai = dialect == CompletionDialect::OpenAi;
        let format = self.schema.and_then(|schema| {
            let format = match dialect {
                CompletionDialect::OpenAi => Some(self.openai_format()?),
                CompletionDialect::OpenRouter => self
                    .openai_format()
                    .filter(|format| format["strict"] == true),
                CompletionDialect::DeepSeek => None,
                CompletionDialect::Compatible => return None,
            };
            match format {
                Some(format) => Some(json!({ "type": "json_schema", "json_schema": format })),
                None => schema::is_object(schema).then(|| json!({ "type": "json_object" })),
            }
        });
        let mut messages = Vec::new();
        if let Some(instructions) = self.instructions(!is_openai || format.is_none()) {
            messages.push(oai_c::CompletionMessage {
                role: dialect.instruction_role().to_owned(),
                content: Some(oai_c::CompletionMessageContent::Text(instructions)),
                ..Default::default()
            });
        }
        messages.push(oai_c::CompletionMessage {
            role: "user".to_owned(),
            content: Some(completion_content(&self.parts)),
            ..Default::default()
        });
        let mut extra = Default::default();
        let effort = self.call.text_option("reasoning_effort");
        let reasoning_effort = materialize_reasoning_effort(effort.as_deref(), dialect, &mut extra)
            .map_err(invalid_effort)?;
        let limit = self.call.number_option("max_output_tokens");
        let (max_tokens, max_completion_tokens) = if dialect.uses_max_completion_tokens() {
            (None, limit)
        } else {
            (limit, None)
        };
        let request = oai_c::CreateCompletionRequest {
            model: self.call.route.model.clone(),
            messages,
            response_format: format,
            max_tokens,
            max_completion_tokens,
            reasoning_effort,
            extra,
            ..Default::default()
        };
        let provider = self.call.provider().await?;
        let client = &self.call.caller.completions;
        let sent = client
            .create_with_transport(request, provider.auth(), provider.endpoint())
            .await;
        Ok((provider, sent.map(completion_reply)))
    }

    async fn messages(self) -> Result<Sent, ModelCallError> {
        let strict = self
            .schema
            .and_then(|schema| schema::strict_copy(schema, Rules::Anthropic));
        let blocks = self
            .parts
            .iter()
            .map(|part| match part {
                Part::Text(text) => am::ContentBlockParam::text(text),
                Part::Image(image) => {
                    am::ContentBlockParam::image_base64(&image.media_type, &image.base64)
                }
                Part::Pdf { name, base64 } => am::ContentBlockParam::document_base64(
                    "application/pdf",
                    base64,
                    Some(name.clone()),
                ),
            })
            .collect();
        let limit = self
            .call
            .number_option("max_output_tokens")
            .unwrap_or_else(|| {
                let most = self.call.facts.max_output_tokens;
                DEFAULT_MAX_OUTPUT_TOKENS.min(most.unwrap_or(u64::MAX))
            });
        let model = &self.call.route.model;
        let mut request = am::CreateMessageRequest::user_text(model, "", limit);
        request.messages = vec![am::MessageParam::user_blocks(blocks)];
        request.system = self
            .instructions(strict.is_none())
            .map(am::SystemContent::Text);
        let mut output = Map::new();
        if let Some(effort) = self.call.text_option("reasoning_effort") {
            let settings =
                anthropic_thinking_from_effort(&effort, model).map_err(invalid_effort)?;
            // Nobody reads the thinking, so none is asked for.
            request.thinking = Some(am::Thinking {
                r#type: settings.thinking.r#type,
                budget_tokens: None,
                display: None,
                extra: Default::default(),
            });
            if let Some(Value::Object(config)) = settings.output_config {
                output = config;
            }
        }
        if let Some(schema) = strict {
            output.insert(
                "format".to_owned(),
                json!({ "type": "json_schema", "schema": schema }),
            );
        }
        request.output_config = (!output.is_empty()).then_some(Value::Object(output));
        let provider = self.call.provider().await?;
        let client = &self.call.caller.messages;
        let sent = client.create_with_auth(request, provider.auth()).await;
        Ok((provider, sent.map(message_reply)))
    }
}

fn invalid_effort(error: LlmAdapterError) -> ModelCallError {
    ModelCallError::invalid_request(format!("options.reasoning_effort: {error}"))
}

/// One string where there is only text, which every server takes.
fn completion_content(parts: &[Part]) -> oai_c::CompletionMessageContent {
    let texts = parts
        .iter()
        .map(|part| match part {
            Part::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>();
    if let Some(texts) = texts {
        return oai_c::CompletionMessageContent::Text(texts.join("\n\n"));
    }
    let media = |kind: &str, value: Value| oai_c::CompletionContent {
        r#type: kind.to_owned(),
        extra: [(kind.to_owned(), value)].into(),
        ..Default::default()
    };
    oai_c::CompletionMessageContent::Parts(
        parts
            .iter()
            .map(|part| match part {
                Part::Text(text) => oai_c::CompletionContent {
                    r#type: "text".to_owned(),
                    text: Some(text.clone()),
                    ..Default::default()
                },
                Part::Image(image) => media("image_url", json!({ "url": image.data_url() })),
                Part::Pdf { name, base64 } => media(
                    "file",
                    json!({ "filename": name, "file_data": data_url("application/pdf", base64) }),
                ),
            })
            .collect(),
    )
}

fn response_reply(response: ApiResponse<oai::Response>) -> Reply {
    let answer = response.parsed;
    let refusal = answer
        .output
        .iter()
        .flat_map(|item| &item.content)
        .find_map(|part| part.refusal.clone());
    let reason = answer
        .incomplete_details
        .as_ref()
        .and_then(|details| details.reason.clone());
    let end = match (&answer.status, reason.as_deref()) {
        _ if refusal.is_some() => End::Refused(refusal),
        (_, Some("max_output_tokens")) => End::Length,
        (_, Some("content_filter")) => End::Refused(Some("a content filter stopped it".into())),
        (Some(oai::ResponseStatus::Completed) | None, _) => End::Complete,
        (status, reason) => {
            let error = answer.error.clone().unwrap_or_default();
            let message = error.message.or(reason.map(str::to_owned));
            End::Failed(json!({
                "code": error.code,
                "message": message.unwrap_or_else(|| format!("the response ended as {status:?}"))
            }))
        }
    };
    Reply {
        text: answer
            .output
            .iter()
            .filter(|item| item.r#type == "message")
            .flat_map(|item| &item.content)
            .filter_map(|part| part.text.as_deref())
            .collect(),
        end,
        usage: usage(&response.raw_json),
    }
}

fn completion_reply(response: ApiResponse<oai_c::Completion>) -> Reply {
    let usage = usage(&response.raw_json);
    let Some(choice) = response.parsed.choices.into_iter().next() else {
        let error = response.raw_json.get("error").cloned();
        return Reply {
            text: String::new(),
            end: End::Failed(
                error.unwrap_or_else(|| json!({ "message": "the answer has no choices" })),
            ),
            usage,
        };
    };
    let message = choice.message.unwrap_or_default();
    let refusal = message.refusal.clone().filter(|text| !text.is_empty());
    let end = match choice.finish_reason.as_deref() {
        Some("length") => End::Length,
        Some("content_filter") => {
            End::Refused(refusal.or(Some("a content filter stopped it".into())))
        }
        _ if refusal.is_some() => End::Refused(refusal),
        // OpenRouter reports what failed upstream inside the choice.
        Some("error") => End::Failed(choice.extra.get("error").cloned().unwrap_or_default()),
        Some("insufficient_system_resource") => End::Failed(
            json!({ "code": "overloaded", "message": "it had no capacity to finish the answer" }),
        ),
        _ => End::Complete,
    };
    Reply {
        text: message.text(),
        end,
        usage,
    }
}

fn message_reply(response: ApiResponse<am::Message>) -> Reply {
    let message = response.parsed;
    let end = match message.stop_reason {
        Some(am::StopReason::MaxTokens | am::StopReason::ModelContextWindow) => End::Length,
        Some(am::StopReason::Refusal) => End::Refused(message.stop_details.and_then(|details| {
            details
                .explanation
                .or(details.category)
                .filter(|reason| !reason.is_empty())
        })),
        // An answer that its schema couldn't be enforced on is checked like any other.
        _ => End::Complete,
    };
    Reply {
        text: message
            .content
            .iter()
            .filter(|block| block.r#type == "text")
            .filter_map(|block| block.text.as_deref())
            .collect(),
        end,
        usage: usage(&response.raw_json),
    }
}

fn usage(raw: &Value) -> Option<Value> {
    raw.get("usage").filter(|usage| !usage.is_null()).cloned()
}
