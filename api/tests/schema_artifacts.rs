//! Asserts the committed `api/contract/` artifacts match the current wire types.
//!
//! When these fail, regenerate with `cargo run -p api --bin export-schema`
//! and commit the result alongside the type change.

use std::{fs, path::PathBuf};

use api::{
    EventCursor, InputItem, RunFailureKindView, RunFailureView, RunStartParams, RunStartResponse,
    RunStartSource, RunStatus, RunSummarySourceView, RunSummaryView, RunView, RunViewSource,
    SessionEventsReadParams,
};
use serde_json::{Value, json};

fn schemas_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("contract")
}

#[test]
fn session_deletion_defaults_to_permanent_and_accepts_explicit_soft_deletion() {
    let bundle = api::export_schemas().schema_bundle;
    for soft_delete in [None, Some(false), Some(true)] {
        let mut request = json!({"sessionId": "closed-session"});
        if let Some(value) = soft_delete {
            request["softDelete"] = json!(value);
        }
        assert_validates(&bundle, "SessionDeleteParams", &request);
        let params: api::SessionDeleteParams = serde_json::from_value(request).unwrap();
        assert_eq!(params.soft_delete, soft_delete.unwrap_or(false));
        let serialized = serde_json::to_value(params).unwrap();
        if soft_delete == Some(true) {
            assert_eq!(serialized["softDelete"], true);
        } else {
            assert!(serialized.get("softDelete").is_none());
        }
    }
}

fn committed(name: &str) -> Value {
    let path = schemas_dir().join(name);
    let text = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "missing committed artifact {}: {error}; run `cargo run -p api --bin export-schema`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("committed artifact parses as JSON")
}

fn committed_text(name: &str) -> String {
    let path = schemas_dir().join(name);
    fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "missing committed artifact {}: {error}; run `cargo run -p api --bin export-schema`",
            path.display()
        )
    })
}

#[test]
fn model_default_updates_accept_explicit_null_in_the_public_contract() {
    let bundle = api::export_schemas().schema_bundle;
    for model in [
        Value::Null,
        json!({"providerId":"private", "apiKind":"openai:completions", "model":"custom"}),
    ] {
        let request = json!({"slot":"agentRun", "model":model, "expectedRevision":0});
        assert_validates(&bundle, "ModelDefaultsPutParams", &request);
        serde_json::from_value::<api::ModelDefaultsPutParams>(request).unwrap();
    }
    let required = &bundle["definitions"]["ModelDefaultsPutParams"]["required"];
    assert!(required.as_array().unwrap().contains(&json!("model")));
}

fn assert_validates(bundle: &Value, definition: &str, instance: &Value) {
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "$ref": format!("#/definitions/{definition}"),
        "definitions": bundle["definitions"].clone(),
    });
    let validator = jsonschema::validator_for(&schema).expect("schema compiles");
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|error| format!("{} at {}", error, error.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "instance does not validate against {definition}: {errors:?}\n{instance:#}"
    );
}

#[test]
fn serialized_fixtures_validate_against_exported_schemas() {
    let bundle = api::export_schemas().schema_bundle;

    let params = RunStartParams {
        notify_on_terminal: None,
        session_id: "session_1".to_owned(),
        source: RunStartSource::Input {
            items: vec![InputItem::Text {
                provenance_ref: None,
                origin: None,
                text: "hello".to_owned(),
            }],
        },
        submission_id: Some("retry_1".to_owned()),
        config: None,
    };
    let value = serde_json::to_value(&params).expect("serialize");
    assert_validates(&bundle, "RunStartParams", &value);

    let run = RunView {
        output: None,
        output_text: None,
        id: "run_1".to_owned(),
        status: RunStatus::Completed,
        started_at_ms: Some(10),
        finished_at_ms: Some(20),
        source: RunViewSource::Input {
            items: vec![InputItem::Text {
                provenance_ref: None,
                origin: None,
                text: "hello".to_owned(),
            }],
        },
        entries: Vec::new(),
        tool_batches: Vec::new(),
        usage: None,
        pending_interactions: Vec::new(),
        failure: None,
        earlier_events_omitted: false,
        model_facts: None,
    };
    let summary = RunSummaryView {
        id: "run_1".to_owned(),
        status: RunStatus::Completed,
        accepted_at_ms: 5,
        started_at_ms: Some(10),
        finished_at_ms: Some(20),
        source: RunSummarySourceView::Input {
            blob_ref: None,
            preview: Some("hello".to_owned()),
            preview_truncated: false,
        },
        usage: None,
        pending_interactions: Vec::new(),
        failure: Some(RunFailureView {
            kind: RunFailureKindView::RequestRejected,
            message: "the provider refused".to_owned(),
            message_truncated: true,
            entry_ids: vec!["item_12".to_owned(), "item_15".to_owned()],
        }),
    };
    let value = serde_json::to_value(RunStartResponse { run: summary }).expect("serialize");
    assert_validates(&bundle, "RunStartResponse", &value);
    assert_eq!(
        value["run"]["failure"]["entryIds"],
        json!(["item_12", "item_15"])
    );
    assert_validates(&bundle, "RunView", &serde_json::to_value(&run).unwrap());

    let params = SessionEventsReadParams {
        direction: Default::default(),
        before: None,
        session_id: "session_1".to_owned(),
        after: Some(EventCursor { seq: 42 }),
        limit: Some(100),
        wait_ms: Some(10_000),
    };
    let value = serde_json::to_value(&params).expect("serialize");
    assert_validates(&bundle, "SessionEventsReadParams", &value);
    assert!(
        value.get("direction").is_none(),
        "forward wire shape stays compatible"
    );
    assert!(value.get("before").is_none());
    let old_client: SessionEventsReadParams =
        serde_json::from_value(value).expect("old forward client");
    assert!(old_client.direction.is_forward());
    let backward = SessionEventsReadParams {
        session_id: "session_1".to_owned(),
        direction: api::SessionEventDirection::Backward,
        before: Some(EventCursor { seq: 42 }),
        after: None,
        limit: Some(100),
        wait_ms: None,
    };
    let value = serde_json::to_value(&backward).expect("backward request");
    assert_validates(&bundle, "SessionEventsReadParams", &value);
    assert_eq!(value["direction"], "backward");
}

