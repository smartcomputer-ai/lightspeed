//! Every API against a local server: what is sent, and what becomes of the answer.

use std::{collections::BTreeMap, io::Cursor};

use ::image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use harness::ModelInputType;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
    task::JoinHandle,
};

use super::*;
use crate::{ResolvedEndpoint, ResolvedProviderAuth, StaticModelProviders};

const KEY: &str = "secret-key-123";

/// Answers one request and gives back what was sent.
async fn server(status: u16, headers: &str, body: String) -> (String, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let headers = headers.to_owned();
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let read = stream.read(&mut buffer).await.unwrap();
            assert!(read > 0, "the request ended early");
            bytes.extend_from_slice(&buffer[..read]);
            let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
            let size = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .map_or(0, |size| size.parse::<usize>().unwrap());
            if bytes.len() >= end + 4 + size {
                break;
            }
        }
        let answer = format!(
            "HTTP/1.1 {status} Scripted\r\ncontent-type: application/json\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(answer.as_bytes()).await.unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    });
    (base_url, task)
}

fn route(provider: &str, api_kind: &str) -> ModelRoute {
    ModelRoute {
        provider_id: provider.to_owned(),
        api_kind: api_kind.to_owned(),
        model: "test-model".to_owned(),
    }
}

fn caller(route: &ModelRoute, base_url: &str) -> ModelCaller {
    caller_within(route, base_url, REQUEST_TIMEOUT)
}

fn caller_within(route: &ModelRoute, base_url: &str, timeout: Duration) -> ModelCaller {
    let is_messages = route.api_kind == am::API_KIND;
    let endpoint =
        ResolvedEndpoint::new(base_url, &BTreeMap::new(), [route.api_kind.clone()]).unwrap();
    let providers = StaticModelProviders::new().with_provider(
        &route.provider_id,
        ResolvedModelProvider {
            auth: Some(ResolvedProviderAuth::api_key(KEY)),
            endpoint: (!is_messages).then_some(endpoint),
        },
    );
    let mut messages = am::Config::without_api_key();
    messages.base_url = base_url.to_owned();
    ModelCaller::configured(Arc::new(providers), messages, timeout).unwrap()
}

type Outcome = Result<ModelCallReply, ModelCallError>;

/// The outcome of one call, and the request that was sent for it.
async fn exchange(
    route: &ModelRoute,
    request: ModelCallRequest,
    options: Value,
    status: u16,
    body: Value,
) -> (Outcome, String) {
    let (base_url, sent) = server(status, "", body.to_string()).await;
    let outcome = caller(route, &base_url)
        .call(
            route,
            &ModelCallFacts::default(),
            request,
            options.as_object().unwrap(),
        )
        .await;
    (outcome, sent.await.unwrap())
}

/// The outcome of a call that must not send anything.
async fn refused(
    route: &ModelRoute,
    facts: &ModelCallFacts,
    request: ModelCallRequest,
    options: Value,
) -> String {
    let error = caller(route, "http://127.0.0.1:9/v1")
        .call(route, facts, request, options.as_object().unwrap())
        .await
        .unwrap_err();
    assert_eq!(error.kind, ModelCallErrorKind::InvalidRequest, "{error:?}");
    assert!(!error.retryable);
    error.message
}

fn body(request: &str) -> Value {
    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
}

fn picture(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
    let image = RgbaImage::from_pixel(width, height, Rgba([200, 20, 20, 255]));
    let mut bytes = Cursor::new(Vec::new());
    match format {
        ImageFormat::Jpeg => DynamicImage::from(DynamicImage::ImageRgba8(image).to_rgb8()),
        _ => DynamicImage::ImageRgba8(image),
    }
    .write_to(&mut bytes, format)
    .unwrap();
    bytes.into_inner()
}

fn file(bytes: Vec<u8>, media_type: &str, name: &str) -> InputFile {
    InputFile {
        bytes,
        media_type: media_type.to_owned(),
        name: Some(name.to_owned()),
    }
}

fn png() -> InputFile {
    file(picture(4, 2, ImageFormat::Png), "image/png", "step.png")
}

fn generate(content: Vec<InputPart>, schema: Option<Value>) -> ModelCallRequest {
    ModelCallRequest::Generate {
        instructions: Some("Be brief.".to_owned()),
        content,
        schema,
    }
}

fn hello() -> ModelCallRequest {
    generate(vec![InputPart::Text("Hello".to_owned())], None)
}

fn mixed() -> ModelCallRequest {
    generate(
        vec![
            InputPart::Text("Look".to_owned()),
            InputPart::Json(json!({ "a": [1] })),
            InputPart::File(png()),
            InputPart::File(file(b"%PDF-1.4".to_vec(), "application/pdf", "bill.pdf")),
            InputPart::File(file(
                b"a,b".to_vec(),
                "text/csv; charset=utf-8",
                "table.csv",
            )),
        ],
        None,
    )
}

