//! The JSON Schema of a configuration document, generated from the same
//! input types `apply` checks entries against.
//!
//! An entry's schema is the schema of the API method's input with the
//! differences a document has: the secret is replaced by its source, and the
//! fields a document never holds are removed. Unknown fields are refused at
//! every level, as the commands refuse them.
//!
//! The committed copy is `crates/cli/contract/configuration-document.schema.json`;
//! regenerate it with
//! `cargo run -q -p cli -- config schema > crates/cli/contract/configuration-document.schema.json`.

use schemars::generate::SchemaSettings;
use serde_json::{Map, Value, json};

use super::{
    document::{
        MAX_SHARED_VAULTS, MAX_TEMPLATE_TAGS, MAX_UNIVERSE_TEMPLATES, SCHEMA_VERSION, SecretSource,
        source_field,
    },
    plan::{universe_resources, vault_resources},
    resources::{MODEL_DEFAULT_SLOTS, Resource, schema_of},
    workspaces::{
        MAX_PATH_CHARACTERS, MAX_TEMPLATE_FILES, MAX_WORKSPACE_ID_CHARACTERS,
        MAX_WORKSPACE_NAME_CHARACTERS, PATH_RULE,
    },
};

const DEFINITIONS: &str = "#/definitions/";

fn reference(name: &str) -> Value {
    json!({ "$ref": format!("{DEFINITIONS}{name}") })
}

/// The definition name of a section's entry: `mcpServers` has
/// `McpServersEntry`.
fn entry_name(section: &str) -> String {
    let mut name: String = section
        .split('.')
        .map(|part| {
            let mut characters = part.chars();
            characters
                .next()
                .map(|first| first.to_ascii_uppercase().to_string() + characters.as_str())
                .unwrap_or_default()
        })
        .collect();
    name.push_str("Entry");
    name
}

/// The schema of one entry: the input's schema as a document states it.
fn entry_schema(resource: &dyn Resource, generator: &mut schemars::SchemaGenerator) -> Value {
    let mut schema = resource.input_schema(generator);
    let mut hidden: Vec<String> = resource
        .undeclared_fields()
        .iter()
        .map(|field| (*field).to_owned())
        .collect();
    hidden.extend(resource.secret_field().map(str::to_owned));
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for field in &hidden {
            properties.remove(field);
        }
        if let Some(field) = resource.secret_field() {
            let mut source = reference("SecretSource");
            source["description"] = json!(format!(
                "Where `{field}` comes from. The value itself is never written in a document."
            ));
            properties.insert(source_field(field), source);
        }
    }
    let mut required: Vec<Value> = schema
        .get("required")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|field| !hidden.iter().any(|hidden| field == hidden))
        .collect();
    if let Some(field) = resource.secret_field()
        && resource.secret_required()
    {
        required.push(json!(source_field(field)));
    }
    schema["required"] = json!(required);
    schema
}

