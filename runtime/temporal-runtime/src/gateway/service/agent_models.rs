//! How an agent finds and reads the models of its universe: those that can run an agent, for
//! a configuration, and those that it can ask with `model_call`.
use super::*;
use harness::{ModelInputType, Selection};
use llm_runtime::calls::{ModelCallFacts, ModelRoute, operation_for};
use serde_json::{Value, json};
use tools::{
    model_call::{MAX_INPUT_IMAGES, ModelOperation, input_schema},
    universe::UniverseEntry,
};

use super::agent_tools::{AgentCaller, word};

/// The ID of a model for agents, in lists, calls and the `models` of a configuration.
pub(crate) fn model_id(route: &ModelRoute) -> String {
    format!("{}/{}/{}", route.provider_id, route.api_kind, route.model)
}

/// Reads an ID of [`model_id`]. The names of providers and models may have slashes as well, so
/// the first API kind that can be called separates them.
pub(crate) fn model_route(id: &str) -> Option<ModelRoute> {
    id.match_indices('/').find_map(|(at, _)| {
        let (api_kind, model) = id[at + 1..].split_once('/')?;
        operation_for(api_kind)?;
        (at > 0 && !model.is_empty()).then(|| ModelRoute {
            provider_id: id[..at].to_owned(),
            api_kind: api_kind.to_owned(),
            model: model.to_owned(),
        })
    })
}

fn route_of(model: &api::ModelView) -> ModelRoute {
    ModelRoute {
        provider_id: model.provider_id.clone(),
        api_kind: model.api_kind.clone(),
        model: model.model.clone(),
    }
}

fn read_params(route: &ModelRoute) -> api::ModelReadParams {
    api::ModelReadParams {
        provider_id: route.provider_id.clone(),
        api_kind: route.api_kind.clone(),
        model: route.model.clone(),
    }
}

pub(super) fn model_entry(model: api::ModelView) -> UniverseEntry {
    UniverseEntry {
        id: model_id(&route_of(&model)),
        details: model_details(&model),
        name: Some(model.display_name),
        description: None,
    }
}

/// What it reads and costs, to choose without reading each model.
fn model_details(model: &api::ModelView) -> Option<String> {
    let reads = model.input_types.as_ref().map(|types| {
        let types: Vec<_> = types.iter().map(word).collect();
        format!("reads {}", types.join(", "))
    });
    let price = |price: &Option<String>, what| {
        let price: f64 = price.as_ref()?.parse().ok()?;
        // Three digits are enough to compare.
        let digits = if price > 0.0 {
            (2 - price.log10().floor() as i32).clamp(0, 6)
        } else {
            0
        };
        let scale = 10_f64.powi(digits);
        Some(format!("${} {what}", (price * scale).round() / scale))
    };
    let prices = model.pricing.as_ref().and_then(|pricing| {
        let prices: Vec<_> = [price(&pricing.input, "in"), price(&pricing.output, "out")]
            .into_iter()
            .flatten()
            .collect();
        (!prices.is_empty()).then(|| format!("{} per million tokens", prices.join(", ")))
    });
    let details: Vec<_> = [reads, prices].into_iter().flatten().collect();
    (!details.is_empty()).then(|| details.join("; "))
}

impl GatewayAgentApi {
    /// The models that `allowed` has for `operation`. A list names each model on purpose, so
    /// it also shows those that are hidden elsewhere or that their provider doesn't list.
    pub(super) async fn callable_models(
        &self,
        allowed: &Selection,
        operation: ModelOperation,
    ) -> Result<Vec<UniverseEntry>, AgentApiError> {
        let Some(ids) = allowed.listed() else {
            let listed = self
                .list_models(api::ModelListParams {
                    operation: Some(match operation {
                        ModelOperation::Generate => api::ModelOperation::Generate,
                        ModelOperation::Decide => api::ModelOperation::Decide,
                        ModelOperation::Image => api::ModelOperation::Image,
                        ModelOperation::Transcribe => api::ModelOperation::Transcribe,
                    }),
                    selectable_only: true,
                })
                .await?;
            return Ok(listed.models.into_iter().map(model_entry).collect());
        };
        let mut entries = Vec::new();
        for id in ids {
            let Some(route) = model_route(id) else {
                continue;
            };
            if operation_for(&route.api_kind) != Some(operation) {
                continue;
            }
            entries.push(match self.read_model(read_params(&route)).await {
                Ok(read) => model_entry(read.model),
                Err(error) => UniverseEntry {
                    id: id.clone(),
                    name: None,
                    description: None,
                    details: Some(error.message),
                },
            });
        }
        Ok(entries)
    }

