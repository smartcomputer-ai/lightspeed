//! Bounded questions about the same content, in the words of each decision API.

use std::collections::{BTreeMap, btree_map::Entry};

use llm_clients::{openai::decisions as oai, openrouter::decisions as router};
use serde_json::{Value, json};
use tools::model_call::{Answer, Question};

use super::{Call, InputPart, ModelCallAnswer, ModelCallError, ModelCallReply, parts::Part};
use crate::media::{ImageRules, MediaInputs};

/// Longest side of an image that every model behind OpenRouter takes. Jev refuses more.
const MAX_ROUTER_IMAGE_SIDE: u32 = 1568;

pub(super) async fn call(
    call: Call<'_>,
    content: Vec<InputPart>,
    questions: BTreeMap<String, Question>,
) -> Result<ModelCallReply, ModelCallError> {
    let takes = call.media_inputs(MediaInputs::IMAGES);
    let takes = MediaInputs {
        pdfs: false,
        ..takes
    };
    // Most decision models read only PNG and JPEG.
    let mut images = ImageRules {
        png_or_jpeg: true,
        ..ImageRules::USUAL
    };
    if call.route.api_kind == router::API_KIND {
        images.max_side = MAX_ROUTER_IMAGE_SIDE;
    }
    let mut items = Vec::new();
    for (index, part) in content.into_iter().enumerate() {
        items.push(match part {
            // OpenAI takes an object or a list as it is.
            InputPart::Json(value) if value.is_object() || value.is_array() => Item::Json(value),
            part => match call.part(index, part, takes, images).await? {
                Part::Image(image) => Item::Image(image.data_url()),
                Part::Text(text) => Item::Text(text),
                Part::Pdf { .. } => unreachable!("PDFs are not taken"),
            },
        });
    }
    let (answers, usage) = if call.route.api_kind == oai::API_KIND {
        openai(call, items, &questions).await?
    } else {
        openrouter(call, items, &questions).await?
    };
    Ok(ModelCallReply {
        answer: ModelCallAnswer::Answers(answers),
        usage,
    })
}

enum Item {
    Text(String),
    Json(Value),
    Image(String),
}

type Decided = (BTreeMap<String, Answer>, Option<Value>);

async fn openai(
    call: Call<'_>,
    items: Vec<Item>,
    questions: &BTreeMap<String, Question>,
) -> Result<Decided, ModelCallError> {
    let content = items
        .into_iter()
        .map(|item| match item {
            Item::Text(text) => oai::InputContent::InputText { text },
            Item::Json(data) => oai::InputContent::InputJson { data },
            Item::Image(image_url) => oai::InputContent::InputImage { image_url },
        })
        .collect();
    let request = oai::CreateDecisionRequest {
        model: call.route.model.clone(),
        input: vec![oai::InputMessage {
            role: "user".to_owned(),
            content,
        }],
        questions: questions
            .iter()
            .map(|(name, question)| openai_question(name.clone(), question))
            .collect(),
    };
    let provider = call.provider().await?;
    let client = &call.caller.openai_decisions;
    let decision = client
        .create(&request, provider.auth(), provider.endpoint())
        .await
        .map_err(|error| call.failed(&provider, error))?
        .parsed;
    let mut given = BTreeMap::new();
    for answer in decision.answers {
        let (name, answer) = match answer {
            oai::Answer::Predicate { name, probability } => (name, Given::YesNo(probability)),
            oai::Answer::Choice {
                name,
                choice,
                probabilities,
            } => {
                let probabilities = probabilities.map(|list| {
                    list.into_iter()
                        .map(|one| (one.value, one.probability))
                        .collect()
                });
                (name, Given::Choice(choice, probabilities))
            }
            oai::Answer::Score {
                name,
                score,
                probabilities,
            } => {
                let probabilities = probabilities.map(|list| {
                    list.into_iter()
                        .map(|one| (one.value.to_string(), one.probability))
                        .collect()
                });
                (name, Given::Score(score, probabilities))
            }
            oai::Answer::Refusal { name } => (name, Given::Refused),
            oai::Answer::Unknown => continue,
        };
        if let Some(name) = name {
            given.insert(name, answer);
        }
    }
    Ok((fitting(questions, given)?, decision.usage))
}

fn openai_question(name: String, question: &Question) -> oai::Question {
    let instructions = question.text().to_owned();
    match question {
        Question::YesNo { .. } => oai::Question::Predicate { name, instructions },
        Question::Choice { choices, .. } => oai::Question::Choice {
            name,
            instructions,
            choices: choices
                .iter()
                .map(|(value, description)| oai::Choice {
                    value: value.clone(),
                    description: description.clone(),
                })
                .collect(),
        },
        Question::Score { levels, .. } => oai::Question::Score {
            name,
            instructions,
            levels: levels
                .iter()
                .map(|label| oai::Level {
                    label: label.clone(),
                    description: None,
                })
                .collect(),
        },
    }
}