/// Refuse unknown fields wherever a schema lists the fields of an object.
fn close(schema: &mut Value) {
    match schema {
        Value::Object(fields) => {
            // Platform's JavaScript regex uses \0. Spell the same NUL as
            // Unicode for draft-07 validators that disallow octal escapes.
            if fields.get("pattern").and_then(Value::as_str) == Some(r"^[^\0]+$") {
                fields.insert("pattern".to_owned(), json!(r"^[^\u0000]+$"));
            }
            let lists_fields = fields.contains_key("properties");
            let combined = ["allOf", "anyOf", "oneOf"]
                .iter()
                .any(|keyword| fields.contains_key(*keyword));
            if lists_fields && !combined && !fields.contains_key("additionalProperties") {
                fields.insert("additionalProperties".to_owned(), json!(false));
            }
            for value in fields.values_mut() {
                close(value);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(close),
        _ => {}
    }
}

/// A list section: each item is an entry, or names a file that holds one.
fn list_of(section: &str) -> Value {
    json!({
        "type": "array",
        "items": { "anyOf": [reference(&entry_name(section)), reference("Include")] },
    })
}

/// A vault document's `appliesTo`: the Platform's rule input, split by
/// scope so that the organization is named by, and only by, the organization
/// scope. That each scope and organization is listed once only the commands
/// check.
fn applies_to(platform: &Value, definition: &str, description: &str) -> Value {
    let rules = &platform["definitions"][definition]["properties"]["rules"];
    let rule = &rules["items"];
    let mut organization = rule.clone();
    organization["properties"]["scope"] = json!({ "const": "organization" });
    let mut required = rule["required"].clone();
    required
        .as_array_mut()
        .expect("a rule lists its required fields")
        .push(json!("organization"));
    organization["required"] = required;
    let mut other = rule.clone();
    other["properties"]
        .as_object_mut()
        .expect("a rule lists its fields")
        .remove("organization");
    other["properties"]["scope"] = json!({ "enum": ["deployment", "personalOrganizations"] });
    json!({
        "description": description,
        "type": "array",
        "maxItems": rules["maxItems"],
        "items": { "oneOf": [organization, other] },
    })
}

/// A template document's `appliesTo`: the Platform's template rule input,
/// split by scope as a vault's is, and by mode and `starter` so that only a
/// required rule takes over, and never one that hands out a starter copy.
fn template_applies_to(platform: &Value) -> Value {
    let rules = &platform["definitions"]["PlatformTemplatesPutParams"]["properties"]["rules"];
    let rule = &rules["items"];
    let mut variants = Vec::new();
    for organization in [true, false] {
        for (mode, starter) in [("required", false), ("required", true), ("offered", false)] {
            let mut variant = rule.clone();
            let properties = variant["properties"]
                .as_object_mut()
                .expect("a rule lists its fields");
            properties.insert("mode".to_owned(), json!({ "const": mode }));
            match (mode, starter) {
                ("required", false) => {
                    properties["starter"]["const"] = json!(false);
                }
                ("required", true) => {
                    properties.remove("takeOver");
                    properties["starter"]["const"] = json!(true);
                    variant["required"]
                        .as_array_mut()
                        .expect("a rule lists its required fields")
                        .push(json!("starter"));
                }
                _ => {
                    properties.remove("takeOver");
                }
            }
            let properties = variant["properties"]
                .as_object_mut()
                .expect("a rule lists its fields");
            if organization {
                properties.insert("scope".to_owned(), json!({ "const": "organization" }));
                variant["required"]
                    .as_array_mut()
                    .expect("a rule lists its required fields")
                    .push(json!("organization"));
            } else {
                properties.remove("organization");
                properties.insert(
                    "scope".to_owned(),
                    json!({ "enum": ["deployment", "personalOrganizations"] }),
                );
            }
            variants.push(variant);
        }
    }
    json!({
        "description": "Where the template applies: every rule it has. A rule reaches every Platform universe (`deployment`), the universes of one organization (`organization`, by handle or id), or those of every personal organization (`personalOrganizations`). A required template is installed in the universes a rule reaches; an offered one where a universe lists it under `templates`. An installed template manages what it writes: it is locked in the universe, follows the template, and is removed when the template goes. `starter` hands the template out as a copy instead: the ids that are free are created once and are the universe's own from then on. `takeOver`, only on a required rule and never with `starter`, lets the template replace a resource that already holds one of its ids and that no template owns. Left out, the template's rules are kept; an empty list removes them all. Each scope and organization is listed once.",
        "type": "array",
        "maxItems": rules["maxItems"],
        "items": { "oneOf": variants },
    })
}

/// The path of a file or directory of a workspace entry (see
/// [`PATH_RULE`]): segments of allowed characters, none of them `.` or `..`.
fn workspace_path_schema(description: &str) -> Value {
    const ALLOWED: &str = r"[^/\\\x00-\x1f\x7f]";
    const NOT_DOT: &str = r"[^./\\\x00-\x1f\x7f]";
    let segment = format!(r"(?:{NOT_DOT}|\.{NOT_DOT}|\.\.{ALLOWED}){ALLOWED}*");
    json!({
        "description": format!("{description} {PATH_RULE}."),
        "type": "string",
        "minLength": 1,
        "maxLength": MAX_PATH_CHARACTERS,
        "pattern": format!("^{segment}(?:/{segment})*$"),
    })
}

/// A file with its content inline: UTF-8 text in `content`, or any bytes in
/// `contentBase64`.
fn inline_files(path: &Value) -> [Value; 2] {
    let executable = json!({ "description": "Whether the file is executable. Default false.", "type": "boolean" });
    [
        json!({
            "type": "object",
            "properties": {
                "path": path,
                "content": { "description": "The file's content, as UTF-8 text.", "type": "string" },
                "executable": executable,
            },
            "required": ["path", "content"],
            "additionalProperties": false,
        }),
        json!({
            "type": "object",
            "properties": {
                "path": path,
                "contentBase64": {
                    "description": "The file's content, base64 encoded with padding.",
                    "type": "string",
                    "pattern": "^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/][AQgw]==|[A-Za-z0-9+/]{2}[AEIMQUYcgkosw048]=)?$",
                },
                "executable": executable,
            },
            "required": ["path", "contentBase64"],
            "additionalProperties": false,
        }),
    ]
}

/// The definitions the `workspaces` entries refer to: a file of a directory
/// listed inline, a path in the form a template stores it, and a path as a
/// document declares it, which may also read a file or directory `from`
/// disk.
fn workspace_definitions() -> Map<String, Value> {
    let path = workspace_path_schema("The path of the file or directory in the workspace.");
    let [text, bytes] = inline_files(&path);
    // A template holds at most so many files; a universe document only
    // what a snapshot holds, which the commands check.
    let directory = |stored: bool| {
        let mut directory = json!({
            "type": "object",
            "properties": {
                "path": path,
                "directory": {
                    "description": "Every file in the directory, with paths relative to it. The folders their paths imply are created.",
                    "type": "array",
                    "items": reference("WorkspaceDirectoryFile"),
                },
            },
            "required": ["path", "directory"],
            "additionalProperties": false,
        });
        if stored {
            directory["properties"]["directory"]["maxItems"] = json!(MAX_TEMPLATE_FILES);
        }
        directory
    };
    let from = json!({
        "type": "object",
        "properties": {
            "path": path,
            "from": {
                "description": "A file or directory read from disk, relative to the file that holds this entry; a directory brings every file in it. Through Platform and in a template the CLI stores what it reads inline, text as it is and other bytes as base64; the executable bit comes from the file's mode.",
                "type": "string",
                "minLength": 1,
            },
        },
        "required": ["path", "from"],
        "additionalProperties": false,
    });
    let mut definitions = Map::new();
    definitions.insert(
        "WorkspaceDirectoryFile".to_owned(),
        json!({
            "description": "One file of a directory listed inline.",
            "oneOf": inline_files(&workspace_path_schema("The file's path inside the directory.")),
        }),
    );
    definitions.insert(
        "TemplateWorkspaceFile".to_owned(),
        json!({
            "description": "A file or directory of a workspace, as the Platform stores it: a file, or a directory with every file in it.",
            "oneOf": [text, bytes, directory(true)],
        }),
    );
    definitions.insert(
        "WorkspaceFile".to_owned(),
        json!({
            "description": "A file or directory of a workspace: a file written inline, a directory listed inline, or a file or directory read `from` disk.",
            "oneOf": [text, bytes, directory(false), from],
        }),
    );
    definitions.insert(
        "TemplateWorkspacesEntry".to_owned(),
        workspace_entry_schema(false),
    );
    definitions
}

/// A `workspaces` entry: as a document declares it (`document`), or as a
/// template stores it, with every file inline.
pub(crate) fn workspace_entry_schema(document: bool) -> Value {
    let mut files = json!({
        "type": "array",
        "items": reference(if document { "WorkspaceFile" } else { "TemplateWorkspaceFile" }),
    });
    if !document {
        files["maxItems"] = json!(MAX_TEMPLATE_FILES);
    }
    json!({
        "description": "A workspace the document owns whole while it declares it: created when missing, with `displayName` and `files`. Nobody else deletes or renames it. `contents` says what `files` are. No two of its files overlap.",
        "type": "object",
        "properties": {
            "workspaceId": {
                "type": "string",
                "minLength": 1,
                "maxLength": MAX_WORKSPACE_ID_CHARACTERS,
                "pattern": "^[a-z0-9][a-z0-9._-]*$",
            },
            "displayName": {
                "description": "The name a missing workspace is created with.",
                "type": "string",
                "minLength": 1,
                "maxLength": MAX_WORKSPACE_NAME_CHARACTERS,
            },
            "contents": {
                "description": "`managed`: `files` are the whole workspace. It is replaced by every apply when it differs and attached with `read` only; through Platform it is read-only and deleted when the document or template drops it. `open`: `files` seed the workspace when it is created; what is written into it later belongs to the universe and no apply touches it; through Platform a dropped entry releases it as an ordinary workspace. Default open.",
                "type": "string",
                "enum": ["managed", "open"],
                "default": "open",
            },
            "files": files,
        },
        "required": ["workspaceId"],
        "additionalProperties": false,
    })
}

/// The JSON Schema (draft-07) of a configuration document.
pub(crate) fn document_schema() -> Value {
    let mut generator = SchemaSettings::draft07().into_generator();
    let secret_source = schema_of::<SecretSource>(&mut generator);
    let mut entries = Map::new();
    let mut universe_sections = Map::new();
    for resource in universe_resources() {
        let section = resource.section();
        let entry = entry_schema(resource.as_ref(), &mut generator);
        match section {
            "modelDefaults" => {
                entries.insert("ModelDefault".to_owned(), entry);
                let slots: Map<String, Value> = MODEL_DEFAULT_SLOTS
                    .iter()
                    .map(|slot| {
                        (
                            (*slot).to_owned(),
                            json!({ "anyOf": [reference("ModelDefault"), { "type": "null" }] }),
                        )
                    })
                    .collect();
                universe_sections.insert(
                    section.to_owned(),
                    json!({
                        "description": "The model of each slot. `null` clears a slot; a slot left out is not managed.",
                        "type": "object",
                        "properties": slots,
                        "additionalProperties": false,
                    }),
                );
            }
            // Bindings are listed under their environment, not in a
            // section of their own.
            "environments.credentials" => {
                entries.insert(entry_name(section), entry);
            }
            _ => {
                entries.insert(entry_name(section), entry);
                universe_sections.insert(section.to_owned(), list_of(section));
            }
        }
    }
    if let Some(properties) = entries
        .get_mut(&entry_name("environments"))
        .and_then(|entry| entry.get_mut("properties"))
        .and_then(Value::as_object_mut)
    {
        properties.insert(
            "credentials".to_owned(),
            json!({
                "description": "The environment's credential bindings. When present, a binding that is not listed is unbound.",
                "type": "array",
                "items": reference(&entry_name("environments.credentials")),
            }),
        );
    }
    let configuration = schema_of::<api::UniverseConfiguration>(&mut generator);
    if let Some(properties) = configuration.get("properties").and_then(Value::as_object) {
        universe_sections.extend(properties.clone());
    }
    universe_sections.insert(
        "vaults".to_owned(),
        json!({
            "description": "The shared vaults the universe uses, by handle or UUID, in lookup order after its own vault. Credentials and model providers the universe does not have itself are looked up in them. Over a direct runtime connection this is the universe's whole list. Through Platform it is the offered vaults the universe chooses: its required vaults are attached anyway, and a vault that is required or not offered is left out with a warning. Left out, the universe's vaults are not managed by the document.",
            "type": "array",
            "items": { "type": "string", "minLength": 1 },
            "uniqueItems": true,
            "maxItems": MAX_SHARED_VAULTS,
        }),
    );
    universe_sections.insert(
        "templates".to_owned(),
        json!({
            "description": "Platform only. The offered templates the universe installs, or adds as a copy where they are starters, by handle or id. Its required templates are linked anyway, and a template that is required or not offered is left out with a warning. An offered template no longer listed is uninstalled: what it manages is removed. Left out, the universe's links are not managed by the document. An entry of this document whose id a template manages in the universe is a conflict.",
            "type": "array",
            "items": { "type": "string", "minLength": 1 },
            "uniqueItems": true,
            "maxItems": MAX_UNIVERSE_TEMPLATES,
        }),
    );
    // A template has a universe document's credentials, model defaults, MCP
    // servers and profiles, in the same entry shapes; a credential never
    // names a secret source, and a model default never clears a slot.
    let mut template_credential = entries["CredentialsEntry"].clone();
    template_credential["properties"]
        .as_object_mut()
        .expect("a credential lists its fields")
        .remove(&source_field("secret"));
    entries.insert("TemplateCredentialsEntry".to_owned(), template_credential);
    let mut template_sections = Map::new();
    template_sections.insert(
        "displayName".to_owned(),
        json!({ "type": "string", "minLength": 1, "maxLength": 120 }),
    );
    template_sections.insert(
        "description".to_owned(),
        json!({ "type": "string", "minLength": 1, "maxLength": 2000 }),
    );
    template_sections.insert(
        "tags".to_owned(),
        json!({
            "description": "Free labels for grouping and filtering, each listed once.",
            "type": "array",
            "items": { "type": "string", "minLength": 1, "maxLength": 32 },
            "uniqueItems": true,
            "maxItems": MAX_TEMPLATE_TAGS,
        }),
    );
    template_sections.insert(
        "metadata".to_owned(),
        json!({
            "description": "Facts about the template that something displays or reads, with the limits of a universe's metadata.",
            "type": "object",
            "additionalProperties": { "type": "string" },
            "maxProperties": 32,
        }),
    );
    template_sections.insert(
        "credentials".to_owned(),
        json!({
            "description": "Token credentials without a value: an Operator sets each universe's value.",
            "type": "array",
            "items": { "anyOf": [reference("TemplateCredentialsEntry"), reference("Include")] },
        }),
    );
    template_sections.insert(
        "modelDefaults".to_owned(),
        json!({
            "description": "The model of each slot.",
            "type": "object",
            "properties": MODEL_DEFAULT_SLOTS
                .iter()
                .map(|slot| ((*slot).to_owned(), reference("ModelDefault")))
                .collect::<Map<String, Value>>(),
            "additionalProperties": false,
        }),
    );
    template_sections.insert("mcpServers".to_owned(), list_of("mcpServers"));
    template_sections.insert("profiles".to_owned(), list_of("profiles"));
    template_sections.insert("workspaces".to_owned(), list_of("workspaces"));
    template_sections.insert(
        "vaults".to_owned(),
        json!({
            "description": "Shared vaults, by handle or UUID, that the template attaches to a universe while it is installed there, after the universe's own choices and before its required vaults, where a rule of the vault offers or requires it for the universe. A starter copy makes them the universe's own choices.",
            "type": "array",
            "items": { "type": "string", "minLength": 1 },
            "uniqueItems": true,
            "maxItems": MAX_SHARED_VAULTS,
        }),
    );
    // A vault document has a universe document's credential and provider
    // sections. What a shared vault refuses in them (a brokered credential
    // without an audience, a provider that uses a sign-in) is found when
    // the document is checked.
    let mut vault_sections = Map::new();
    for resource in vault_resources() {
        vault_sections.insert(resource.section().to_owned(), list_of(resource.section()));
    }
    vault_sections.insert(
        "displayName".to_owned(),
        json!({ "type": "string", "minLength": 1, "maxLength": 120 }),
    );
    vault_sections.insert(
        "metadata".to_owned(),
        json!({
            "description": "Replaces the vault's complete metadata map; left out, the metadata is not managed by the document.",
            "type": "object",
            "additionalProperties": { "type": "string" },
        }),
    );
    let envelope = |kind: &str,
                    description: &str,
                    required: &[&str],
                    sections: Map<String, Value>| {
        let mut properties = Map::new();
        properties.insert(
            "schemaVersion".to_owned(),
            json!({
                "description": "The layout of this file. It is not a revision of the configuration.",
                "const": SCHEMA_VERSION,
            }),
        );
        properties.insert("kind".to_owned(), json!({ "const": kind }));
        if kind == "universe" {
            properties.insert(
                "handle".to_owned(),
                json!({
                    "description": "The universe's deployment-unique name. apply finds the universe by it and creates the universe when no universe has it.",
                    "type": "string",
                    "minLength": 1,
                }),
            );
            properties.insert(
                "organization".to_owned(),
                json!({
                    "description": "Platform only. The handle of the organization holding the universe: apply creates a missing universe there, and an existing universe must already be there. Left out, creation uses the selected organization.",
                    "type": "string",
                    "minLength": 1,
                }),
            );
            properties.insert("access".to_owned(), reference("UniverseAccess"));
            properties.insert(
                "starter".to_owned(),
                json!({
                    "description": "Platform only. Through Platform the document's credentials (without their secrets), model defaults, MCP servers, workspaces and profiles are applied by the Platform as the universe's own install: what they declare is locked in the universe, follows the document, and is removed when the document drops it; a section left out is not managed. `true` makes the document a starter instead: what is missing is created, and nothing is managed afterwards. Default false.",
                    "type": "boolean",
                }),
            );
        }
        if kind == "vault" {
            properties.insert(
                "handle".to_owned(),
                json!({
                    "description": "The shared vault's deployment-unique handle. apply finds the vault by it and creates the vault when no vault has it.",
                    "type": "string",
                    "minLength": 1,
                }),
            );
        }
        if kind == "template" {
            properties.insert(
                "handle".to_owned(),
                json!({
                    "description": "The template's deployment-unique handle. apply finds the template by it and creates the template when none has it.",
                    "type": "string",
                    "minLength": 1,
                }),
            );
        }
        if kind == "environmentProvider" {
            properties.insert(
                "providerId".to_owned(),
                json!({
                    "description": "The provider's deployment-unique id. apply finds the provider by it and registers it when none has it.",
                    "type": "string",
                    "minLength": 1,
                }),
            );
        }
        if kind == "organization" {
            properties.insert(
                "handle".to_owned(),
                json!({
                    "description": "The organization's deployment-unique handle. apply finds the organization by it and creates it when none has it.",
                    "type": "string",
                    "minLength": 1,
                }),
            );
        }
        properties.extend(sections);
        json!({
            "description": description,
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
    };

    let mut definitions: Map<String, Value> =
        generator.take_definitions(true).into_iter().collect();
    definitions.insert("SecretSource".to_owned(), secret_source);
    definitions.insert(
        "Include".to_owned(),
        json!({
            "description": "An entry kept in a file of its own, in JSON or YAML. The path is relative to this document.",
            "type": "object",
            "properties": { "file": { "type": "string", "minLength": 1 } },
            "required": ["file"],
            "additionalProperties": false,
        }),
    );
    definitions.extend(entries);
    definitions.extend(workspace_definitions());
    let role = |roles: &[&str]| json!({ "type": "string", "enum": roles });
    let organization_role = role(&["member", "creator", "admin"]);
    let universe_role = role(&["viewer", "contributor", "operator", "owner"]);
    let platform: Value = serde_json::from_str(include_str!(
        "../../../../platform/shared/contract/platform.schema.json"
    ))
    .expect("generated Platform schema");
    let organization_policy = &platform["definitions"]["PlatformOrganizationsUpdateParams"]["properties"]
        ["membershipPolicy"];
    let universe_policy =
        &platform["definitions"]["PlatformUniversesAccessPolicyPutParams"]["properties"]["policy"];
    definitions.insert(
        "UniverseAccess".to_owned(),
        json!({
            "description": "Platform only. Who may use the universe beyond the organization's default access. `members` and `directoryGroupMappings` are its declared access policy; each one present replaces its part. Service users are granted their role by name; one left out keeps its grant.",
            "type": "object",
            "properties": {
                "members": universe_policy["properties"]["members"],
                "directoryGroupMappings": universe_policy["properties"]["directoryGroupMappings"],
                "serviceUsers": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": { "name": { "type": "string", "minLength": 1 }, "role": universe_role },
                        "required": ["name", "role"],
                        "additionalProperties": false,
                    },
                },
            },
            "additionalProperties": false,
        }),
    );
    let mut organization_sections = Map::new();
    organization_sections.insert("displayName".to_owned(), json!({ "description": "The name people see. Required to create the organization.", "type": "string", "minLength": 1, "maxLength": 120 }));
    organization_sections.insert("name".to_owned(), json!({ "description": "The earlier spelling of displayName, still read. A document gives one of the two.", "type": "string", "minLength": 1, "maxLength": 120 }));
    organization_sections.insert("baseUniverseRole".to_owned(), json!({
        "description": "The default universe access: the role every member person holds in every universe of the organization. `null` gives members only what they are granted.",
        "anyOf": [universe_role.clone(), { "type": "null" }],
    }));
    organization_sections.insert("defaultProtected".to_owned(), json!({ "description": "New universes start with deletion protection.", "type": "boolean" }));
    organization_sections.insert("requireProtected".to_owned(), json!({ "description": "Every universe must stay protected and cannot expire.", "type": "boolean" }));
    organization_sections.insert("universeQuota".to_owned(), json!({
        "description": "The organization's own universe limit; `null` follows the deployment default. Only a Platform Admin changes it.",
        "anyOf": [{ "type": "integer", "minimum": 0, "maximum": 100000 }, { "type": "null" }],
    }));
    organization_sections.insert("membershipPolicy".to_owned(), json!({
        "description": "People and company directory groups declared to hold organization roles. When present, it replaces the organization's policy.",
        "type": "object",
        "properties": {
            "members": organization_policy["properties"]["members"],
            "directoryGroupMappings": organization_policy["properties"]["directoryGroupMappings"],
        },
        "additionalProperties": false,
    }));
    vault_sections.insert(
        "appliesTo".to_owned(),
        applies_to(
            &platform,
            "PlatformVaultsRulesPutParams",
            "Platform only. Where the vault applies: every rule it has. A rule reaches every Platform universe (`deployment`), the universes of one organization (`organization`, by handle or id), or those of every personal organization (`personalOrganizations`). A required vault is attached to the universes a rule reaches; an offered one is attached where a universe chooses it under `vaults`. Left out, the vault's rules are kept; an empty list removes them all. Each scope and organization is listed once.",
        ),
    );
    let text =
        |description: &str| json!({ "description": description, "type": "string", "minLength": 1 });
    let mut provider_sections = Map::new();
    provider_sections.insert(
        "displayName".to_owned(),
        text("The name people see. Left out, the stored name is kept."),
    );
    provider_sections.insert(
        "controllerEndpoint".to_owned(),
        text("`ws://`, `wss://` or `unix://` URL of the provider controller. Required to register a provider that does not exist yet; left out, the stored endpoint is kept."),
    );
    provider_sections.insert(
        "dataRouteBase".to_owned(),
        text("`ws://` or `wss://` base of the provider's data routes. Left out of a new provider, it is derived from the controller endpoint; left out of an existing one, the stored base is kept."),
    );
    let mut credential_from = reference("SecretSource");
    credential_from["description"] = json!(
        "Where the bearer credential the provider expects comes from. It is never read back: it is sent when the provider is registered, has no credential yet, or another of its settings changes. Left out, the stored credential is kept."
    );
    provider_sections.insert("credentialFrom".to_owned(), credential_from);
    provider_sections.insert(
        "appliesTo".to_owned(),
        applies_to(
            &platform,
            "PlatformEnvironmentProvidersRulesPutParams",
            "Platform only. Which universes may use the provider: every rule it has. A rule reaches every Platform universe (`deployment`), the universes of one organization (`organization`, by handle or id), or those of every personal organization (`personalOrganizations`). A required provider is attached to the universes a rule reaches; an offered one where a universe chooses it under `environmentProviders`. Left out, the provider's rules are kept; an empty list removes them all. Each scope and organization is listed once.",
        ),
    );
    template_sections.insert("appliesTo".to_owned(), template_applies_to(&platform));
    let mut binding =
        platform["definitions"]["PlatformServiceUsersFederatedCredentialsPutParams"].clone();
    for owner in ["organizationId", "serviceUserId", "createOnly"] {
        binding["properties"].as_object_mut().unwrap().remove(owner);
        binding["required"]
            .as_array_mut()
            .unwrap()
            .retain(|key| key != owner);
    }
    let mut app = platform["definitions"]["PlatformOrganizationsAppsPutParams"].clone();
    let properties = app["properties"].as_object_mut().expect("app properties");
    for key in ["organizationId", "clientSecret", "dryRun"] {
        properties.remove(key);
    }
    properties.insert("secretFrom".into(), reference("SecretSource"));
    let required = app["required"].as_array_mut().expect("required app fields");
    required.retain(|field| field != "organizationId" && field != "clientSecret");
    required.push(json!("secretFrom"));
    organization_sections.insert("apps".into(), json!({ "type": "array", "items": app }));
    organization_sections.insert("serviceUsers".to_owned(), json!({
        "description": "Service users, by their name in the organization. Credentials are additive. A service user or credential left out is kept.",
        "type": "array",
        "items": {
            "type": "object",
            "properties": {
                "name": { "type": "string", "minLength": 1 },
                "role": organization_role,
                "enabled": { "type": "boolean" },
                "federatedCredentials": { "type": "array", "items": binding },
                "keys": {
                    "description": "Keys whose secret comes from outside, by name. The document is each key's desired state: restrictions left out mean none, an expiry left out means never. A changed secret replaces the old one at once. A key left out is kept.",
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string", "minLength": 1, "maxLength": 120 },
                            "secretFrom": reference("SecretSource"),
                            "expiresAt": { "anyOf": [{ "type": "string", "format": "date-time" }, { "type": "null" }] },
                            "restrictions": {
                                "type": "object",
                                "properties": {
                                    "organizationIds": { "type": "array", "items": { "type": "string" } },
                                    "universeIds": { "type": "array", "items": { "type": "string", "format": "uuid" } },
                                    "operations": { "type": "array", "items": { "type": "string" } },
                                    "readOnly": { "type": "boolean" },
                                    "allowUniverseCreation": { "type": "boolean" },
                                    "allowServiceUserKeys": { "type": "boolean" },
                                },
                            },
                        },
                        "required": ["name", "secretFrom"],
                    },
                },
            },
            "required": ["name", "role"],
            "additionalProperties": false,
        },
    }));
    definitions.insert(
        "OrganizationDocument".to_owned(),
        envelope(
            "organization",
            "Platform only. The configuration of one shared organization. A field left out is not managed by the document.",
            &["schemaVersion", "kind", "handle"],
            organization_sections,
        ),
    );
    // A personal declaration has the same kind, but none of the settings
    // of a shared organization. Keep its owner selectors in sync with Platform.
    let personal =
        &platform["definitions"]["PlatformOrganizationsEnsurePersonalParams"]["properties"];
    definitions.insert(
        "PersonalOrganizationDocument".to_owned(),
        envelope(
            "organization",
            "Platform only. Ensure one person's organization exists. Universe documents in the same run can reference it by this handle.",
            &["schemaVersion", "kind", "handle", "personal"],
            Map::from_iter([
                ("handle".to_owned(), personal["handle"].clone()),
                ("personal".to_owned(), personal["personal"].clone()),
            ]),
        ),
    );
    definitions.insert(
        "UniverseDocument".to_owned(),
        envelope(
            "universe",
            "The configuration of one universe. A section left out is not managed by the document.",
            &["schemaVersion", "kind", "handle"],
            universe_sections,
        ),
    );
    definitions.insert(
        "VaultDocument".to_owned(),
        envelope(
            "vault",
            "The credentials and model providers of one shared vault, which universes use through their `vaults`, and through Platform where the vault applies. A brokered credential needs an `audience`. A section left out is not managed by the document. Through Platform it needs a Platform Admin.",
            &["schemaVersion", "kind", "handle"],
            vault_sections,
        ),
    );
    definitions.insert(
        "TemplateDocument".to_owned(),
        envelope(
            "template",
            "Platform only. A template: universe resources that the Platform installs in every universe the template applies to and keeps equal to the template, or copies once where a rule hands it out as a starter. Its sections are a universe document's, and it never holds a secret; its files are stored inline. Through Platform it needs a Platform Admin.",
            &["schemaVersion", "kind", "handle"],
            template_sections,
        ),
    );
    definitions.insert(
        "EnvironmentProviderDocument".to_owned(),
        envelope(
            "environmentProvider",
            "A deployment environment provider: its registration with the runtime and, through Platform, which universes may use it. A field left out is not managed by the document. Through Platform it needs `configureDeployment`.",
            &["schemaVersion", "kind", "providerId"],
            provider_sections,
        ),
    );
    let mut definitions = Value::Object(definitions);
    close(&mut definitions);
    json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": "Lightspeed configuration document",
        "description": "A document that `lightspeed config apply` makes a universe, a shared vault, a Platform organization, a Platform template or an environment provider match. Generated from the API's input types; do not edit.",
        "oneOf": [
            reference("UniverseDocument"),
            reference("VaultDocument"),
            reference("OrganizationDocument"),
            reference("PersonalOrganizationDocument"),
            reference("TemplateDocument"),
            reference("EnvironmentProviderDocument"),
        ],
        "definitions": definitions,
    })
}