/// A failure about no entry in particular keeps the shape it had before
/// failures named entries, and a reader of that shape sees none named.
#[test]
fn a_run_failure_that_names_no_entries_omits_them_on_the_wire() {
    let bundle = api::export_schemas().schema_bundle;
    let earlier = json!({ "kind": "requestRejected", "message": "the provider refused" });
    assert_validates(&bundle, "RunFailureView", &earlier);
    let failure: RunFailureView = serde_json::from_value(earlier.clone()).expect("earlier shape");
    assert!(failure.entry_ids.is_empty());
    assert_eq!(serde_json::to_value(&failure).expect("serialize"), earlier);

    for event in [
        json!({
            "type": "runFailed",
            "runId": "run_1",
            "kind": "requestRejected",
            "message": "the provider refused",
        }),
        json!({
            "type": "runFailed",
            "runId": "run_1",
            "kind": "requestRejected",
            "message": "the provider refused",
            "entryIds": ["item_12"],
        }),
    ] {
        assert_validates(&bundle, "SessionEventKindView", &event);
        let kind: api::SessionEventKindView =
            serde_json::from_value(event.clone()).expect("event decodes");
        assert_eq!(serde_json::to_value(&kind).expect("serialize"), event);
    }
}

/// The API has one casing rule, so a closed value never holds an underscore.
#[test]
fn closed_values_in_the_public_schema_are_camel_case() {
    fn walk(value: &Value, path: &str, found: &mut Vec<String>) {
        match value {
            Value::Object(fields) => {
                for (key, field) in fields {
                    if key == "enum" || key == "const" {
                        let values = match field {
                            Value::Array(values) => values.as_slice(),
                            single => std::slice::from_ref(single),
                        };
                        found.extend(
                            values
                                .iter()
                                .filter_map(Value::as_str)
                                .filter(|text| text.contains('_'))
                                .map(|text| format!("{path}: {text}")),
                        );
                    }
                    walk(field, &format!("{path}/{key}"), found);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, path, found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(&api::export_schemas().schema_bundle, "", &mut found);
    assert!(found.is_empty(), "snake_case closed values: {found:#?}");

    let server = api::ResourceRef::McpServer("crm".to_owned());
    assert_eq!(server.kind(), "mcpServer");
    assert_eq!(
        serde_json::to_value(&server).unwrap(),
        json!({ "kind": server.kind(), "id": "crm" })
    );
}

#[test]
fn committed_schema_artifacts_are_current() {
    let exported = api::export_schemas();
    let artifacts = [
        ("api.schema.json", &exported.schema_bundle),
        ("http.json", &exported.http),
        ("openapi.json", &exported.openapi),
    ];
    for (name, current) in artifacts {
        assert_eq!(
            &committed(name),
            current,
            "api/contract/{name} is stale; run `cargo run -p api --bin export-schema` and commit the result"
        );
    }
    assert_eq!(
        committed_text("api-reference.md"),
        exported.api_reference,
        "api/contract/api-reference.md is stale; run `cargo run -p api --bin export-schema` and commit the result"
    );
}

#[test]
fn compaction_schema_exposes_editor_field_names() {
    let bundle = committed("api.schema.json");
    let policy = &bundle["definitions"]["CompactionPolicy"];
    let variants = policy["oneOf"].as_array().expect("compaction variants");
    let mut thresholds = 0;
    let mut targets = 0;
    for variant in variants {
        let properties = variant["properties"]
            .as_object()
            .expect("variant properties");
        assert!(!properties.contains_key("compact_threshold_tokens"));
        assert!(!properties.contains_key("target_tokens"));
        thresholds += usize::from(properties.contains_key("compactThresholdTokens"));
        targets += usize::from(properties.contains_key("targetTokens"));
    }
    assert_eq!(thresholds, 2);
    assert_eq!(targets, 1);
    assert_validates(
        &bundle,
        "CompactionPolicy",
        &json!({
            "mode": "providerStandalone", "compactThresholdTokens": 250000, "targetTokens": 100000
        }),
    );
}

#[test]
fn ingress_accepts_legacy_requests_and_explicit_access_modes() {
    let bundle = api::export_schemas().schema_bundle;
    let mut params = json!({"environmentId": "env_1", "enabled": true});
    for access in [None, Some("universe"), Some("public")] {
        if let Some(value) = access {
            params["access"] = json!(value);
        }
        assert_validates(&bundle, "EnvironmentIngressPutParams", &params);
        let decoded: api::EnvironmentIngressPutParams =
            serde_json::from_value(params.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), params);
    }
    params["access"] = json!("unknown");
    assert!(serde_json::from_value::<api::EnvironmentIngressPutParams>(params).is_err());

    let legacy = json!({
        "type": "provisioned", "providerId": "provider_1", "templateId": "template_1",
        "publicEndpoint": "https://legacy.example.test"
    });
    assert_validates(&bundle, "EnvironmentSourceView", &legacy);
    let source: api::EnvironmentSourceView = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(serde_json::to_value(source).unwrap(), legacy);
}