    pub(super) async fn read_model_for(
        &self,
        caller: &AgentCaller,
        id: &str,
    ) -> Result<Value, AgentApiError> {
        let callable = caller.models.contains(id);
        if !callable && !caller.may_configure() {
            return Err(AgentApiError::rejected(
                "that model is not on the list in your configuration (models)",
            ));
        }
        let route = model_route(id).ok_or_else(|| {
            AgentApiError::invalid_request(format!(
                "{id:?} is no ID of a model. Take one from universe_list"
            ))
        })?;
        let api::ModelReadResponse {
            model,
            options_schema,
        } = self.read_model(read_params(&route)).await?;
        let runs_agents =
            model.operation == api::ModelOperation::Generate && model.tools != Some(false);
        if !callable && !runs_agents {
            return Err(AgentApiError::rejected(
                "that model can't run an agent, and your configuration doesn't let you ask it (models)",
            ));
        }
        let mut value = json!({
            "name": model.display_name,
            "operation": model.operation,
            "capabilities": model.capabilities,
            "input_types": model.input_types,
            "released_at": model.released_at,
            "pricing": model.pricing,
        });
        if model.visibility == api::ModelVisibility::Hidden {
            value["not_recommended"] = json!(model.visibility_reason.unwrap_or_default());
        }
        if runs_agents && caller.may_configure() {
            // As it goes into a configuration.
            value["model"] = json!({
                "providerId": model.provider_id,
                "apiKind": model.api_kind,
                "model": model.model,
            });
        }
        if callable && let Some(operation) = operation_for(&route.api_kind) {
            let facts = self.model_discovery.call_facts(&route).await?;
            value["input"] = call_input_schema(operation, &route, &facts);
            value["options"] = options_schema;
            value["example"] = example(id, operation, &facts);
        }
        Ok(value)
    }
}

/// How many images OpenRouter says that the model takes.
fn image_range(facts: &ModelCallFacts) -> Option<(usize, usize)> {
    let range = facts.parameters.as_ref()?.get("input_references")?;
    let bound = |name| usize::try_from(range.get(name)?.as_u64()?).ok();
    Some((bound("min")?, bound("max")?.min(MAX_INPUT_IMAGES)))
}

/// The input of the operation without what this model can't take.
fn call_input_schema(
    operation: ModelOperation,
    route: &ModelRoute,
    facts: &ModelCallFacts,
) -> Value {
    let mut schema = input_schema(operation);
    if operation != ModelOperation::Image {
        return schema;
    }
    let blind = facts
        .input_types
        .as_ref()
        .is_some_and(|types| !types.contains(&ModelInputType::Image));
    let range = image_range(facts);
    let Some(fields) = schema["properties"].as_object_mut() else {
        return schema;
    };
    if blind || range.is_some_and(|(_, max)| max == 0) {
        fields.remove("images");
        fields.remove("mask");
        return schema;
    }
    if route.api_kind == "openrouter:images" {
        fields.remove("mask");
    }
    if let Some((min, max)) = range {
        fields["images"]["maxItems"] = json!(max);
        if min > 0 {
            fields["images"]["minItems"] = json!(min);
            schema["required"] = json!(["prompt", "images"]);
        }
    }
    schema
}

