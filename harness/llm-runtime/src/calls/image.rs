//! Images from a prompt, and edits of images.

use std::io::Cursor;

use base64::Engine as _;
use harness::ModelInputType;
use image::{ImageFormat, ImageReader};
use llm_clients::{openai::images as oai, openrouter::images as router};
use serde_json::{Map, Value, json};
use tools::model_call::ModelCallErrorKind;

use super::{
    Call, InputFile, MadeImage, ModelCallAnswer, ModelCallError, ModelCallFacts, ModelCallReply,
    ModelRoute,
    parts::{base64, data_url, essence, picture_type},
};

/// Our option and what OpenRouter calls it, with what it means.
const ROUTER_OPTIONS: [(&str, &str, &str); 8] = [
    ("aspect_ratio", "aspect_ratio", "Such as 16:9."),
    ("resolution", "resolution", "Such as 2K."),
    (
        "size",
        "size",
        "Such as 1536x1024, instead of aspect_ratio and resolution.",
    ),
    ("quality", "quality", "Higher takes longer and costs more."),
    ("count", "n", "How many images to make."),
    ("background", "background", "transparent needs png or webp."),
    ("output_format", "output_format", "File type of the images."),
    (
        "seed",
        "seed",
        "The same number gives a similar image again.",
    ),
];

pub(super) fn options(route: &ModelRoute, facts: &ModelCallFacts) -> Map<String, Value> {
    if route.api_kind == router::API_KIND {
        return router_options(facts.parameters.as_ref());
    }
    let options = json!({
        "size": {
            "type": "string",
            "pattern": "^(auto|[1-9][0-9]{1,3}x[1-9][0-9]{1,3})$",
            "description": "Width x height, such as 1536x1024. Both divisible by 16, and at least 655,360 pixels in all, which is 1024x640. Or auto."
        },
        "quality": {
            "type": "string",
            "enum": ["auto", "low", "medium", "high", "xhigh", "max"],
            "description": "Higher takes longer and costs more: seconds for low, minutes for max. Older models end at high."
        },
        "count": { "type": "integer", "minimum": 1, "maximum": 10, "description": "How many images to make." },
        "background": {
            "type": "string",
            "enum": ["auto", "opaque", "transparent"],
            "description": "transparent needs png or webp."
        },
        "output_format": {
            "type": "string",
            "enum": ["png", "jpeg", "webp"],
            "description": "File type of the images. png if left out."
        }
    });
    match options {
        Value::Object(options) => options,
        _ => Map::new(),
    }
}

/// The options that OpenRouter lists for the model, or every one if it lists none.
fn router_options(parameters: Option<&Value>) -> Map<String, Value> {
    ROUTER_OPTIONS
        .iter()
        .filter_map(|(option, parameter, description)| {
            let listed = match parameters {
                Some(parameters) => parameters.get(parameter)?,
                None => &Value::Null,
            };
            let mut schema = match *option {
                "count" => json!({
                    "type": "integer",
                    "minimum": listed["min"].as_u64().unwrap_or(1),
                    "maximum": listed["max"].as_u64().unwrap_or(10)
                }),
                "seed" => json!({ "type": "integer", "minimum": 0 }),
                _ => json!({ "type": "string" }),
            };
            if listed["values"].is_array() {
                schema["enum"] = listed["values"].clone();
            }
            schema["description"] = json!(description);
            Some(((*option).to_owned(), schema))
        })
        .collect()
}

pub(super) async fn call(
    call: Call<'_>,
    prompt: String,
    images: Vec<InputFile>,
    mask: Option<InputFile>,
) -> Result<ModelCallReply, ModelCallError> {
    let is_router = call.route.api_kind == router::API_KIND;
    check_count(call, images.len())?;
    if is_router && mask.is_some() {
        return Err(ModelCallError::invalid_request(format!(
            "input.mask: {} takes no mask. Say in the prompt what to change",
            call.route.model
        )));
    }
    let types = images
        .iter()
        .enumerate()
        .map(|(index, file)| known_type(&format!("input.images[{index}]"), file))
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(mask) = &mask
        && known_type("input.mask", mask)? != "image/png"
    {
        return Err(ModelCallError::invalid_request(
            "input.mask must be a PNG. Its transparent parts are what may change",
        ));
    }
    let images = images.into_iter().zip(types);
    let provider = call.provider().await?;
    let sent = if is_router {
        let request = router::ImageRequest {
            model: call.route.model.clone(),
            prompt,
            n: call.number_option("count"),
            aspect_ratio: call.text_option("aspect_ratio"),
            resolution: call.text_option("resolution"),
            size: call.text_option("size"),
            quality: call.text_option("quality"),
            background: call.text_option("background"),
            output_format: call.text_option("output_format"),
            seed: call.number_option("seed").map(|seed| seed as i64),
            input_references: images
                .map(|(file, media_type)| {
                    let url = data_url(media_type, &base64(&file.bytes));
                    json!({ "type": "image_url", "image_url": { "url": url } })
                })
                .collect(),
        };
        call.caller
            .openrouter_images
            .create(&request, provider.auth(), provider.endpoint())
            .await
            .map(|made| {
                let data = made.data.into_iter().filter_map(|image| image.b64_json);
                (data.collect::<Vec<_>>(), made.usage)
            })
    } else {
        let request = oai::ImageRequest {
            model: call.route.model.clone(),
            prompt,
            n: call.number_option("count"),
            size: call.text_option("size"),
            quality: call.text_option("quality"),
            background: call.text_option("background"),
            output_format: call.text_option("output_format"),
        };
        let client = &call.caller.openai_images;
        let files = images
            .map(|(file, media_type)| image_file(file, media_type))
            .collect::<Vec<_>>();
        let made = if files.is_empty() {
            client
                .generate(&request, provider.auth(), provider.endpoint())
                .await
        } else {
            let mask = mask.map(|mask| image_file(mask, "image/png"));
            client
                .edit(request, files, mask, provider.auth(), provider.endpoint())
                .await
        };
        made.map(|made| {
            let data = made.data.into_iter().filter_map(|image| image.b64_json);
            (data.collect::<Vec<_>>(), made.usage)
        })
    };
    let (data, usage) = sent.map_err(|error| call.failed(&provider, error))?;
    if data.is_empty() {
        return Err(ModelCallError::new(
            ModelCallErrorKind::InvalidOutput,
            format!("{} made no image", call.route.model),
        ));
    }
    // One that can't be read is no reason to lose the others.
    let images: Vec<_> = data.iter().filter_map(|image| made_image(image)).collect();
    if images.is_empty() {
        return Err(ModelCallError::invalid_output(format!(
            "{} made an image that can't be read",
            call.route.model
        )));
    }
    Ok(ModelCallReply {
        answer: ModelCallAnswer::Images(images),
        usage,
    })
}

