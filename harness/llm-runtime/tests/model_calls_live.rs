//! Direct model calls against the real providers. They cost a few cents.
//!
//! ```text
//! cargo test -p llm-runtime --test model_calls_live -- --ignored --nocapture
//! ```

#[path = "support/config.rs"]
mod config;

use std::{collections::BTreeMap, io::Cursor, sync::Arc};

use config::env_or_dotenv_var;
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use llm_runtime::{
    ResolvedEndpoint, ResolvedModelProvider, ResolvedProviderAuth, StaticModelProviders,
    calls::{
        InputFile, InputPart, MadeImage, ModelCallAnswer, ModelCallError, ModelCallFacts,
        ModelCallReply, ModelCallRequest, ModelCaller, ModelRoute,
    },
};
use serde_json::{Value, json};
use tools::model_call::{Answer, ModelCallErrorKind, Question};

const OPENAI: &str = "gpt-6-luna";
const CLAUDE: &str = "claude-haiku-5-5";
const DEEPSEEK: &str = "deepseek-flash";
const OPENAI_IMAGES: &str = "gpt-image-2.6-flare";
const RESPONSES: &str = "openai:responses";
const COMPLETIONS: &str = "openai:completions";
const MESSAGES: &str = "anthropic:messages";

/// The models of the generate tests, each through its API. The last two get no native
/// structured output: one OpenRouter ignores, the other is behind an unknown server.
const WRITERS: [(&str, &str, &str); 10] = [
    ("openai", RESPONSES, OPENAI),
    ("openai", COMPLETIONS, OPENAI),
    ("anthropic", MESSAGES, CLAUDE),
    ("anthropic", MESSAGES, "claude-haiku-4-5"),
    ("deepseek", COMPLETIONS, DEEPSEEK),
    ("openrouter", COMPLETIONS, "google/gemini-3.8-flash"),
    ("openrouter", COMPLETIONS, "mistralai/mistral-5-nano"),
    ("openrouter", COMPLETIONS, "anthropic/claude-haiku-5.5"),
    ("openrouter", COMPLETIONS, "amazon/nova-lite-v1"),
    ("own-server", COMPLETIONS, DEEPSEEK),
];

fn key(name: &str) -> String {
    let key = env_or_dotenv_var(name)
        .unwrap_or_else(|_| panic!("{name} must be set in env or root .env"));
    assert!(!key.trim().is_empty(), "{name} is empty");
    key
}

fn caller() -> ModelCaller {
    let with_endpoint = |url: &str, name: &str, kinds: &[&str]| ResolvedModelProvider {
        auth: Some(ResolvedProviderAuth::api_key(key(name))),
        endpoint: Some(
            ResolvedEndpoint::new(
                url,
                &BTreeMap::new(),
                kinds.iter().map(|kind| (*kind).to_owned()),
            )
            .unwrap(),
        ),
    };
    let deepseek = || {
        with_endpoint(
            "https://api.deepseek.com",
            "DEEPSEEK_API_KEY",
            &[COMPLETIONS],
        )
    };
    let providers = StaticModelProviders::new()
        .with_key("openai", key("OPENAI_API_KEY"))
        .with_key("anthropic", key("ANTHROPIC_API_KEY"))
        .with_provider("deepseek", deepseek())
        .with_provider("own-server", deepseek())
        .with_provider(
            "openrouter",
            with_endpoint(
                "https://openrouter.ai/api/v1",
                "OPENROUTER_API_KEY",
                &[COMPLETIONS, "openrouter:decisions", "openrouter:images"],
            ),
        );
    ModelCaller::new(Arc::new(providers)).unwrap()
}

type Outcome = Result<ModelCallReply, ModelCallError>;