/// Arguments of `model_call` that this model takes.
fn example(id: &str, operation: ModelOperation, facts: &ModelCallFacts) -> Value {
    let input = match operation {
        ModelOperation::Generate => json!({
            "instructions": "Extract the total.",
            "content": "Invoice 7: 450 CHF, due on 1 March",
            "schema": {
                "type": "object",
                "properties": { "amount": { "type": "number" }, "currency": { "type": "string" } },
                "required": ["amount", "currency"],
                "additionalProperties": false,
            },
        }),
        ModelOperation::Decide => json!({
            "content": "The export is still running.",
            "questions": {
                "next": {
                    "type": "choice",
                    "question": "What should happen next?",
                    "choices": { "wait": "It isn't finished", "open": "It is finished", "unclear": null },
                },
            },
        }),
        ModelOperation::Image => {
            let mut input = json!({ "prompt": "A lighthouse at dusk, flat illustration" });
            if let Some((min @ 1.., _)) = image_range(facts) {
                input["prompt"] = json!("Make it dusk");
                input["images"] = (0..min)
                    .map(|index| json!({ "ref": format!("ref:{index:016x}") }))
                    .collect();
            }
            input
        }
        ModelOperation::Transcribe => {
            json!({ "audio": { "ref": "ref:0123456789abcdef" }, "language": "en" })
        }
    };
    json!({ "model": id, "operation": operation, "input": input })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tools::model_call::{ModelCallArgs, ModelCallInput, check_against};

    fn route(provider_id: &str, api_kind: &str, model: &str) -> ModelRoute {
        ModelRoute {
            provider_id: provider_id.to_owned(),
            api_kind: api_kind.to_owned(),
            model: model.to_owned(),
        }
    }

    #[test]
    fn an_id_names_one_route_also_with_slashes() {
        for route in [
            route("openai", "openai:responses", "gpt-6-luna"),
            route("openrouter", "openrouter:decisions", "typesafe/jev-1.16"),
            route("lab/eu", "openai:completions", "a/openai:images/b"),
        ] {
            assert_eq!(model_route(&model_id(&route)), Some(route));
        }
        for id in [
            "",
            "gpt-6-luna",
            "openai/gpt-6-luna",
            "openai/openai:embeddings/x",
            "openai/openai:responses/",
            "/openai:responses/x",
        ] {
            assert_eq!(model_route(id), None, "{id}");
        }
    }

    #[test]
    fn the_input_and_the_example_are_what_the_model_takes() {
        let images = |min: u64, max: u64| ModelCallFacts {
            input_types: Some(vec![ModelInputType::Text, ModelInputType::Image]),
            parameters: Some(
                json!({ "input_references": { "type": "range", "min": min, "max": max } }),
            ),
            ..Default::default()
        };
        let blind = ModelCallFacts {
            input_types: Some(vec![ModelInputType::Text]),
            ..Default::default()
        };
        let unknown = ModelCallFacts::default();
        for (api_kind, facts, fields) in [
            (
                "openai:responses",
                &unknown,
                vec!["content", "instructions", "schema"],
            ),
            ("openai:decisions", &unknown, vec!["content", "questions"]),
            ("openai:images", &unknown, vec!["images", "mask", "prompt"]),
            ("openrouter:images", &unknown, vec!["images", "prompt"]),
            ("openrouter:images", &images(1, 3), vec!["images", "prompt"]),
            ("openrouter:images", &images(0, 0), vec!["prompt"]),
            ("openrouter:images", &blind, vec!["prompt"]),
            (
                "openai:audio-transcriptions",
                &unknown,
                vec!["audio", "language", "prompt"],
            ),
        ] {
            let route = route("lab", api_kind, "x/y");
            let operation = operation_for(api_kind).unwrap();
            let schema = call_input_schema(operation, &route, facts);
            let mut found: Vec<_> = schema["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            found.sort();
            assert_eq!(found, fields, "{api_kind}");

            let id = model_id(&route);
            let example: ModelCallArgs =
                serde_json::from_value(example(&id, operation, facts)).unwrap();
            assert_eq!((example.model, example.operation), (id, operation));
            check_against("input", &schema, &example.input).unwrap();
            ModelCallInput::parse(operation, &example.input).unwrap();
        }
        let required = call_input_schema(
            ModelOperation::Image,
            &route("lab", "openrouter:images", "edit"),
            &images(1, 40),
        );
        assert_eq!(required["required"], json!(["prompt", "images"]));
        assert_eq!(required["properties"]["images"]["maxItems"], json!(16));
    }

    #[test]
    fn details_say_what_a_model_reads_and_costs() {
        let mut view: api::ModelView = serde_json::from_value(json!({
            "providerId": "openrouter",
            "apiKind": "openrouter:decisions",
            "operation": "decide",
            "model": "lab/decider",
            "displayName": "Decider",
            "capabilities": {},
            "source": "provider",
            "fetchedAtMs": 1,
        }))
        .unwrap();
        assert_eq!(model_details(&view), None);
        view.input_types = Some(vec![api::ModelInputType::Text, api::ModelInputType::Image]);
        view.pricing = Some(api::ModelPricing {
            input: Some("0.0211234".to_owned()),
            output: Some("31.1377245508982".to_owned()),
            ..Default::default()
        });
        assert_eq!(
            model_details(&view).as_deref(),
            Some("reads text, image; $0.0211 in, $31.1 out per million tokens")
        );
    }
}