async fn openrouter(
    call: Call<'_>,
    items: Vec<Item>,
    questions: &BTreeMap<String, Question>,
) -> Result<Decided, ModelCallError> {
    // Some of the providers behind OpenRouter refuse other names, so all questions are
    // numbered then.
    let plain = questions.keys().all(|name| {
        name.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    });
    let keys: BTreeMap<String, &String> = questions
        .keys()
        .enumerate()
        .map(|(index, name)| {
            let key = if plain {
                name.clone()
            } else {
                format!("question_{}", index + 1)
            };
            (key, name)
        })
        .collect();
    let request = router::CreateDecisionRequest {
        model: call.route.model.clone(),
        state: items
            .into_iter()
            .map(|item| match item {
                Item::Text(text) => json!(text),
                // As an object, it could pose as an image for the provider to fetch.
                Item::Json(value) => json!(value.to_string()),
                Item::Image(url) => router::image_part(url),
            })
            .collect(),
        questions: keys
            .iter()
            .map(|(key, name)| (key.clone(), openrouter_question(&questions[*name])))
            .collect(),
    };
    let provider = call.provider().await?;
    let client = &call.caller.openrouter_decisions;
    let decision = client
        .create(&request, provider.auth(), provider.endpoint())
        .await
        .map_err(|error| call.failed(&provider, error))?
        .parsed;
    let given = decision
        .answers
        .into_iter()
        .filter_map(|(key, answer)| {
            let answer = match answer {
                router::Answer::Noul { noul } => Given::YesNo(noul),
                router::Answer::Choice {
                    choice,
                    probabilities,
                } => Given::Choice(choice, probabilities),
                router::Answer::Score {
                    score,
                    probabilities,
                } => Given::Score(score, probabilities),
                router::Answer::Refusal => Given::Refused,
                router::Answer::Unknown => return None,
            };
            Some(((*keys.get(&key)?).clone(), answer))
        })
        .collect();
    Ok((fitting(questions, given)?, decision.usage))
}

fn openrouter_question(question: &Question) -> router::Question {
    let instructions = question.text().to_owned();
    match question {
        Question::YesNo { .. } => router::Question::Noul { instructions },
        Question::Choice { choices, .. } => router::Question::Choice {
            instructions,
            // Some models refuse a choice without a description. Its name says as much.
            criteria: choices
                .iter()
                .map(|(name, description)| {
                    let description = description.as_ref().unwrap_or(name);
                    (name.clone(), Some(description.clone()))
                })
                .collect(),
        },
        Question::Score { levels, .. } => router::Question::Score {
            instructions,
            criteria: levels.clone(),
        },
    }
}

/// An answer before it is held against its question. Levels are named by their position.
enum Given {
    YesNo(f64),
    Choice(String, Option<BTreeMap<String, f64>>),
    Score(f64, Option<BTreeMap<String, f64>>),
    Refused,
}

/// Every question with its answer, or an error that names the first one that has none.
fn fitting(
    questions: &BTreeMap<String, Question>,
    mut given: BTreeMap<String, Given>,
) -> Result<BTreeMap<String, Answer>, ModelCallError> {
    questions
        .iter()
        .map(|(name, question)| {
            let Entry::Occupied(answer) = given.entry(name.clone()) else {
                return Err(ModelCallError::invalid_output(format!(
                    "the model gave no answer to {name}"
                )));
            };
            let answer = fit(question, answer.remove()).ok_or_else(|| {
                ModelCallError::invalid_output(format!(
                    "the answer to {name} doesn't fit its question"
                ))
            })?;
            Ok((name.clone(), answer))
        })
        .collect()
}

fn fit(question: &Question, given: Given) -> Option<Answer> {
    let is_probability = |value: &f64| (0.0..=1.0).contains(value);
    match (question, given) {
        (_, Given::Refused) => Some(Answer::REFUSED),
        (Question::YesNo { .. }, Given::YesNo(probability)) => {
            is_probability(&probability).then_some(Answer::YesNo { probability })
        }
        (Question::Choice { choices, .. }, Given::Choice(choice, probabilities)) => {
            let fits = choices.contains_key(&choice)
                && probabilities.iter().flatten().all(|(name, probability)| {
                    choices.contains_key(name) && is_probability(probability)
                });
            fits.then_some(Answer::Choice {
                choice,
                probabilities: probabilities.filter(|known| known.len() == choices.len()),
            })
        }
        (Question::Score { levels, .. }, Given::Score(score, probabilities)) => {
            let highest = levels.len() as f64 - 1.0;
            let probabilities = match probabilities {
                Some(known) if known.len() == levels.len() => Some(
                    (0..levels.len())
                        .map(|level| known.get(&level.to_string()).copied())
                        .map(|probability| probability.filter(is_probability))
                        .collect::<Option<Vec<_>>>()?,
                ),
                _ => None,
            };
            (0.0..=highest).contains(&score).then_some(Answer::Score {
                score,
                probabilities,
            })
        }
        _ => None,
    }
}