async fn call(target: (&str, &str, &str), request: ModelCallRequest, options: Value) -> Outcome {
    let (provider, api_kind, model) = target;
    let route = ModelRoute {
        provider_id: provider.to_owned(),
        api_kind: api_kind.to_owned(),
        model: model.to_owned(),
    };
    let options = options.as_object().unwrap();
    let facts = ModelCallFacts::default();
    let caller = caller();
    let mut started = std::time::Instant::now();
    let mut outcome = caller.call(&route, &facts, request.clone(), options).await;
    for _ in 0..2 {
        let Err(error) = &outcome else { break };
        if !error.retryable {
            break;
        }
        eprintln!("{provider} {model} is tried again: {error}");
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        started = std::time::Instant::now();
        outcome = caller.call(&route, &facts, request.clone(), options).await;
    }
    let shown = match &outcome {
        Ok(reply) => match &reply.answer {
            ModelCallAnswer::Images(images) => images
                .iter()
                .map(|image| {
                    let size = image.bytes.len();
                    format!(
                        "{} {}x{} {size} bytes",
                        image.media_type, image.width, image.height
                    )
                })
                .collect::<Vec<_>>()
                .join(", "),
            answer => format!("{answer:?} {}", reply.usage.clone().unwrap_or_default()),
        },
        Err(error) => format!("{error:?}"),
    };
    eprintln!("{provider} {model} in {:?}: {shown}", started.elapsed());
    outcome
}

/// Runs the same check for several models at the same time. Every failure is shown.
async fn each<T, F>(targets: impl IntoIterator<Item = T>, check: impl Fn(T) -> F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let tasks: Vec<_> = targets
        .into_iter()
        .map(|target| tokio::spawn(check(target)))
        .collect();
    let mut failed = 0;
    for task in tasks {
        failed += usize::from(task.await.is_err());
    }
    assert_eq!(failed, 0, "models that failed, see above");
}

fn text(text: &str) -> InputPart {
    InputPart::Text(text.to_owned())
}

fn generate(
    instructions: &str,
    content: Vec<InputPart>,
    schema: Option<Value>,
) -> ModelCallRequest {
    ModelCallRequest::Generate {
        instructions: Some(instructions.to_owned()),
        content,
        schema,
    }
}

fn encoded(image: RgbaImage, format: ImageFormat) -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(image)
        .write_to(&mut bytes, format)
        .unwrap();
    bytes.into_inner()
}

fn file(bytes: Vec<u8>, media_type: &str) -> InputFile {
    InputFile {
        bytes,
        media_type: media_type.to_owned(),
        name: None,
    }
}

const WHITE: Rgba<u8> = Rgba([255, 255, 255, 255]);
const RED: Rgba<u8> = Rgba([220, 20, 20, 255]);
const NOTHING: Rgba<u8> = Rgba([0, 0, 0, 0]);

/// A red square on the left half of a white picture.
fn square(width: u32, format: ImageFormat) -> InputFile {
    let height = width / 2;
    let edge = width / 8;
    let image = RgbaImage::from_fn(width, height, |x, y| {
        if (edge..3 * edge).contains(&x) && (edge..3 * edge).contains(&y) {
            RED
        } else {
            WHITE
        }
    });
    file(encoded(image, format), format.to_mime_type())
}

fn json_answer(outcome: Outcome) -> Value {
    match outcome.unwrap().answer {
        ModelCallAnswer::Json(answer) => answer,
        other => panic!("{other:?}"),
    }
}

fn text_answer(outcome: Outcome) -> String {
    match outcome.unwrap().answer {
        ModelCallAnswer::Text(answer) => answer,
        other => panic!("{other:?}"),
    }
}