/// The schema as the committed file holds it.
pub(crate) fn rendered() -> String {
    format!(
        "{}\n",
        serde_json::to_string_pretty(&document_schema()).expect("a schema is JSON")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A document that uses every section, as the guide writes it.
    fn full_document() -> Value {
        serde_yaml::from_str(
            r#"
schemaVersion: 1
kind: universe
handle: research
displayName: Research
metadata: { purpose: research }
protected: true
credentials:
  - credentialId: tracker-token
    displayName: Issue tracker
    exposure: retrievable
    secretFrom: { env: TRACKER_TOKEN }
providers:
  - providerId: primary
    config:
      type: modelApiKey
      endpoint: { baseUrl: "https://models.example.com/v1", apiKinds: ["openai:completions"] }
    secretFrom: { file: /var/run/secrets/models/api-key }
  - providerId: model:local
    config:
      type: modelEndpoint
      endpoint:
        baseUrl: "http://127.0.0.1:11434/v1"
        apiKinds: ["openai:completions"]
        headers:
          x-title: { type: literal, value: Lightspeed }
          x-api-key: { type: credential, credentialId: tracker-token }
modelDefaults:
  agentRun: { providerId: primary, apiKind: "openai:completions", model: large-1 }
  speechToText: null
mcpServers:
  - serverId: tracker
    serverUrl: https://tracker.example.com/mcp
    defaultServerLabel: tracker
    headers:
      x-upstream-token: { type: credential, credentialId: tracker-token }
environmentProviders:
  - providerId: pods
registrationKeys:
  - registrationKeyId: runners
    displayName: Runners
    identityMode: persistent
    declaredOnly: true
    secretFrom: { env: RUNNERS_REGISTRATION_KEY }
environments:
  - environmentId: build-box
    displayName: Build box
    metadata: { team: build }
    source: { type: registered, registrationKeyId: runners, name: lightspeed-runner-0 }
    credentials:
      - envName: TRACKER_TOKEN
        source: { type: credential, credentialId: tracker-token }
  - environmentId: sandbox
    source:
      type: provisioned
      providerId: pods
      templateId: default
      idle: { stopAfterMs: 1800000 }
  - environmentId: lab
    source: { type: external, endpoint: "wss://lab.example.com/envd" }
profiles:
  - profileId: reviewer
    displayName: Reviewer
    instructions: { type: text, text: "Review the change and report risks." }
    config:
      features:
        environments:
          version: 1
          environments:
            - { environmentId: build-box, default: true, access: read }
  - file: ../profiles/triage.json
"#,
        )
        .unwrap()
    }

    fn errors(document: &Value) -> Vec<String> {
        let schema = document_schema();
        let validator = jsonschema::validator_for(&schema).expect("the schema compiles");
        validator
            .iter_errors(document)
            .map(|error| format!("{}: {error}", error.instance_path()))
            .collect()
    }

    /// Change one place of the full document.
    fn edited(edit: impl FnOnce(&mut Value)) -> Value {
        let mut document = full_document();
        edit(&mut document);
        document
    }

    #[test]
    fn the_committed_schema_is_current() {
        assert_eq!(
            include_str!("../../contract/configuration-document.schema.json"),
            rendered(),
            "crates/cli/contract/configuration-document.schema.json is stale; run `cargo run -q -p cli -- config schema > crates/cli/contract/configuration-document.schema.json` and commit the result"
        );
    }

    #[test]
    fn both_membership_policies_accept_one_person_reference_per_role() {
        let validator = jsonschema::validator_for(&document_schema()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("policy.json");
        for (kind, section, role) in [
            ("organization", "membershipPolicy", "admin"),
            ("universe", "access", "owner"),
        ] {
            for (mut member, valid) in [
                (json!({"email":"ada@example.test"}), true),
                (
                    json!({"issuer":"https://login.example.test", "subject":"s1"}),
                    true,
                ),
                (json!({"userId":"u1"}), true),
                (json!({"externalId":"e1"}), true),
                (json!({"externalId":"e1", "userId":"u1"}), false),
                (
                    json!({"email":"ada@example.test", "externalId":"e1"}),
                    false,
                ),
                (json!({"issuer":"https://login.example.test"}), false),
                (json!({"userId":""}), false),
                (json!({"externalId":"e\u{0}1"}), false),
                (json!({"email":"ada@example.test", "name":"Ada"}), false),
            ] {
                member["role"] = json!(role);
                let doc = json!({"kind":kind, "schemaVersion":1, "handle":"office", (section):{"members":[member]}});
                assert_eq!(validator.is_valid(&doc), valid, "schema: {doc}");
                std::fs::write(&path, doc.to_string()).unwrap();
                assert_eq!(
                    crate::config::document::load(std::slice::from_ref(&path)).is_ok(),
                    valid,
                    "CLI: {doc}"
                );
            }
        }
    }

    #[test]
    fn personal_organizations_only_declare_their_owner() {
        use crate::config::document::{Document, load};

        let validator = jsonschema::validator_for(&document_schema()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("personal.json");
        let read = |document: &Value| {
            std::fs::write(&path, document.to_string()).unwrap();
            load(std::slice::from_ref(&path))
        };
        let organization = |personal: Value| json!({"schemaVersion": 1, "kind": "organization", "handle": "personal-ada", "personal": personal});
        let company = json!({"email": "ada@example.test", "name": "Ada"});
        for owner in [
            json!({"userId": "u1"}),
            json!({"externalId": "e1"}),
            json!({"email": "ada@example.test"}),
            json!({"issuer": "https://login.example.test", "subject": "s1"}),
            company.clone(),
            json!({"email": "ada@example.test", "name": "Ada", "externalId": "e1",
                   "identity": {"issuer": "https://login.example.test", "subject": "s1"}}),
        ] {
            let valid = organization(owner);
            assert!(validator.is_valid(&valid), "{valid}");
            let documents = read(&valid).unwrap();
            let Document::Organization(parsed) = &documents[0].document else {
                panic!("expected an organization");
            };
            assert_eq!(serde_json::to_value(parsed).unwrap(), valid);
        }
        let reject = |invalid: Value| {
            assert!(!validator.is_valid(&invalid), "schema accepted {invalid}");
            assert!(read(&invalid).is_err(), "CLI accepted {invalid}");
        };
        for owner in [
            Value::Null,
            json!({}),
            json!({"userId": "u1", "externalId": "e1"}),
            json!({"email": "ada@example.test", "name": null}),
            json!({"issuer": "https://login.example.test"}),
            json!({"issuer": "https://login.example.test", "subject": "s1", "email": "ada@example.test"}),
            json!({"email": "ada@example.test", "name": "Ada", "identity": null}),
            json!({"email": "ada@example.test", "name": "Ada", "identity": ["issuer", "s1"]}),
            json!({"email": "ada@example.test", "name": "Ada", "identity": {"subject": "s1"}}),
            json!({"email": "ada@example.test", "name": "Ada", "role": "admin"}),
        ] {
            reject(organization(owner));
        }
        for field in [
            "name",
            "displayName",
            "membershipPolicy",
            "serviceUsers",
            "apps",
            "baseUniverseRole",
            "defaultProtected",
            "requireProtected",
            "universeQuota",
        ] {
            let mut mixed = organization(company.clone());
            mixed[field] = Value::Null;
            reject(mixed);
        }
    }

    /// The schema and the commands must agree, or an editor would accept
    /// what `apply` refuses. Includes are resolved when a file is loaded,
    /// before entries are checked, so the included profile is left out here.
    fn accepted_by_the_commands(mut document: Value) -> bool {
        if document["kind"] == "template" {
            return serde_json::from_value::<crate::config::document::TemplateDocument>(document)
                .map_err(anyhow::Error::from)
                .and_then(|document| crate::config::templates::check_template(&document))
                .is_ok();
        }
        if document["kind"] == "environmentProvider" {
            return serde_json::from_value::<crate::config::document::EnvironmentProviderDocument>(
                document,
            )
            .map_err(anyhow::Error::from)
            .and_then(|document| crate::config::document::check_environment_provider(&document))
            .is_ok();
        }
        if document["kind"] == "vault" {
            return serde_json::from_value::<crate::config::document::VaultDocument>(document)
                .map_err(anyhow::Error::from)
                .and_then(|document| crate::config::plan::check_vault(&document))
                .is_ok();
        }
        if let Some(profiles) = document["profiles"].as_array_mut() {
            profiles.retain(|profile| profile.get("file").is_none());
        }
        serde_json::from_value::<crate::config::document::UniverseDocument>(document)
            .map_err(anyhow::Error::from)
            .and_then(|document| {
                if let Some(templates) = &document.templates {
                    crate::config::document::check_template_list(templates)?;
                }
                crate::config::plan::check_universe(&document)
            })
            .is_ok()
    }

    /// A template with every section and every credential form, as the
    /// guide writes it.
    fn template_document() -> Value {
        serde_yaml::from_str(
            r#"
schemaVersion: 1
kind: template
handle: analyst-tools
displayName: Analyst tools
description: Warehouse and tracker access with an analyst profile.
tags: [mcp, data]
metadata: { vendor: internal }
appliesTo:
  - { scope: personalOrganizations, mode: required }
  - { scope: organization, organization: data-team, mode: required, takeOver: true }
  - { scope: organization, organization: research-team, mode: offered }
  - { scope: deployment, mode: offered }
vaults: [analyst-keys]
credentials:
  - credentialId: tracker-token
    displayName: Issue tracker (your own token)
    audience: https://tracker.example.com
modelDefaults:
  agentRun: { providerId: anthropic, apiKind: "anthropic:messages", model: claude-sonnet-5-5 }
mcpServers:
  - serverId: warehouse
    serverUrl: https://mcp.warehouse.example.com/mcp
    defaultServerLabel: warehouse
    allowedTools: [list_schemas, run_query]
    headers:
      x-api-key: { type: credential, credentialId: warehouse-key, vault: analyst-keys }
  - serverId: tracker
    serverUrl: https://tracker.example.com/mcp
    defaultServerLabel: tracker
    authPolicy: { type: requiredBearer }
    credential: { type: credential, credentialId: tracker-token }
profiles:
  - profileId: analyst
    displayName: Analyst
    instructions: { type: text, text: "Answer data questions." }
    config:
      features:
        mcp:
          servers:
            - serverId: warehouse
workspaces:
  - workspaceId: acme-skills
    displayName: Acme skills
    contents: managed
    files:
      - path: .agents/prompts/010-style.md
        content: "Write in plain English."
      - path: .agents/skills/release-review
        directory:
          - { path: SKILL.md, content: '# Release review' }
          - { path: scripts/check.sh, content: "echo ok", executable: true }
      - { path: assets/logo.bin, contentBase64: "/wAB" }
"#,
        )
        .unwrap()
    }

    #[test]
    fn a_template_document_is_valid_and_its_sections_are_a_universe_documents() {
        assert_eq!(errors(&template_document()), Vec::<String>::new());
        assert!(accepted_by_the_commands(template_document()));
        // The same sections in a universe document are valid there.
        let mut universe = template_document();
        let fields = universe.as_object_mut().unwrap();
        for envelope in ["description", "tags", "appliesTo"] {
            fields.remove(envelope);
        }
        fields.insert("kind".to_owned(), json!("universe"));
        assert_eq!(errors(&universe), Vec::<String>::new());
        assert!(accepted_by_the_commands(universe));
    }

    #[test]
    fn what_a_template_cannot_hold_is_refused_by_the_schema_and_the_commands() {
        let template = |edit: &dyn Fn(&mut Value)| {
            let mut document = template_document();
            edit(&mut document);
            document
        };
        let many_tags: Vec<String> = (0..17).map(|index| format!("t{index}")).collect();
        let cases: Vec<(&str, Value)> = vec![
            (
                "a secret source",
                template(&|document| {
                    document["credentials"][0]["secretFrom"] = json!({ "env": "TRACKER_TOKEN" })
                }),
            ),
            (
                "a secret written in the document",
                template(&|document| document["credentials"][0]["secret"] = json!("plaintext")),
            ),
            (
                "takeover on an offered rule",
                template(&|document| document["appliesTo"][2]["takeOver"] = json!(true)),
            ),
            (
                "a position on a rule",
                template(&|document| document["appliesTo"][0]["position"] = json!(1)),
            ),
            (
                "an unknown field",
                template(&|document| document["vault"] = json!("analyst-keys")),
            ),
            (
                "a starter rule that takes over",
                template(&|document| {
                    document["appliesTo"][1]["starter"] = json!(true);
                }),
            ),
            (
                "a vault listed twice",
                template(&|document| document["vaults"] = json!(["analyst-keys", "analyst-keys"])),
            ),
            (
                "a workspace id the Platform does not create",
                template(&|document| {
                    document["workspaces"] = json!([{ "workspaceId": "Team Docs" }])
                }),
            ),
            (
                "a file outside the workspace",
                template(&|document| {
                    document["workspaces"][0]["files"] =
                        json!([{ "path": "../escape.md", "content": "x" }])
                }),
            ),
            (
                "a file with two contents",
                template(&|document| {
                    document["workspaces"][0]["files"] =
                        json!([{ "path": "a.md", "content": "x", "contentBase64": "eA==" }])
                }),
            ),
            (
                "a file with invalid base64",
                template(&|document| {
                    document["workspaces"][0]["files"] =
                        json!([{ "path": "a.bin", "contentBase64": "not base64" }])
                }),
            ),
            (
                "base64 whose last symbol carries bits past the last byte",
                template(&|document| {
                    document["workspaces"][0]["files"] =
                        json!([{ "path": "a.bin", "contentBase64": "AB==" }])
                }),
            ),
            (
                "a directory file without content",
                template(&|document| {
                    document["workspaces"][0]["files"] =
                        json!([{ "path": "docs", "directory": [{ "path": "a.md" }] }])
                }),
            ),
            (
                "a section a template does not have",
                template(&|document| document["environments"] = json!([])),
            ),
            (
                "an unknown field of an entry",
                template(&|document| document["mcpServers"][0]["serverURL"] = json!("typo")),
            ),
            (
                "a cleared model slot",
                template(&|document| document["modelDefaults"]["speechToText"] = json!(null)),
            ),
            (
                "a tag listed twice",
                template(&|document| document["tags"] = json!(["mcp", "mcp"])),
            ),
            (
                "too many tags",
                template(&|document| document["tags"] = json!(many_tags)),
            ),
            (
                "an organization scope without its organization",
                template(&|document| {
                    document["appliesTo"] = json!([{ "scope": "organization", "mode": "required" }])
                }),
            ),
            (
                "a template without a handle",
                template(&|document| {
                    document.as_object_mut().unwrap().remove("handle");
                }),
            ),
        ];
        for (what, document) in cases {
            assert!(!errors(&document).is_empty(), "the schema accepts {what}");
            assert!(
                !accepted_by_the_commands(document),
                "the commands accept {what}"
            );
        }
        // An empty list removes every rule; takeover may be stated off.
        let empty = template(&|document| document["appliesTo"] = json!([]));
        assert_eq!(errors(&empty), Vec::<String>::new());
        assert!(accepted_by_the_commands(empty));
        let off = template(&|document| document["appliesTo"][0]["takeOver"] = json!(false));
        assert_eq!(errors(&off), Vec::<String>::new());
        assert!(accepted_by_the_commands(off));
        // A starter rule, required or offered, without takeover.
        let starters = template(&|document| {
            document["appliesTo"][0]["starter"] = json!(true);
            document["appliesTo"][2]["starter"] = json!(true);
            document["appliesTo"][1]["starter"] = json!(false);
        });
        assert_eq!(errors(&starters), Vec::<String>::new());
        assert!(accepted_by_the_commands(starters));
    }

    #[test]
    fn a_universe_declares_workspaces_and_the_paths_it_owns_in_them() {
        let valid = edited(|document| {
            document["workspaces"] = json!([
                { "workspaceId": "team-docs", "displayName": "Team docs" },
                { "workspaceId": "acme-skills", "files": [
                    { "path": ".agents/skills/release-review", "from": "skills/release-review" },
                    { "path": "README.md", "content": "Skills" },
                ]},
            ]);
            document["profiles"][0]["config"]["features"]["vfs"] = json!({
                "version": 1,
                "workspaces": [{ "path": "/docs", "workspaceId": "team-docs", "access": "read" }],
            });
        });
        assert_eq!(errors(&valid), Vec::<String>::new());
        assert!(accepted_by_the_commands(valid));
        let mistakes: Vec<(&str, Value)> = vec![
            (
                "a workspace without an id",
                edited(|document| document["workspaces"] = json!([{ "displayName": "Docs" }])),
            ),
            (
                "an unknown field of a workspace",
                edited(|document| {
                    document["workspaces"] = json!([{ "workspaceId": "docs", "name": "Docs" }])
                }),
            ),
            (
                "an empty name",
                edited(|document| {
                    document["workspaces"] = json!([{ "workspaceId": "docs", "displayName": "" }])
                }),
            ),
            (
                "a path with a leading slash",
                edited(
                    |document| document["workspaces"] = json!([{ "workspaceId": "docs", "files": [{ "path": "/a.md", "content": "x" }] }]),
                ),
            ),
            (
                "a file with no content",
                edited(|document| {
                    document["workspaces"] =
                        json!([{ "workspaceId": "docs", "files": [{ "path": "a.md" }] }])
                }),
            ),
            (
                "an executable bit on a file read from disk",
                edited(|document| {
                    document["workspaces"] = json!([{ "workspaceId": "docs", "files": [
                        { "path": "run.sh", "from": "run.sh", "executable": true },
                    ]}])
                }),
            ),
        ];
        for (what, document) in mistakes {
            assert!(!errors(&document).is_empty(), "the schema accepts {what}");
            assert!(
                !accepted_by_the_commands(document),
                "the commands accept {what}"
            );
        }
        // Overlapping paths are valid JSON Schema; the commands refuse them.
        let overlapping = edited(|document| {
            document["workspaces"] = json!([{ "workspaceId": "docs", "files": [
                { "path": "a", "content": "x" },
                { "path": "a/b", "content": "y" },
            ]}])
        });
        assert!(!accepted_by_the_commands(overlapping));
        // Only a snapshot's limits bound a universe document's files, which
        // the commands check; the count a template holds is no limit here.
        let many: Vec<Value> = (0..=MAX_TEMPLATE_FILES)
            .map(|index| json!({ "path": format!("f{index}.md"), "content": "x" }))
            .collect();
        let large = edited(|document| {
            document["workspaces"] = json!([{ "workspaceId": "docs", "files": many.clone() }, {
                "workspaceId": "listed", "files": [{ "path": "docs", "directory": many.clone() }],
            }])
        });
        assert_eq!(errors(&large), Vec::<String>::new());
        assert!(accepted_by_the_commands(large));
    }

    #[test]
    fn the_platform_checks_a_templates_workspaces_in_their_stored_form() {
        let schema = document_schema();
        let validator = jsonschema::validator_for(&json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "definitions": schema["definitions"].clone(),
            "allOf": [reference("TemplateWorkspacesEntry")],
        }))
        .expect("the stored form compiles");
        let inline = json!({ "workspaceId": "acme-skills", "files": [
            { "path": "docs", "directory": [{ "path": "a.md", "content": "a" }] },
            { "path": "logo.bin", "contentBase64": "/wAB" },
        ]});
        assert!(validator.is_valid(&inline));
        // A template stores what `from` names inline.
        let from =
            json!({ "workspaceId": "acme-skills", "files": [{ "path": "docs", "from": "docs" }] });
        assert!(!validator.is_valid(&from));
        // A template holds at most so many files.
        let many: Vec<Value> = (0..=MAX_TEMPLATE_FILES)
            .map(|index| json!({ "path": format!("f{index}.md"), "content": "x" }))
            .collect();
        let listed = json!({ "workspaceId": "acme-skills", "files": many.clone() });
        assert!(!validator.is_valid(&listed));
        let directory = json!({ "workspaceId": "acme-skills", "files": [{ "path": "docs", "directory": many }] });
        assert!(!validator.is_valid(&directory));
    }

    #[test]
    fn a_universe_links_each_template_once_and_at_most_sixteen() {
        let valid = edited(|document| document["templates"] = json!(["analyst-tools"]));
        assert_eq!(errors(&valid), Vec::<String>::new());
        assert!(accepted_by_the_commands(valid));
        let many: Vec<String> = (0..17).map(|index| format!("t{index}")).collect();
        for templates in [json!(["a", "a"]), json!(many), json!([""]), json!("a")] {
            let document = edited(|document| document["templates"] = templates.clone());
            assert!(!errors(&document).is_empty(), "{templates} must be invalid");
            assert!(
                !accepted_by_the_commands(document),
                "the commands accept {templates}"
            );
        }
    }

    /// A vault document with both sections, as the guide writes it.
    fn vault_document() -> Value {
        serde_yaml::from_str(
            r#"
schemaVersion: 1
kind: vault
handle: research-shared
displayName: Research shared credentials
metadata: { team: research }
providers:
  - providerId: openai
    displayName: OpenAI
    config: { type: modelApiKey }
    bindable: true
    secretFrom: { env: OPENAI_API_KEY }
credentials:
  - credentialId: tracker-token
    displayName: Issue tracker
    audience: https://tracker.example.com
    secretFrom: { env: TRACKER_TOKEN }
"#,
        )
        .unwrap()
    }

    #[test]
    fn a_vault_document_and_a_universe_that_uses_it_are_valid() {
        assert_eq!(errors(&vault_document()), Vec::<String>::new());
        assert!(accepted_by_the_commands(vault_document()));
        let universe = edited(|document| {
            document["vaults"] = json!(["research-shared"]);
            document["mcpServers"][0]["headers"]["x-upstream-token"]["vault"] =
                json!("research-shared");
        });
        assert_eq!(errors(&universe), Vec::<String>::new());
        assert!(accepted_by_the_commands(universe));
        // A provider's references stay in the vault that holds it. Headers
        // share one definition, so only the commands can tell an endpoint
        // header from an MCP server's.
        let endpoint_vault = edited(|document| {
            document["providers"][1]["config"]["endpoint"]["headers"]["x-api-key"]["vault"] =
                json!("research-shared")
        });
        assert!(!accepted_by_the_commands(endpoint_vault));
    }

    #[test]
    fn what_a_vault_document_cannot_hold_is_invalid() {
        let vault = |edit: &dyn Fn(&mut Value)| {
            let mut document = vault_document();
            edit(&mut document);
            document
        };
        let cases: Vec<(&str, Value)> = vec![
            (
                "a universe section",
                vault(&|document| document["mcpServers"] = json!([])),
            ),
            (
                "a universe's vaults",
                vault(&|document| document["vaults"] = json!(["other"])),
            ),
            (
                "a vault without a handle",
                vault(&|document| {
                    document.as_object_mut().unwrap().remove("handle");
                }),
            ),
            (
                "a secret written in the document",
                vault(&|document| document["credentials"][0]["secret"] = json!("plaintext")),
            ),
        ];
        for (what, document) in cases {
            assert!(!errors(&document).is_empty(), "{what} must be invalid");
            assert!(
                !accepted_by_the_commands(document),
                "the commands accept {what}"
            );
        }
        // The runtime refuses a brokered credential without an audience in
        // a shared vault; the commands refuse it before anything is written.
        // The schema cannot tell a shared vault's entry from a universe's.
        let unbounded = vault(&|document| {
            document["credentials"][0]
                .as_object_mut()
                .unwrap()
                .remove("audience");
        });
        assert!(!accepted_by_the_commands(unbounded.clone()));
        let retrievable = vault(&|document| {
            let credential = document["credentials"][0].as_object_mut().unwrap();
            credential.remove("audience");
            credential.insert("exposure".to_owned(), json!("retrievable"));
        });
        assert!(accepted_by_the_commands(retrievable));
    }

    #[test]
    fn where_a_vault_applies_is_checked_alike_by_the_schema_and_the_commands() {
        let vault = |rules: Value| {
            let mut document = vault_document();
            document["appliesTo"] = rules;
            document
        };
        let valid = vault(json!([
            { "scope": "deployment", "mode": "offered" },
            { "scope": "organization", "organization": "research", "mode": "required", "position": 3 },
            { "scope": "personalOrganizations", "mode": "required" },
        ]));
        assert_eq!(errors(&valid), Vec::<String>::new());
        assert!(accepted_by_the_commands(valid));
        let empty = vault(json!([]));
        assert_eq!(errors(&empty), Vec::<String>::new());
        assert!(accepted_by_the_commands(empty));

        let many: Vec<Value> = (0..51)
            .map(|index| json!({ "scope": "organization", "organization": format!("o{index}"), "mode": "offered" }))
            .collect();
        let mistakes: Vec<(&str, Value)> = vec![
            (
                "an organization scope without its organization",
                vault(json!([{ "scope": "organization", "mode": "offered" }])),
            ),
            (
                "an organization named by another scope",
                vault(
                    json!([{ "scope": "deployment", "organization": "research", "mode": "offered" }]),
                ),
            ),
            (
                "an unknown scope",
                vault(json!([{ "scope": "everywhere", "mode": "offered" }])),
            ),
            (
                "an unknown mode",
                vault(json!([{ "scope": "deployment", "mode": "optional" }])),
            ),
            (
                "a rule without a mode",
                vault(json!([{ "scope": "deployment" }])),
            ),
            (
                "a position past the last",
                vault(json!([{ "scope": "deployment", "mode": "offered", "position": 1001 }])),
            ),
            (
                "an unknown field of a rule",
                vault(json!([{ "scope": "deployment", "mode": "offered", "vault": "x" }])),
            ),
            ("more than fifty rules", vault(json!(many))),
        ];
        for (what, document) in mistakes {
            assert!(!errors(&document).is_empty(), "the schema accepts {what}");
            assert!(
                !accepted_by_the_commands(document),
                "the commands accept {what}"
            );
        }
        // A scope listed twice is valid JSON Schema; the commands refuse it.
        let twice = vault(json!([
            { "scope": "deployment", "mode": "offered" },
            { "scope": "deployment", "mode": "required" },
        ]));
        assert!(!accepted_by_the_commands(twice));
        // A universe has no rules.
        let universe = edited(|document| {
            document["appliesTo"] = json!([{ "scope": "deployment", "mode": "offered" }])
        });
        assert!(!errors(&universe).is_empty());
        assert!(!accepted_by_the_commands(universe));
    }

    #[test]
    fn a_universe_lists_each_vault_once_and_at_most_seven() {
        for vaults in [
            json!(["a", "a"]),
            json!(["a", "b", "c", "d", "e", "f", "g", "h"]),
            json!([""]),
            json!("a"),
        ] {
            let document = edited(|document| document["vaults"] = vaults.clone());
            assert!(!errors(&document).is_empty(), "{vaults} must be invalid");
        }
    }

    #[test]
    fn optional_secret_sources_stay_optional() {
        // The second provider of the full document has no secret.
        let schema = document_schema();
        let provider = &schema["definitions"]["ProvidersEntry"];
        assert!(provider["properties"].get("secretFrom").is_some());
        assert!(provider["properties"].get("secret").is_none());
        assert!(
            !provider["required"]
                .as_array()
                .unwrap()
                .contains(&json!("secretFrom"))
        );
        // A credential without a token source has its value managed elsewhere.
        let credential = &schema["definitions"]["CredentialsEntry"];
        assert!(credential["properties"].get("secretFrom").is_some());
        assert!(
            !credential["required"]
                .as_array()
                .unwrap()
                .contains(&json!("secretFrom"))
        );
        assert!(credential["properties"].get("dryRun").is_none());
    }
    #[test]
    fn runtime_keys_and_deployment_documents_are_rejected() {
        assert!(!errors(&json!({ "schemaVersion": 1, "kind": "deployment" })).is_empty());
        assert!(
            !errors(
                &json!({ "schemaVersion": 1, "kind": "universe", "handle": "team", "apiKeys": [] })
            )
            .is_empty()
        );
    }
    #[test]
    fn a_document_that_uses_every_section_is_valid() {
        assert_eq!(errors(&full_document()), Vec::<String>::new());
    }

    #[test]
    fn what_the_commands_refuse_is_invalid() {
        let cases: Vec<(&str, Value)> = vec![
            (
                "an unknown section",
                edited(|document| document["profile"] = json!([])),
            ),
            (
                "an unknown field of an entry",
                edited(|document| document["mcpServers"][0]["serverURL"] = json!("typo")),
            ),
            (
                "an unknown field below the top level of an entry",
                edited(|document| {
                    document["environments"][0]["source"]["daemonId"] = json!("daemon_1")
                }),
            ),
            (
                "a secret written in the document",
                edited(|document| document["credentials"][0]["secret"] = json!("plaintext")),
            ),
            (
                "a secret without a source",
                edited(|document| {
                    document["registrationKeys"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("secretFrom");
                }),
            ),
            (
                "a source that names two places",
                edited(|document| {
                    document["credentials"][0]["secretFrom"] = json!({ "env": "A", "file": "b" })
                }),
            ),
            (
                "a field apply supplies",
                edited(|document| document["mcpServers"][0]["expectedRevision"] = json!(3)),
            ),
            (
                // A header always says where its value comes from.
                "an endpoint header written as a bare string",
                edited(|document| {
                    document["providers"][1]["config"]["endpoint"]["headers"]["x-title"] =
                        json!("Lightspeed")
                }),
            ),
            (
                "a scope on a key",
                edited(|document| document["apiKeys"] = json!([])),
            ),
            (
                "the environment repeated in its credential",
                edited(|document| {
                    document["environments"][0]["credentials"][0]["environmentId"] =
                        json!("build-box")
                }),
            ),
            (
                "an unknown model slot",
                edited(|document| document["modelDefaults"]["chat"] = json!(null)),
            ),
            (
                "another schema version",
                edited(|document| document["schemaVersion"] = json!(2)),
            ),
            (
                "a universe section in a deployment document",
                json!({ "schemaVersion": 1, "kind": "deployment", "profiles": [] }),
            ),
            (
                "a universe without a handle",
                json!({ "schemaVersion": 1, "kind": "universe" }),
            ),
        ];
        for (what, document) in cases {
            assert!(!errors(&document).is_empty(), "{what} must be invalid");
        }
    }

    #[test]
    fn the_schema_and_the_commands_agree() {
        assert!(accepted_by_the_commands(full_document()));
        let mistakes: Vec<(&str, Value)> = vec![
            (
                "an unknown section",
                edited(|document| document["profile"] = json!([])),
            ),
            (
                "an unknown field of an entry",
                edited(|document| document["providers"][0]["displayNam"] = json!("typo")),
            ),
            (
                // The name people see belongs to the Platform organization,
                // which no document reaches.
                "a display name for the universe",
                edited(|document| document["name"] = json!("Research")),
            ),
            (
                "an unknown field deep in a profile",
                edited(|document| {
                    document["profiles"][0]["config"]["features"]["environments"]["environments"]
                        [0]["defualt"] = json!(true)
                }),
            ),
            (
                "an unknown field in a registered source",
                edited(|document| document["environments"][0]["source"]["daemonId"] = json!("d")),
            ),
            (
                "a secret written in the document",
                edited(|document| {
                    document["registrationKeys"][0]["secret"] = json!("lsrk_plaintext")
                }),
            ),
            (
                "a provisioned source without a template",
                edited(|document| {
                    document["environments"][1]["source"]
                        .as_object_mut()
                        .unwrap()
                        .remove("templateId");
                }),
            ),
            (
                "a wrong type",
                edited(|document| document["registrationKeys"][0]["declaredOnly"] = json!("yes")),
            ),
        ];
        for (what, document) in mistakes {
            assert!(!errors(&document).is_empty(), "the schema accepts {what}");
            assert!(
                !accepted_by_the_commands(document),
                "the commands accept {what}"
            );
        }
    }
}