/// How many images the model takes, as far as that is known. OpenRouter lists it.
fn check_count(call: Call<'_>, count: usize) -> Result<(), ModelCallError> {
    let sees = match &call.facts.input_types {
        Some(types) => types.contains(&ModelInputType::Image),
        None => true,
    };
    let (least, most) = match call.facts.parameters.as_ref() {
        _ if !sees => (0, 0),
        None => (0, u64::MAX),
        Some(parameters) => match &parameters["input_references"] {
            Value::Null => (0, 0),
            listed => (
                listed["min"].as_u64().unwrap_or(0),
                listed["max"].as_u64().unwrap_or(u64::MAX),
            ),
        },
    };
    if (least..=most).contains(&(count as u64)) {
        return Ok(());
    }
    let model = &call.route.model;
    Err(ModelCallError::invalid_request(match (least, most) {
        (_, 0) => format!("input.images: {model} takes no images, only a prompt"),
        (0, most) => format!("input.images: {model} takes at most {most} images"),
        (least, most) => format!("input.images: {model} needs {least} to {most} images"),
    }))
}

/// The type of the bytes. Images keep their size: shrinking one loses what somebody wants
/// to keep, and a mask has to match its image.
fn known_type(field: &str, file: &InputFile) -> Result<&'static str, ModelCallError> {
    picture_type(file).ok_or_else(|| {
        ModelCallError::invalid_request(format!(
            "{field} is {}. It must be a PNG, JPEG or WebP image",
            essence(&file.media_type)
        ))
    })
}

fn image_file(file: InputFile, media_type: &str) -> oai::ImageFile {
    let extension = media_type.trim_start_matches("image/");
    oai::ImageFile {
        bytes: file.bytes,
        filename: format!("image.{extension}"),
        mime: media_type.to_owned(),
    }
}

fn made_image(data: &str) -> Option<MadeImage> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    let (media_type, (width, height)) = match image::guess_format(&bytes) {
        Ok(
            format @ (ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif),
        ) => (
            format.to_mime_type(),
            ImageReader::with_format(Cursor::new(&bytes), format)
                .into_dimensions()
                .ok()?,
        ),
        _ => (
            "image/svg+xml",
            svg_size(std::str::from_utf8(&bytes).ok()?)?,
        ),
    };
    Some(MadeImage {
        media_type: media_type.to_owned(),
        width,
        height,
        bytes,
    })
}

/// The size that a drawing gives itself, or that of its view box.
fn svg_size(text: &str) -> Option<(u32, u32)> {
    let tag = text.split_once("<svg")?.1.split_once('>')?.0;
    let attribute = |name: &str| {
        let value = tag.split_once(&format!(" {name}=\""))?.1;
        Some(value.split_once('"')?.0)
    };
    let pixels = |text: &str| {
        let size = text.trim().trim_end_matches("px").parse::<f64>().ok()?;
        (size >= 1.0).then_some(size.round() as u32)
    };
    let given = || Some((pixels(attribute("width")?)?, pixels(attribute("height")?)?));
    let view_box = || {
        let mut sizes = attribute("viewBox")?
            .split([' ', ','])
            .filter(|part| !part.is_empty())
            .skip(2);
        Some((pixels(sizes.next()?)?, pixels(sizes.next()?)?))
    };
    given().or_else(view_box)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drawing_has_its_own_size_or_that_of_its_view_box() {
        for (svg, size) in [
            (
                "<?xml version=\"1.0\"?>\n<svg xmlns=\"x\" width=\"40px\" height=\"20\" viewBox=\"0 0 4 2\"><g/></svg>",
                Some((40, 20)),
            ),
            (
                "<svg width=\"100%\" height=\"100%\" viewBox=\"0 0 2048.4 1024\">",
                Some((2048, 1024)),
            ),
            ("<svg>", None),
            ("<html>", None),
        ] {
            assert_eq!(svg_size(svg), size, "{svg}");
        }
    }
}