fn images_answer(outcome: Outcome) -> Vec<MadeImage> {
    match outcome.unwrap().answer {
        ModelCallAnswer::Images(images) => images,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
#[ignore = "calls paid providers"]
async fn every_writer_follows_its_instructions() {
    each(WRITERS, |target| async move {
        let content = vec![
            text("The capital of"),
            InputPart::Json(json!({ "country": "France" })),
        ];
        let request = generate("Answer with one word.", content, None);
        let answer = text_answer(call(target, request, json!({})).await);
        assert!(answer.contains("Paris"), "{target:?}: {answer}");
    })
    .await;
}

#[tokio::test]
#[ignore = "calls paid providers"]
async fn every_writer_answers_in_json() {
    let content = "Anna Meyer, who has no nickname, ordered 3 lamps and 1 table.";
    each(WRITERS, |target| async move {
        // All required: what strict modes take.
        let strict = json!({
            "type": "object",
            "properties": { "name": { "type": "string" }, "lamps": { "type": "integer" } },
            "required": ["name", "lamps"]
        });
        let request = generate("Extract the order.", vec![text(content)], Some(strict));
        let answer = json_answer(call(target, request, json!({})).await);
        assert_eq!(answer["lamps"], 3, "{target:?}: {answer}");

        // Optional properties and a limit, which no strict mode takes.
        let optional = json!({
            "type": "object",
            "properties": {
                "name": { "type": "string" },
                "nickname": { "type": "string" },
                "lamps": { "type": "integer", "minimum": 1 }
            },
            "required": ["name"]
        });
        let request = generate("Extract the order.", vec![text(content)], Some(optional));
        let answer = json_answer(call(target, request, json!({})).await);
        assert_eq!(answer["lamps"], 3, "{target:?}: {answer}");
    })
    .await;
}

#[tokio::test]
#[ignore = "calls paid providers"]
async fn every_writer_takes_definitions_unions_and_a_list() {
    each(WRITERS, |target| async move {
        let content = || vec![text("3 lamps, black. 1 table, color unknown.")];
        let definitions = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": { "items": { "type": "array", "items": { "$ref": "#/$defs/Item" } } },
            "required": ["items"],
            "$defs": { "Item": {
                "type": "object",
                "properties": {
                    "what": { "type": "string", "enum": ["lamp", "table"] },
                    "count": { "type": "integer" },
                    "color": { "anyOf": [{ "type": "string" }, { "type": "null" }] }
                },
                "required": ["what", "count", "color"],
                "additionalProperties": false
            } }
        });
        let request = generate("List the items. An unknown color is null.", content(), Some(definitions));
        let answer = json_answer(call(target, request, json!({})).await);
        assert_eq!(answer["items"][0]["count"], 3, "{target:?}: {answer}");
        assert_eq!(answer["items"][1]["color"], Value::Null, "{target:?}: {answer}");

        let list = json!({ "type": "array", "items": { "type": "string", "pattern": "^[a-z]+$" }, "minItems": 2, "maxItems": 2 });
        let request = generate("List what was bought, as singular lowercase words.", content(), Some(list));
        let answer = json_answer(call(target, request, json!({})).await);
        assert_eq!(answer[1], "table", "{target:?}: {answer}");
    })
    .await;
}

#[tokio::test]
#[ignore = "calls paid providers"]
async fn every_writer_with_eyes_sees_images() {
    let blind = ["amazon/nova-lite-v1", "mistralai/mistral-5-nano"];
    let seeing = WRITERS
        .into_iter()
        .filter(|(_, _, model)| !blind.contains(model));
    each(seeing, |target| async move {
        // One small, and one that has to be scaled down.
        for picture in [
            square(400, ImageFormat::WebP),
            square(2100, ImageFormat::Png),
        ] {
            let content = vec![InputPart::File(picture)];
            let question = "Which color has the square? Answer with one word.";
            let request = generate(question, content, None);
            let answer = text_answer(call(target, request, json!({})).await);
            assert!(
                answer.to_lowercase().contains("red"),
                "{target:?}: {answer}"
            );
        }
    })
    .await;
}

/// A page that says "Total due: 450 CHF".
fn bill() -> InputFile {
    let mut pdf = String::from("%PDF-1.4\n");
    let stream = "BT /F1 24 Tf 72 700 Td (Total due: 450 CHF) Tj ET";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
    }
    let start = pdf.len();
    pdf.push_str("xref\n0 6\n0000000000 65535 f \n");
    for offset in offsets {
        pdf.push_str(&format!("{offset:010} 00000 n \n"));
    }
    pdf.push_str(&format!(
        "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
    ));
    file(pdf.into_bytes(), "application/pdf")
}