fn strict_schema() -> Value {
    json!({ "type": "object", "properties": { "n": { "type": "integer" } }, "required": ["n"] })
}

fn loose_schema() -> Value {
    json!({ "type": "object", "properties": { "n": { "type": "integer" }, "note": { "type": "string" } }, "required": ["n"] })
}

fn responses_answer(text: &str) -> Value {
    json!({
        "id": "resp", "status": "completed",
        "output": [
            { "type": "reasoning", "content": [{ "type": "reasoning_text", "text": "hidden" }] },
            { "type": "message", "content": [{ "type": "output_text", "text": text }] }
        ],
        "usage": { "output_tokens": 3 }
    })
}

fn completions_answer(text: &str, finish_reason: &str) -> Value {
    json!({
        "id": "c", "usage": { "completion_tokens": 3, "cost": 0.1 },
        "choices": [{ "index": 0, "finish_reason": finish_reason, "message": { "role": "assistant", "content": text } }]
    })
}

fn messages_answer(text: &str, stop_reason: &str) -> Value {
    json!({
        "id": "m", "stop_reason": stop_reason, "usage": { "output_tokens": 3 },
        "content": [{ "type": "thinking", "thinking": "hidden", "signature": "s" }, { "type": "text", "text": text }]
    })
}

#[tokio::test(flavor = "current_thread")]
async fn responses_get_every_part_in_its_native_form() {
    let route = route("openai", "openai:responses");
    let (outcome, sent) = exchange(
        &route,
        mixed(),
        json!({ "max_output_tokens": 200, "reasoning_effort": "none" }),
        200,
        responses_answer("Hi"),
    )
    .await;
    assert_eq!(
        outcome.unwrap(),
        ModelCallReply {
            answer: ModelCallAnswer::Text("Hi".to_owned()),
            usage: Some(json!({ "output_tokens": 3 })),
        }
    );
    assert!(sent.starts_with("POST /v1/responses "));
    assert!(sent.contains(&format!("authorization: Bearer {KEY}")));
    let image = parts::data_url("image/png", &parts::base64(&png().bytes));
    assert_eq!(
        body(&sent),
        json!({
            "model": "test-model",
            "instructions": "Be brief.",
            "store": false,
            "stream": false,
            "max_output_tokens": 200,
            "reasoning": { "effort": "none" },
            "input": [{ "role": "user", "content": [
                { "type": "input_text", "text": "Look" },
                { "type": "input_text", "text": "{\"a\":[1]}" },
                { "type": "input_image", "image_url": image },
                { "type": "input_file", "filename": "bill.pdf", "file_data": "data:application/pdf;base64,JVBERi0xLjQ=" },
                { "type": "input_text", "text": "[document: table.csv]\n\na,b" }
            ] }]
        })
    );
}

