//! The committed `contract/` documents match the current wire types. When
//! this fails, regenerate with
//! `cargo run -p environment-protocol --features schema --bin export-contract`
//! and commit the result with the type change.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
};

use environment_protocol::{
    control::{
        network::{DestinationState, NetworkSupport},
        target::TargetPhase,
    },
    data::{
        exec::GapReason,
        folder::{FolderCondition, LeftBehindReason, NotAppliedReason},
        platform::OperatingSystem,
        scan::ScanSkipReason,
        server::ServerGapReason,
    },
    error::{
        AbortReason, BusyReason, Capability, ErrorObject, NotFoundReason, PermissionReason,
        PreconditionReason, ProtocolError, StartFailure,
    },
    routes::DataRouteRefusal,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[test]
fn committed_contract_is_current() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("contract");
    for plane in environment_protocol::contract::export() {
        for (name, current) in [
            (plane.schema_file_name(), &plane.schema_bundle),
            (plane.openrpc_file_name(), &plane.openrpc),
        ] {
            let path = dir.join(&name);
            let text = fs::read_to_string(&path).unwrap_or_else(|error| {
                panic!(
                    "missing {}: {error}; run the export-contract binary",
                    path.display()
                )
            });
            let committed: Value = serde_json::from_str(&text).expect("contract parses");
            assert_eq!(
                &committed, current,
                "{name} is stale; run the export-contract binary"
            );
        }
    }
}

#[test]
fn every_method_appears_in_its_plane_document() {
    for plane in environment_protocol::contract::export() {
        let names: Vec<&str> = plane.openrpc["methods"]
            .as_array()
            .expect("methods")
            .iter()
            .filter_map(|method| method["name"].as_str())
            .collect();
        for spec in environment_protocol::manifest::plane_methods(plane.plane) {
            assert!(names.contains(&spec.name), "{} missing", spec.name);
        }
    }
}

/// Every definition that `value` refers to, directly or through another one.
fn reachable(value: &Value, definitions: &Value, found: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            if let Some(name) = map
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|reference| reference.rsplit('/').next())
                && found.insert(name.to_owned())
            {
                reachable(&definitions[name], definitions, found);
            }
            for child in map.values() {
                reachable(child, definitions, found);
            }
        }
        Value::Array(items) => {
            for child in items {
                reachable(child, definitions, found);
            }
        }
        _ => {}
    }
}

/// The objects a definition describes itself: a struct, or the variants of a
/// tagged union.
fn own_objects(definition: &Value) -> Vec<&Value> {
    let variants = definition["oneOf"].as_array().into_iter().flatten();
    std::iter::once(definition)
        .chain(variants)
        .filter(|schema| schema.get("properties").is_some())
        .collect()
}

#[test]
fn only_types_of_requests_refuse_unknown_members() {
    let mut requests = BTreeSet::new();
    let mut answers = BTreeSet::new();
    let mut definitions = BTreeMap::new();
    for plane in environment_protocol::contract::export() {
        let schemas = &plane.openrpc["components"]["schemas"];
        reachable(&plane.openrpc["x-lightspeed-error"], schemas, &mut answers);
        for method in plane.openrpc["methods"].as_array().expect("methods") {
            let first = [
                "initialize",
                "registration/challenge",
                "registration/register",
            ]
            .contains(&method["name"].as_str().expect("name"));
            let params = json!({"$ref": method["x-lightspeed-params-type"]});
            let direction = if first { &mut answers } else { &mut requests };
            reachable(&params, schemas, direction);
            reachable(&method["result"], schemas, &mut answers);
        }
        definitions.extend(schemas.as_object().expect("schemas").clone());
    }

    // A type that requests and answers share skips unknown members. Each
    // place where a request carries it needs a strict twin; the fixture tests
    // check that.
    let shared: Vec<&str> = requests
        .intersection(&answers)
        .map(String::as_str)
        .filter(|name| !own_objects(&definitions[*name]).is_empty())
        .collect();
    assert_eq!(shared, ["IdlePolicy", "TargetOwner", "TreeContent"]);
    for (name, definition) in &definitions {
        let request_only = requests.contains(name) && !answers.contains(name);
        for object in own_objects(definition) {
            assert_eq!(
                object.get("additionalProperties") == Some(&json!(false)),
                request_only,
                "{name}"
            );
        }
        if requests.contains(name) {
            assert!(
                definition.get("x-lightspeed-unknown-value").is_none(),
                "a request must refuse an unknown {name}"
            );
        }
    }
}

/// What a value from a later revision reads as, encoded again.
fn read_later<T: Serialize + DeserializeOwned>() -> Value {
    let later: T = serde_json::from_value(json!("laterValue")).expect("reads a later value");
    serde_json::to_value(later).expect("encode")
}

#[test]
fn the_contract_names_every_enum_that_reads_later_values() {
    let error: ProtocolError = serde_json::from_value(
        json!({"code": -1, "message": "m", "data": {"kind": "laterKind", "member": 1}}),
    )
    .expect("reads a later kind");
    let refusal = DataRouteRefusal::from_refused_upgrade(410, Some(br#"{"state":"later"}"#), None);
    assert_eq!(refusal, Some(DataRouteRefusal::Gone {}));

    let expected = BTreeMap::from([
        ("AbortReason", read_later::<AbortReason>()),
        ("BusyReason", read_later::<BusyReason>()),
        ("Capability", read_later::<Capability>()),
        ("DataRouteRefusal", json!("byStatus")),
        ("DestinationState", read_later::<DestinationState>()),
        ("ErrorData", json!(ErrorObject::from(error).data.kind())),
        ("FolderCondition", read_later::<FolderCondition>()),
        ("FolderContent", json!("unknown")),
        ("GapReason", read_later::<GapReason>()),
        ("LeftBehindReason", read_later::<LeftBehindReason>()),
        ("NetworkSupport", read_later::<NetworkSupport>()),
        ("NotAppliedReason", read_later::<NotAppliedReason>()),
        ("NotFoundReason", read_later::<NotFoundReason>()),
        ("OperatingSystem", read_later::<OperatingSystem>()),
        ("PermissionReason", read_later::<PermissionReason>()),
        ("PreconditionReason", read_later::<PreconditionReason>()),
        ("ScanSkipReason", read_later::<ScanSkipReason>()),
        ("ServerGapReason", read_later::<ServerGapReason>()),
        ("StartFailure", read_later::<StartFailure>()),
        ("TargetPhase", read_later::<TargetPhase>()),
    ]);
    let contract = environment_protocol::contract::export();
    let named: BTreeMap<&str, Value> = contract
        .iter()
        .flat_map(|plane| plane.schema_bundle["definitions"].as_object())
        .flatten()
        .filter_map(|(name, definition)| {
            let read_as = definition.get("x-lightspeed-unknown-value")?;
            Some((name.as_str(), read_as.clone()))
        })
        .collect();
    assert_eq!(named, expected);
}