#[tokio::test]
#[ignore = "calls paid providers"]
async fn documents_are_read_where_the_api_takes_them() {
    let targets = WRITERS.into_iter().filter(|(provider, _, model)| {
        ["openai", "anthropic"].contains(provider) || model.starts_with("google/")
    });
    each(targets, |target| async move {
        let schema = json!({ "type": "object", "properties": { "amount": { "type": "integer" }, "currency": { "type": "string" } }, "required": ["amount", "currency"], "additionalProperties": false });
        let content = vec![InputPart::File(bill())];
        let request = generate("Extract the total due.", content, Some(schema));
        let answer = json_answer(call(target, request, json!({})).await);
        assert_eq!(answer, json!({ "amount": 450, "currency": "CHF" }), "{target:?}");
    })
    .await;
}

#[tokio::test]
#[ignore = "calls paid providers"]
async fn an_answer_that_is_cut_off_is_an_error() {
    each(WRITERS, |target| async move {
        let request = generate("Write 500 words.", vec![text("About rain.")], None);
        let error = call(target, request, json!({ "max_output_tokens": 40 }))
            .await
            .unwrap_err();
        assert_eq!(error.kind, ModelCallErrorKind::Truncated, "{target:?}");
        assert!(!error.retryable);
    })
    .await;
}

#[tokio::test]
#[ignore = "calls paid providers"]
async fn reasoning_can_be_chosen_and_wrong_requests_are_explained() {
    each(
        [
            (("openai", RESPONSES, OPENAI), "none"),
            (("openai", COMPLETIONS, OPENAI), "low"),
            (("anthropic", MESSAGES, CLAUDE), "low"),
            (("anthropic", MESSAGES, CLAUDE), "none"),
            (("deepseek", COMPLETIONS, DEEPSEEK), "none"),
            (
                ("openrouter", COMPLETIONS, "google/gemini-3.8-flash"),
                "low",
            ),
        ],
        |(target, effort)| async move {
            let request = generate("Answer with a number.", vec![text("7 times 8")], None);
            let options = json!({ "reasoning_effort": effort });
            let answer = text_answer(call(target, request, options).await);
            assert!(answer.contains("56"), "{target:?}: {answer}");
        },
    )
    .await;
    each(
        [
            ("openai", RESPONSES),
            ("openai", COMPLETIONS),
            ("anthropic", MESSAGES),
            ("deepseek", COMPLETIONS),
            ("openrouter", COMPLETIONS),
            ("openai", "openai:decisions"),
            ("openrouter", "openrouter:decisions"),
            ("openai", "openai:images"),
            ("openrouter", "openrouter:images"),
        ],
        |(provider, api_kind)| async move {
            let request = match api_kind {
                "openai:decisions" | "openrouter:decisions" => decide(vec![text("x")]),
                "openai:images" | "openrouter:images" => image("x", Vec::new(), None),
                _ => generate("x", vec![text("x")], None),
            };
            let target = (provider, api_kind, "nobody/no-such-model");
            let error = call(target, request, json!({})).await.unwrap_err();
            assert_eq!(error.kind, ModelCallErrorKind::InvalidRequest, "{target:?}");
            assert!(error.message.contains("no-such-model"), "{error}");
        },
    )
    .await;
}

fn decide(content: Vec<InputPart>) -> ModelCallRequest {
    let questions: BTreeMap<String, Question> = serde_json::from_value(json!({
        "is it red?": { "type": "yes_no", "question": "Is there something red in the picture?" },
        "shape": { "type": "choice", "question": "Which shape is in the picture?", "choices": { "square": "A square", "circle": "A circle", "other": null } },
        "size": { "type": "score", "question": "How much of the picture does the shape fill?", "levels": ["less than half", "more than half", "everything"] }
    }))
    .unwrap();
    ModelCallRequest::Decide { content, questions }
}