#[tokio::test(flavor = "current_thread")]
async fn completions_follow_the_dialect_of_their_provider() {
    let options = json!({ "max_output_tokens": 200 });
    let sent = |provider: &'static str, request, options: Value| async move {
        let route = route(provider, "openai:completions");
        let answer = completions_answer("{\"n\":1}", "stop");
        let (outcome, sent) = exchange(&route, request, options, 200, answer).await;
        outcome.unwrap();
        body(&sent)
    };

    let request = sent("openrouter", mixed(), options.clone()).await;
    assert_eq!(request["max_completion_tokens"], 200);
    assert_eq!(request["messages"][0]["role"], "developer");
    let content = request["messages"][1]["content"].as_array().unwrap();
    let kinds: Vec<_> = content
        .iter()
        .map(|part| part["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["text", "text", "image_url", "file", "text"]);
    assert_eq!(content[3]["file"]["filename"], "bill.pdf");

    let request = sent(
        "deepseek",
        hello(),
        json!({ "max_output_tokens": 200, "reasoning_effort": "none" }),
    )
    .await;
    assert_eq!(request["max_tokens"], 200);
    assert_eq!(request["thinking"], json!({ "type": "disabled" }));
    assert_eq!(
        request["messages"],
        json!([{ "role": "system", "content": "Be brief." }, { "role": "user", "content": "Hello" }])
    );

    // Which form a schema has, and whether the instructions repeat it.
    for (provider, schema, form, told) in [
        ("openai", strict_schema(), json!("json_schema"), false),
        ("openai", loose_schema(), json!("json_schema"), false),
        ("openrouter", strict_schema(), json!("json_schema"), true),
        ("openrouter", loose_schema(), json!("json_object"), true),
        ("deepseek", strict_schema(), json!("json_object"), true),
        ("own-server", strict_schema(), Value::Null, true),
    ] {
        let strict = schema == strict_schema();
        let hello = vec![InputPart::Text("Hello".to_owned())];
        let request = sent(provider, generate(hello, Some(schema)), json!({})).await;
        assert_eq!(request["response_format"]["type"], form, "{provider}");
        if form == "json_schema" {
            assert_eq!(request["response_format"]["json_schema"]["strict"], strict);
        }
        let instructions = request["messages"][0]["content"].as_str().unwrap();
        assert_eq!(
            instructions.contains("JSON Schema"),
            told,
            "{provider}: {instructions}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn messages_get_a_schema_natively_only_where_it_is_strict() {
    let route = route("anthropic", "anthropic:messages");
    let (outcome, sent) = exchange(
        &route,
        generate(
            vec![
                InputPart::File(png()),
                InputPart::File(file(b"%PDF-1.4".to_vec(), "application/pdf", "bill.pdf")),
            ],
            Some(strict_schema()),
        ),
        json!({ "reasoning_effort": "low" }),
        200,
        messages_answer("{\"n\":7}", "end_turn"),
    )
    .await;
    assert_eq!(
        outcome.unwrap().answer,
        ModelCallAnswer::Json(json!({ "n": 7 }))
    );
    assert!(sent.starts_with("POST /v1/messages "));
    assert!(sent.contains(&format!("x-api-key: {KEY}")));
    let request = body(&sent);
    assert_eq!(request["system"], "Be brief.");
    assert_eq!(request["max_tokens"], 32_768);
    assert_eq!(request["thinking"], json!({ "type": "adaptive" }));
    assert_eq!(request["output_config"]["effort"], "low");
    assert_eq!(request["output_config"]["format"]["type"], "json_schema");
    let kinds = request["messages"][0]["content"].as_array().unwrap();
    assert_eq!(kinds[0]["source"]["media_type"], "image/png");
    assert_eq!(kinds[1]["title"], "bill.pdf");

    let (outcome, sent) = exchange(
        &route,
        generate(
            vec![InputPart::Text("Hello".to_owned())],
            Some(loose_schema()),
        ),
        json!({}),
        200,
        messages_answer("```json\n{\"n\":7}\n```", "end_turn"),
    )
    .await;
    assert_eq!(
        outcome.unwrap().answer,
        ModelCallAnswer::Json(json!({ "n": 7 }))
    );
    let request = body(&sent);
    assert!(request.get("output_config").is_none());
    assert!(
        request["system"]
            .as_str()
            .unwrap()
            .starts_with("Be brief.\n\nAnswer with JSON only")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn an_incomplete_answer_is_an_error_with_the_text_that_arrived() {
    use ModelCallErrorKind::{InvalidOutput, Refused, Truncated, Unavailable};
    let responses = |status: &str, reason: &str, text: &str| {
        let mut answer = responses_answer(text);
        answer["status"] = json!(status);
        answer["incomplete_details"] = json!({ "reason": reason });
        answer
    };
    let refusal = json!({
        "id": "resp", "status": "completed",
        "output": [{ "type": "message", "content": [{ "type": "refusal", "refusal": "I can't help with that." }] }]
    });
    let mut stopped = messages_answer("", "refusal");
    stopped["stop_details"] =
        json!({ "type": "refusal", "category": "cyber", "explanation": "Not allowed." });
    let failed = json!({ "id": "resp", "status": "failed", "output": [], "error": { "code": "server_error", "message": "Oops" } });
    let upstream = json!({ "error": { "code": 502, "message": "Upstream is down" } });
    for (api_kind, answer, kind, partial, said) in [
        (
            "openai:responses",
            responses("incomplete", "max_output_tokens", "Once"),
            Truncated,
            Some("Once"),
            "cut off",
        ),
        (
            "openai:responses",
            responses("incomplete", "max_output_tokens", ""),
            Truncated,
            None,
            "thinking counts too",
        ),
        (
            "openai:responses",
            responses("incomplete", "content_filter", "Once"),
            Refused,
            Some("Once"),
            "filter",
        ),
        (
            "openai:responses",
            refusal,
            Refused,
            None,
            "I can't help with that.",
        ),
        (
            "openai:responses",
            responses_answer(" "),
            InvalidOutput,
            None,
            "answered nothing",
        ),
        ("openai:responses", failed, Unavailable, None, "Oops"),
        (
            "openai:completions",
            completions_answer("Once", "length"),
            Truncated,
            Some("Once"),
            "cut off",
        ),
        (
            "openai:completions",
            completions_answer("", "content_filter"),
            Refused,
            None,
            "filter",
        ),
        (
            "openai:completions",
            upstream,
            Unavailable,
            None,
            "Upstream is down",
        ),
        (
            "anthropic:messages",
            messages_answer("Once", "max_tokens"),
            Truncated,
            Some("Once"),
            "cut off",
        ),
        ("anthropic:messages", stopped, Refused, None, "Not allowed."),
    ] {
        let provider = if api_kind == "anthropic:messages" {
            "anthropic"
        } else {
            "openai"
        };
        let route = route(provider, api_kind);
        let (outcome, _) = exchange(&route, hello(), json!({}), 200, answer).await;
        let error = outcome.unwrap_err();
        assert_eq!(error.kind, kind, "{error:?}");
        assert_eq!(error.partial_text.as_deref(), partial, "{error:?}");
        assert!(error.message.contains(said), "{error:?}");
        assert_eq!(error.retryable, kind == Unavailable, "{error:?}");
    }

    let route = route("openai", "openai:responses");
    for text in ["{\"n\":\"one\"}", "It is one."] {
        let request = generate(
            vec![InputPart::Text("Hello".to_owned())],
            Some(strict_schema()),
        );
        let (outcome, _) = exchange(&route, request, json!({}), 200, responses_answer(text)).await;
        let error = outcome.unwrap_err();
        assert_eq!(error.kind, InvalidOutput);
        assert_eq!(error.partial_text.as_deref(), Some(text));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_failure_says_what_to_do_and_whether_to_try_again() {
    use ModelCallErrorKind::{InvalidRequest, Refused, Unavailable};
    let error =
        |code: Value, message: &str| json!({ "error": { "code": code, "message": message } });
    let mut wrong_field = error(json!("invalid_value"), "Not divisible by 16.");
    wrong_field["error"]["param"] = json!("size");
    let mut wrapped = error(json!(400), "Provider returned error");
    wrapped["error"]["metadata"] =
        json!({ "raw": "{\"error\":{\"message\":\"Too many pixels\"}}" });
    let mut blocked = error(json!(400), "Could not generate an image (STOP)");
    blocked["error"]["metadata"] = json!({ "finish_reason": "STOP" });
    let echoed = format!("Incorrect API key provided: {KEY}");
    for (status, answer, kind, retryable, said) in [
        (
            400,
            wrong_field,
            InvalidRequest,
            false,
            "size: Not divisible by 16.",
        ),
        (400, wrapped, InvalidRequest, false, "Too many pixels"),
        (400, blocked, Refused, false, "Could not generate an image"),
        (
            400,
            error(json!("moderation_blocked"), "Rejected by the safety system"),
            Refused,
            false,
            "safety system",
        ),
        (
            401,
            error(json!("invalid_api_key"), &echoed),
            Unavailable,
            false,
            "credentials",
        ),
        (
            402,
            error(json!(402), "Insufficient credits"),
            Unavailable,
            false,
            "Insufficient credits",
        ),
        (
            403,
            error(Value::Null, &echoed),
            Unavailable,
            false,
            "<redacted>",
        ),
        (
            404,
            error(json!("model_not_found"), "No such model"),
            InvalidRequest,
            false,
            "test-model",
        ),
        (
            429,
            error(json!("rate_limit_exceeded"), "Slow down"),
            Unavailable,
            true,
            "Slow down",
        ),
        (
            429,
            error(json!("insufficient_quota"), "Quota is used up"),
            Unavailable,
            false,
            "Quota",
        ),
        (
            503,
            error(Value::Null, "Overloaded"),
            Unavailable,
            true,
            "503",
        ),
    ] {
        for (provider, api_kind, request) in [
            ("openai", "openai:responses", hello()),
            (
                "openai",
                "openai:images",
                ModelCallRequest::Image {
                    prompt: "x".to_owned(),
                    images: Vec::new(),
                    mask: None,
                },
            ),
        ] {
            let route = route(provider, api_kind);
            let (outcome, _) = exchange(&route, request, json!({}), status, answer.clone()).await;
            let error = outcome.unwrap_err();
            assert_eq!(
                (error.kind, error.retryable),
                (kind, retryable),
                "{status} {error:?}"
            );
            assert!(error.message.contains(said), "{status} {error:?}");
            assert!(!error.message.contains(KEY), "{error:?}");
        }
    }

    let route = route("openai", "openai:responses");
    let options = Map::new();
    let facts = ModelCallFacts::default();
    let (base_url, _) = server(429, "retry-after: 7\r\n", "{}".to_owned()).await;
    let limited = caller(&route, &base_url)
        .call(&route, &facts, hello(), &options)
        .await
        .unwrap_err();
    assert_eq!(limited.retry_after, Some(Duration::from_secs(7)));
    let unreachable = caller(&route, "http://127.0.0.1:9/v1")
        .call(&route, &facts, hello(), &options)
        .await
        .unwrap_err();
    assert_eq!(unreachable.kind, Unavailable);
    assert!(unreachable.retryable);
    let unknown = ModelCaller::new(Arc::new(StaticModelProviders::new()))
        .unwrap()
        .call(&route, &facts, hello(), &options)
        .await
        .unwrap_err();
    assert_eq!((unknown.kind, unknown.retryable), (Unavailable, false));
}

#[tokio::test(flavor = "current_thread")]
async fn what_a_model_does_not_take_is_refused_before_sending() {
    let facts = ModelCallFacts::default();
    let route = |api_kind| route("openai", api_kind);
    let with = |file| {
        generate(
            vec![InputPart::Text("x".to_owned()), InputPart::File(file)],
            None,
        )
    };
    let audio = || file(b"RIFF".to_vec(), "audio/ogg", "note.ogg");
    let text_only = ModelCallFacts {
        input_types: Some(vec![ModelInputType::Text]),
        max_output_tokens: Some(100),
        reasoning_efforts: Some(vec!["low".to_owned()]),
        ..ModelCallFacts::default()
    };
    let responses = route("openai:responses");
    for (facts, request, options, said) in [
        (
            &facts,
            with(audio()),
            json!({}),
            "input.content[1] is audio/ogg",
        ),
        (
            &facts,
            with(file(b"no image".to_vec(), "image/png", "a.png")),
            json!({}),
            "no readable image",
        ),
        (
            &facts,
            with(file(vec![0xff], "text/plain", "a.txt")),
            json!({}),
            "no text in UTF-8",
        ),
        (&text_only, with(png()), json!({}), "takes only text"),
        (
            &text_only,
            hello(),
            json!({ "max_output_tokens": 101 }),
            "options.max_output_tokens",
        ),
        (
            &text_only,
            hello(),
            json!({ "reasoning_effort": "high" }),
            "options.reasoning_effort",
        ),
        (&facts, hello(), json!({ "temperature": 1 }), "temperature"),
        (
            &facts,
            ModelCallRequest::Decide {
                content: Vec::new(),
                questions: BTreeMap::new(),
            },
            json!({}),
            "it is for generate",
        ),
    ] {
        let message = refused(&responses, facts, request, options).await;
        assert!(message.contains(said), "{message}");
    }
    let image = |images, mask| ModelCallRequest::Image {
        prompt: "x".to_owned(),
        images,
        mask,
    };
    let jpeg = || file(picture(4, 2, ImageFormat::Jpeg), "image/jpeg", "a.jpg");
    let one_image = ModelCallFacts {
        parameters: Some(
            json!({ "input_references": { "type": "range", "min": 1, "max": 1 }, "n": { "type": "range", "min": 1, "max": 2 }, "seed": { "type": "boolean" }, "quality": { "type": "enum", "values": ["low"] } }),
        ),
        ..ModelCallFacts::default()
    };
    let no_image = ModelCallFacts {
        parameters: Some(json!({})),
        ..ModelCallFacts::default()
    };
    for (api_kind, facts, request, options, said) in [
        (
            "openai:images",
            &facts,
            image(vec![audio()], None),
            json!({}),
            "input.images[0] is audio/ogg",
        ),
        (
            "openai:images",
            &facts,
            image(vec![png()], Some(jpeg())),
            json!({}),
            "input.mask must be a PNG",
        ),
        (
            "openai:images",
            &facts,
            image(Vec::new(), None),
            json!({ "seed": 1 }),
            "seed",
        ),
        (
            "openai:images",
            &text_only,
            image(vec![png()], None),
            json!({}),
            "takes no images",
        ),
        (
            "openrouter:images",
            &facts,
            image(vec![png()], Some(png())),
            json!({}),
            "takes no mask",
        ),
        (
            "openrouter:images",
            &one_image,
            image(Vec::new(), None),
            json!({}),
            "needs 1 to 1 images",
        ),
        (
            "openrouter:images",
            &no_image,
            image(vec![png()], None),
            json!({}),
            "takes no images",
        ),
        (
            "openrouter:images",
            &one_image,
            image(vec![png()], None),
            json!({ "count": 3 }),
            "options.count",
        ),
        (
            "openrouter:images",
            &one_image,
            image(vec![png()], None),
            json!({ "quality": "high" }),
            "options.quality",
        ),
        (
            "openrouter:images",
            &one_image,
            image(vec![png()], None),
            json!({ "size": "2x2" }),
            "size",
        ),
    ] {
        let message = refused(&route(api_kind), facts, request, options).await;
        assert!(message.contains(said), "{message}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_slow_answer_is_not_asked_for_again() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    // Connected, but nobody ever answers.
    let route = route("openai", "openai:responses");
    let error = caller_within(&route, &base_url, Duration::from_millis(200))
        .call(&route, &ModelCallFacts::default(), hello(), &Map::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind, ModelCallErrorKind::Unavailable);
    assert!(!error.retryable, "{error:?}");
    assert!(error.message.contains("did not answer"), "{error}");
}

#[tokio::test(flavor = "current_thread")]
async fn an_error_inside_a_successful_answer_means_what_it_says() {
    use ModelCallErrorKind::{InvalidRequest, Refused, Unavailable};
    let picture = || ModelCallRequest::Image {
        prompt: "x".to_owned(),
        images: Vec::new(),
        mask: None,
    };
    for (code, message, kind, retryable) in [
        (json!("content_filter"), "Not allowed", Refused, false),
        (json!("content_policy_violation"), "No", Refused, false),
        (
            json!(400),
            "This model's maximum context length is 8 tokens",
            InvalidRequest,
            false,
        ),
        (json!("invalid_value"), "Wrong size", InvalidRequest, false),
        (json!(502), "Upstream is down", Unavailable, true),
        (json!("429"), "Slow down", Unavailable, true),
        (json!("server_error"), "Oops", Unavailable, true),
        (
            json!("insufficient_quota"),
            "Quota is used up",
            Unavailable,
            false,
        ),
        (Value::Null, "Something broke", Unavailable, false),
    ] {
        let error = json!({ "code": code, "message": message });
        let mut in_choice = completions_answer("Once", "error");
        in_choice["choices"][0]["error"] = error.clone();
        let failed = json!({ "id": "resp", "status": "failed", "output": [], "error": { "code": code.as_str(), "message": message } });
        for (api_kind, request, answer) in [
            ("openai:completions", hello(), json!({ "error": error })),
            ("openai:completions", hello(), in_choice),
            ("openai:responses", hello(), failed),
            (
                "openai:decisions",
                decide(vec![InputPart::Text("x".to_owned())]),
                json!({ "error": error }),
            ),
            ("openai:images", picture(), json!({ "error": error })),
            ("openrouter:images", picture(), json!({ "error": error })),
        ] {
            // Responses only has words for codes.
            if api_kind == "openai:responses" && code.is_number() {
                continue;
            }
            let route = route("openai", api_kind);
            let (outcome, _) = exchange(&route, request, json!({}), 200, answer).await;
            let error = outcome.unwrap_err();
            assert_eq!(
                (error.kind, error.retryable),
                (kind, retryable),
                "{api_kind} {error:?}"
            );
            assert!(error.message.contains(message), "{api_kind} {error:?}");
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_text_file_comes_with_its_name_whatever_its_type() {
    let route = route("openai", "openai:completions");
    for media_type in [
        "text/plain",
        "application/json",
        "application/x-python",
        "image/svg+xml",
    ] {
        let request = generate(
            vec![InputPart::File(file(
                b"a = 1".to_vec(),
                media_type,
                "a.file",
            ))],
            None,
        );
        let answer = completions_answer("Hi", "stop");
        let (outcome, sent) = exchange(&route, request, json!({}), 200, answer).await;
        outcome.unwrap();
        assert_eq!(
            body(&sent)["messages"][1]["content"],
            "[document: a.file]\n\na = 1"
        );
    }
    for bytes in [vec![0xff, 0xfe], b"PK\0\x03".to_vec()] {
        let request = generate(
            vec![InputPart::File(file(bytes, "application/zip", "a.zip"))],
            None,
        );
        let message = refused(&route, &ModelCallFacts::default(), request, json!({})).await;
        assert!(
            message.contains("is application/zip, but no text"),
            "{message}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_schema_that_can_not_be_checked_is_refused_before_sending() {
    let route = route("openai", "openai:responses");
    let schema = json!({ "type": "object", "properties": { "a": { "$ref": "#/$defs/Missing" } } });
    let request = generate(vec![InputPart::Text("x".to_owned())], Some(schema));
    let message = refused(&route, &ModelCallFacts::default(), request, json!({})).await;
    assert!(message.contains("#/$defs/Missing"), "{message}");
}

fn questions() -> BTreeMap<String, Question> {
    serde_json::from_value(json!({
        "is it done?": { "type": "yes_no", "question": "Done?" },
        "next": { "type": "choice", "question": "What next?", "choices": { "wait": "Still loading", "other": null } },
        "speed": { "type": "score", "question": "How fast?", "levels": ["slow", "fast"] }
    }))
    .unwrap()
}

fn decide(content: Vec<InputPart>) -> ModelCallRequest {
    ModelCallRequest::Decide {
        content,
        questions: questions(),
    }
}

fn expected_answers() -> ModelCallAnswer {
    ModelCallAnswer::Answers(BTreeMap::from([
        (
            "is it done?".to_owned(),
            Answer::YesNo { probability: 0.25 },
        ),
        (
            "next".to_owned(),
            Answer::Choice {
                choice: "wait".to_owned(),
                probabilities: Some(BTreeMap::from([
                    ("wait".to_owned(), 0.75),
                    ("other".to_owned(), 0.25),
                ])),
            },
        ),
        (
            "speed".to_owned(),
            Answer::Score {
                score: 1.0,
                probabilities: Some(vec![0.0, 1.0]),
            },
        ),
    ]))
}

#[tokio::test(flavor = "current_thread")]
async fn openai_decides_in_its_own_words() {
    let (outcome, sent) = exchange(
        &route("openai", "openai:decisions"),
        decide(vec![
            InputPart::Text("Look".to_owned()),
            InputPart::Json(json!({ "a": 1 })),
            InputPart::Json(json!(3)),
            InputPart::File(file(picture(4, 2, ImageFormat::WebP), "image/webp", "a.webp")),
        ]),
        json!({}),
        200,
        json!({
            "answers": [
                { "type": "score", "name": "speed", "score": 1, "confidence": 1,
                  "probabilities": [{ "value": 1, "label": "fast", "probability": 1 }, { "value": 0, "label": "slow", "probability": 0 }] },
                { "type": "predicate", "name": "is it done?", "probability": 0.25 },
                { "type": "choice", "name": "next", "choice": "wait", "confidence": 0.5,
                  "probabilities": [{ "value": "wait", "probability": 0.75 }, { "value": "other", "probability": 0.25 }] }
            ],
            "usage": { "input_tokens": 5 }
        }),
    )
    .await;
    let reply = outcome.unwrap();
    assert_eq!(reply.answer, expected_answers());
    assert_eq!(reply.usage, Some(json!({ "input_tokens": 5 })));
    assert!(sent.starts_with("POST /v1/decisions "));
    let mut request = body(&sent);
    let image = request["input"][0]["content"][3]["image_url"].take();
    assert!(
        image
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    assert_eq!(
        request,
        json!({
            "model": "test-model",
            "input": [{ "role": "user", "content": [
                { "type": "input_text", "text": "Look" },
                { "type": "input_json", "data": { "a": 1 } },
                { "type": "input_text", "text": "3" },
                { "type": "input_image", "image_url": null }
            ] }],
            "questions": [
                { "type": "predicate", "name": "is it done?", "instructions": "Done?" },
                { "type": "choice", "name": "next", "instructions": "What next?",
                  "choices": [{ "value": "other" }, { "value": "wait", "description": "Still loading" }] },
                { "type": "score", "name": "speed", "instructions": "How fast?",
                  "levels": [{ "label": "slow" }, { "label": "fast" }] }
            ]
        })
    );
}

#[tokio::test(flavor = "current_thread")]
async fn openrouter_decides_in_its_own_words_and_under_its_own_names() {
    let (outcome, sent) = exchange(
        &route("openrouter", "openrouter:decisions"),
        decide(vec![
            InputPart::Text("Look".to_owned()),
            InputPart::Json(json!({ "type": "image_url", "image_url": { "url": "https://example.com/x" } })),
            InputPart::File(png()),
        ]),
        json!({}),
        200,
        json!({
            "answers": {
                "question_1": { "type": "noul", "noul": 0.25 },
                "question_2": { "type": "choice", "choice": "wait", "probabilities": { "wait": 0.75, "other": 0.25 } },
                "question_3": { "type": "score", "score": 1, "legend": {}, "probabilities": { "0": 0, "1": 1 } }
            },
            "usage": { "cost": 0.1 }
        }),
    )
    .await;
    assert_eq!(outcome.unwrap().answer, expected_answers());
    let request = body(&sent);
    assert_eq!(
        request["questions"],
        json!({
            "question_1": { "type": "noul", "instructions": "Done?" },
            "question_2": { "type": "choice", "instructions": "What next?", "criteria": { "wait": "Still loading", "other": "other" } },
            "question_3": { "type": "score", "instructions": "How fast?", "criteria": ["slow", "fast"] }
        })
    );
    assert_eq!(request["state"][0], "Look");
    // Never as an object, which could be an image for the provider to fetch.
    assert_eq!(
        request["state"][1],
        r#"{"image_url":{"url":"https://example.com/x"},"type":"image_url"}"#
    );
    assert_eq!(request["state"][2]["type"], "image_url");
}

#[tokio::test(flavor = "current_thread")]
async fn a_question_can_be_refused_but_not_left_out_or_answered_wrongly() {
    let route = route("openrouter", "openrouter:decisions");
    let ask = |next: Value| {
        let route = route.clone();
        let request = ModelCallRequest::Decide {
            content: vec![InputPart::Text("x".to_owned())],
            questions: questions()
                .into_iter()
                .filter(|(name, _)| name != "is it done?")
                .collect(),
        };
        async move {
            let answers =
                json!({ "answers": { "next": next, "speed": { "type": "score", "score": 0.5 } } });
            exchange(&route, request, json!({}), 200, answers).await.0
        }
    };
    let ModelCallAnswer::Answers(answers) = ask(json!({ "type": "refusal" })).await.unwrap().answer
    else {
        panic!("answers");
    };
    assert_eq!(answers["next"], Answer::REFUSED);
    assert_eq!(
        answers["speed"],
        Answer::Score {
            score: 0.5,
            probabilities: None
        }
    );
    for wrong in [
        json!({ "type": "noul", "noul": 0.5 }),
        json!({ "type": "something new" }),
        json!({ "type": "choice", "choice": "run" }),
        json!({ "type": "choice", "choice": "wait", "probabilities": { "wait": 7 } }),
    ] {
        let error = ask(wrong).await.unwrap_err();
        assert_eq!(error.kind, ModelCallErrorKind::InvalidOutput);
        assert!(error.message.contains("next"), "{error}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn openai_makes_images_and_edits_them_with_a_mask() {
    let route = route("openai", "openai:images");
    let answer = json!({
        "data": [
            { "b64_json": parts::base64(&picture(4, 2, ImageFormat::Png)), "encrypted_edit_state": "x" },
            { "b64_json": parts::base64(&picture(3, 5, ImageFormat::Jpeg)) }
        ],
        "usage": { "output_tokens": 9 }
    });
    let options = json!({ "size": "1536x1024", "quality": "low", "count": 2, "output_format": "png", "background": "opaque" });
    let prompt = || "A forest".to_owned();
    let request = ModelCallRequest::Image {
        prompt: prompt(),
        images: Vec::new(),
        mask: None,
    };
    let (outcome, sent) = exchange(&route, request, options.clone(), 200, answer.clone()).await;
    let ModelCallAnswer::Images(images) = outcome.unwrap().answer else {
        panic!("images");
    };
    let sizes: Vec<_> = images
        .iter()
        .map(|image| (image.media_type.as_str(), image.width, image.height))
        .collect();
    assert_eq!(sizes, [("image/png", 4, 2), ("image/jpeg", 3, 5)]);
    assert!(sent.starts_with("POST /v1/images/generations "));
    assert_eq!(
        body(&sent),
        json!({ "model": "test-model", "prompt": "A forest", "n": 2, "size": "1536x1024", "quality": "low", "output_format": "png", "background": "opaque" })
    );

    let request = ModelCallRequest::Image {
        prompt: prompt(),
        images: vec![png(), png()],
        mask: Some(png()),
    };
    let (outcome, sent) = exchange(&route, request, options, 200, answer).await;
    outcome.unwrap();
    assert!(sent.starts_with("POST /v1/images/edits "));
    assert_eq!(sent.matches("name=\"image[]\"").count(), 2);
    assert_eq!(sent.matches("name=\"mask\"").count(), 1);
    assert!(sent.contains("name=\"n\"\r\n\r\n2\r\n"));

    let request = ModelCallRequest::Image {
        prompt: prompt(),
        images: Vec::new(),
        mask: None,
    };
    // The readable one of two was paid for as well.
    let answer = json!({ "data": [{ "b64_json": "?" }, { "b64_json": parts::base64(&picture(4, 2, ImageFormat::Png)) }] });
    let (outcome, _) = exchange(&route, request.clone(), json!({}), 200, answer).await;
    assert!(
        matches!(outcome.unwrap().answer, ModelCallAnswer::Images(images) if images.len() == 1)
    );
    let answer = json!({ "data": [{ "b64_json": "?" }] });
    let (outcome, _) = exchange(&route, request.clone(), json!({}), 200, answer).await;
    assert_eq!(outcome.unwrap_err().kind, ModelCallErrorKind::InvalidOutput);
    let (outcome, _) = exchange(&route, request, json!({}), 200, json!({ "data": [] })).await;
    assert_eq!(outcome.unwrap_err().kind, ModelCallErrorKind::InvalidOutput);
}

#[tokio::test(flavor = "current_thread")]
async fn openrouter_makes_images_from_references() {
    let route = route("openrouter", "openrouter:images");
    let request = ModelCallRequest::Image {
        prompt: "A forest".to_owned(),
        images: vec![png()],
        mask: None,
    };
    let answer = json!({ "data": [{ "b64_json": parts::base64(&picture(4, 2, ImageFormat::WebP)), "media_type": "image/png" }] });
    let options = json!({ "aspect_ratio": "16:9", "resolution": "2K", "seed": 7, "count": 1 });
    let (outcome, sent) = exchange(&route, request, options, 200, answer).await;
    let ModelCallAnswer::Images(images) = outcome.unwrap().answer else {
        panic!("images");
    };
    // What the bytes are, whatever the provider calls them.
    assert_eq!(images[0].media_type, "image/webp");
    assert!(sent.starts_with("POST /v1/images "));
    let url = parts::data_url("image/png", &parts::base64(&png().bytes));
    assert_eq!(
        body(&sent),
        json!({
            "model": "test-model", "prompt": "A forest", "n": 1, "aspect_ratio": "16:9", "resolution": "2K", "seed": 7,
            "input_references": [{ "type": "image_url", "image_url": { "url": url } }]
        })
    );
}

#[test]
fn the_options_of_a_router_model_are_the_ones_it_lists() {
    let facts = ModelCallFacts {
        parameters: Some(json!({
            "n": { "type": "range", "min": 1, "max": 4 },
            "aspect_ratio": { "type": "enum", "values": ["1:1", "16:9"] },
            "output_compression": { "type": "range", "min": 0, "max": 100 }
        })),
        ..ModelCallFacts::default()
    };
    let schema = options_schema(&route("openrouter", "openrouter:images"), &facts);
    assert_eq!(
        schema["properties"],
        json!({
            "count": { "type": "integer", "minimum": 1, "maximum": 4, "description": "How many images to make." },
            "aspect_ratio": { "type": "string", "enum": ["1:1", "16:9"], "description": "Such as 16:9." }
        })
    );
    let decide = options_schema(&route("openai", "openai:decisions"), &facts);
    assert_eq!(
        decide,
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    );
}