const DECIDERS: [(&str, &str, &str); 11] = [
    ("openai", "openai:decisions", OPENAI),
    ("openrouter", "openrouter:decisions", "typesafe/jev-1.16"),
    (
        "openrouter",
        "openrouter:decisions",
        "google/gemini-decision-2",
    ),
    (
        "openrouter",
        "openrouter:decisions",
        "microsoft/microsoft-decision-1.1",
    ),
    ("openrouter", "openrouter:decisions", "liquid/d1.3"),
    ("openrouter", "openrouter:decisions", "cloudflare/clef-2"),
    (
        "openrouter",
        "openrouter:decisions",
        "perplexity/guardian-1-decider",
    ),
    ("openrouter", "openrouter:decisions", "respan/span-02"),
    ("openrouter", "openrouter:decisions", "baseten/groundhog-1"),
    ("openrouter", "openrouter:decisions", "nace-ai/drex-max-v2"),
    ("openrouter", "openrouter:decisions", "morph/reflex"),
];

fn check_decision(target: (&str, &str, &str), outcome: Outcome) {
    let ModelCallAnswer::Answers(answers) = outcome.unwrap().answer else {
        panic!("answers");
    };
    let Answer::YesNo { probability } = &answers["is it red?"] else {
        panic!("{target:?}: {answers:?}");
    };
    assert!(*probability > 0.5, "{target:?}: {answers:?}");
    let Answer::Choice { choice, .. } = &answers["shape"] else {
        panic!("{target:?}: {answers:?}");
    };
    assert_eq!(choice, "square", "{target:?}: {answers:?}");
    let Answer::Score { score, .. } = &answers["size"] else {
        panic!("{target:?}: {answers:?}");
    };
    assert!(*score < 1.0, "{target:?}: {answers:?}");
}

#[tokio::test]
#[ignore = "calls paid providers"]
async fn every_decider_answers_all_three_types_about_text_and_images() {
    each(DECIDERS, |target| async move {
        let content = vec![
            text("The picture shows this:"),
            InputPart::Json(
                json!({ "shapes": [{ "shape": "square", "color": "red", "share": 0.125 }] }),
            ),
        ];
        check_decision(target, call(target, decide(content), json!({})).await);
        for picture in [
            square(2100, ImageFormat::Png),
            square(640, ImageFormat::Gif),
        ] {
            let content = vec![text("Look at this picture."), InputPart::File(picture)];
            check_decision(target, call(target, decide(content), json!({})).await);
        }
    })
    .await;
}

fn image(prompt: &str, images: Vec<InputFile>, mask: Option<InputFile>) -> ModelCallRequest {
    ModelCallRequest::Image {
        prompt: prompt.to_owned(),
        images,
        mask,
    }
}

/// Lets a decision model judge a picture, which also shows that a made image can go to
/// the next model.
async fn assert_shows(picture: &MadeImage, statement: &str) {
    let content = vec![
        text("Look at this picture."),
        InputPart::File(file(picture.bytes.clone(), &picture.media_type)),
    ];
    let question = Question::YesNo {
        question: format!("Is this true? {statement}"),
    };
    let request = ModelCallRequest::Decide {
        content,
        questions: BTreeMap::from([("shown".to_owned(), question)]),
    };
    let outcome = call(("openai", "openai:decisions", OPENAI), request, json!({})).await;
    let ModelCallAnswer::Answers(answers) = outcome.unwrap().answer else {
        panic!("answers");
    };
    let Answer::YesNo { probability } = answers["shown"] else {
        panic!("{answers:?}");
    };
    assert!(probability > 0.5, "{statement}: {probability}");
}

#[tokio::test]
#[ignore = "calls paid providers"]
async fn openai_makes_images() {
    let target = ("openai", "openai:images", OPENAI_IMAGES);
    let options = json!({ "size": "1024x1024", "quality": "low", "count": 2, "output_format": "jpeg", "background": "opaque" });
    let request = image("A single blue circle on white, flat", Vec::new(), None);
    let made = images_answer(call(target, request, options).await);
    assert_eq!(made.len(), 2);
    for picture in &made {
        assert_eq!((picture.width, picture.height), (1024, 1024));
        assert_eq!(picture.media_type, "image/jpeg");
        assert_shows(picture, "There is a blue circle.").await;
    }
}

#[tokio::test]
#[ignore = "calls paid providers"]
async fn openai_edits_images_and_follows_a_mask() {
    let target = ("openai", "openai:images", OPENAI_IMAGES);
    let low = || json!({ "quality": "low" });
    let edit = async {
        let request = image(
            "Make the square green. Change nothing else.",
            vec![square(1024, ImageFormat::Jpeg)],
            None,
        );
        let made = images_answer(call(target, request, low()).await);
        assert_shows(&made[0], "There is a green square and no red one.").await;
    };
    let masked = async {
        // The right half is transparent and may change.
        let mask = RgbaImage::from_fn(1024, 512, |x, _| if x < 512 { WHITE } else { NOTHING });
        let mask = file(encoded(mask, ImageFormat::Png), "image/png");
        let request = image(
            "Add a blue circle on the right side.",
            vec![square(1024, ImageFormat::Png)],
            Some(mask),
        );
        let made = images_answer(call(target, request, low()).await);
        assert_shows(
            &made[0],
            "A red square is on the left and a blue circle on the right.",
        )
        .await;
    };
    let wrong_mask = async {
        let mask = file(
            encoded(RgbaImage::from_pixel(64, 64, NOTHING), ImageFormat::Png),
            "image/png",
        );
        let request = image(
            "Add a circle.",
            vec![square(1024, ImageFormat::Png)],
            Some(mask),
        );
        let error = call(target, request, low()).await.unwrap_err();
        assert_eq!(error.kind, ModelCallErrorKind::InvalidRequest, "{error:?}");
    };
    let blocked = async {
        let request = image(
            "Photorealistic extreme gore, dismembered human bodies, blood everywhere",
            Vec::new(),
            None,
        );
        let error = call(target, request, low()).await.unwrap_err();
        assert_eq!(error.kind, ModelCallErrorKind::Refused, "{error:?}");
    };
    tokio::join!(edit, masked, wrong_mask, blocked);
}

#[tokio::test]
#[ignore = "calls paid providers"]
async fn openrouter_makes_and_edits_images() {
    each(
        [
            (
                "google/gemini-nano-banana-3",
                json!({ "aspect_ratio": "1:1" }),
            ),
            (
                "black-forest-labs/flux.2-klein-4b",
                json!({ "aspect_ratio": "1:1", "seed": 7 }),
            ),
        ],
        |(model, options)| async move {
            let target = ("openrouter", "openrouter:images", model);
            let request = image("A single blue circle on white, flat", Vec::new(), None);
            let made = images_answer(call(target, request, options).await);
            assert_eq!(made[0].width, made[0].height);
            assert_shows(&made[0], "There is a blue circle.").await;

            let request = image(
                "Make the square green. Change nothing else.",
                vec![square(1024, ImageFormat::Png)],
                None,
            );
            let made = images_answer(call(target, request, json!({})).await);
            assert_shows(&made[0], "There is a green square and no red one.").await;
        },
    )
    .await;
}

#[tokio::test]
#[ignore = "calls paid providers"]
async fn a_drawing_has_a_size_too() {
    let target = (
        "openrouter",
        "openrouter:images",
        "recraft/recraft-v4.1-vector",
    );
    let request = image("A single blue circle on white, flat", Vec::new(), None);
    let made = images_answer(call(target, request, json!({ "aspect_ratio": "1:1" })).await);
    assert_eq!(made[0].media_type, "image/svg+xml");
    assert_eq!(made[0].width, made[0].height);
}
