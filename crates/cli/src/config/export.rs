//! Writing the configuration of a live universe or shared vault as a
//! document.
//!
//! The document is in normal form: entries ordered by id, server-derived
//! fields removed, optional fields left out when they hold their default,
//! and each secret named by a placeholder source. Applying it to the
//! universe it came from changes nothing.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::{Value, json};

use super::{
    document::{Format, Kind, SCHEMA_VERSION, placeholder_source, source_field},
    plan::{connect, universe_resources, vault_resources},
    resources::{EnvironmentCredentials, Live, Resource, Target, Wanted},
};
use crate::connection::ResolvedConnection;

/// An entry written with its id first; the other fields follow in a stable
/// order.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ordered {
    first: &'static str,
    value: Value,
}

impl Ordered {
    pub(super) fn new(first: &'static str, value: Value) -> Self {
        Self { first, value }
    }
}

impl Serialize for Ordered {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Some(fields) = self.value.as_object() else {
            return self.value.serialize(serializer);
        };
        let mut map = serializer.serialize_map(Some(fields.len()))?;
        if let Some(id) = fields.get(self.first) {
            map.serialize_entry(self.first, id)?;
        }
        for (field, value) in fields {
            if field != self.first {
                map.serialize_entry(field, value)?;
            }
        }
        map.end()
    }
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Exported {
    #[serde(flatten)]
    configuration: api::UniverseConfiguration,
    schema_version: u32,
    kind: Option<Kind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    handle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    organization: Option<String>,
    /// A universe's shared vaults by handle, in lookup order. Left out when
    /// it has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    vaults: Option<Vec<String>>,
    /// The offered templates a Platform universe links, by handle. Left out
    /// when it links none.
    #[serde(skip_serializing_if = "Option::is_none")]
    templates: Option<Vec<String>>,
    /// `true` when a Platform universe's stored document is a starter.
    #[serde(skip_serializing_if = "Option::is_none")]
    starter: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    credentials: Vec<Ordered>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    providers: Vec<Ordered>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    model_defaults: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    mcp_servers: Vec<Ordered>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    environment_providers: Vec<Ordered>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    registration_keys: Vec<Ordered>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    environments: Vec<Ordered>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    profiles: Vec<Ordered>,
    /// A universe's workspaces, with the `contents` the universe document
    /// declares, and the files of those it manages.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    workspaces: Vec<Ordered>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access: Option<super::document::UniverseAccess>,
    /// A shared vault's rules, through Platform. Left out when it has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    applies_to: Option<Vec<super::document::VaultRuleEntry>>,
}

impl Exported {
    fn section(&mut self, section: &str) -> Option<&mut Vec<Ordered>> {
        Some(match section {
            "credentials" => &mut self.credentials,
            "providers" => &mut self.providers,
            "mcpServers" => &mut self.mcp_servers,
            "environmentProviders" => &mut self.environment_providers,
            "registrationKeys" => &mut self.registration_keys,
            "environments" => &mut self.environments,
            "profiles" => &mut self.profiles,
            "workspaces" => &mut self.workspaces,
            _ => return None,
        })
    }
}

/// Export the universe the connection addresses, by its UUID or handle.
pub(crate) async fn universe(
    base: &ResolvedConnection,
    universe: &str,
    files: FilesExport<'_>,
) -> Result<Exported> {
    // The handle is the universe's name in a document; the UUID never is.
    let probe = connect(base, Some(universe)).await?;
    if probe.universe_id.is_none() {
        bail!("universe {universe} does not exist");
    }
    let read = probe
        .call(
            "deployment/universes/read",
            json!({ "universe": probe.universe_id }),
        )
        .await?;
    let handle = read["universe"]["handle"]
        .as_str()
        .context("the universe has no handle")?
        .to_owned();
    let mut exported = Exported {
        schema_version: SCHEMA_VERSION,
        kind: Some(Kind::Universe),
        handle: Some(handle),
        configuration: api::UniverseConfiguration {
            display_name: read["universe"]["displayName"].as_str().map(str::to_owned),
            metadata: read["universe"]
                .get("metadata")
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()?,
            protected: read["universe"]
                .get("protected")
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()?,
        },
        ..Exported::default()
    };
    read_sections(&probe, &universe_resources(), &mut exported).await?;
    let universe_id = probe.universe_id.clone().unwrap_or_default();
    let read = probe.vault_list().await.context("read vaults")?;
    let shared = shared_vaults(&read);
    // Through Platform a universe declares only the offered vaults it
    // chose; its required vaults follow the vault rules.
    let vaults = if base.is_platform() {
        super::platform::chosen_vaults(
            &super::platform::universe_vault_entries(&probe, &universe_id)
                .await
                .context("read vaults")?,
        )
    } else {
        shared.iter().map(|(_, handle)| handle.clone()).collect()
    };
    if !vaults.is_empty() {
        exported.vaults = Some(vaults);
    }
    name_reference_vaults(&mut exported, &universe_id, &shared.into_iter().collect());
    if base.is_platform() {
        let (organization, access) = super::platform::export_universe(&probe).await?;
        exported.organization = organization;
        exported.access = access;
        // Through Platform a universe declares only the offered providers
        // it chose.
        exported.environment_providers = super::environment_providers::chosen(&probe, &universe_id)
            .await
            .context("read environmentProviders")?
            .into_iter()
            .map(|id| Ordered::new("providerId", json!({ "providerId": id })))
            .collect();
        let templates = super::templates::read_universe_templates(&probe, &universe_id)
            .await
            .context("read templates")?;
        leave_out_owned(&mut exported, &templates);
        let chosen = templates.chosen_handles();
        exported.templates = (!chosen.is_empty()).then_some(chosen);
        let document = super::platform::call(
            &probe,
            "platform/universes/document/read",
            json!({ "universe": universe_id }),
        )
        .await
        .context("read the universe document")?;
        exported.starter = (document["document"]["starter"] == true).then_some(true);
        attach_document_contents(
            &mut exported,
            &document["document"]["content"]["workspaces"],
        );
        // A universe document's snapshots are in the universe itself.
        export_workspace_files(&probe.api, &mut exported.workspaces, files).await?;
    }
    Ok(exported)
}

/// The workspaces the universe document declares are exported with their
/// `contents`, and a managed one with its files: inline as an older
/// document stored them, or as the snapshot that holds them, which
/// `export_workspace_files` then writes to disk. Without them, applying the
/// export would turn a managed workspace into an open one. An open
/// workspace's files belong to the universe, and its seed files are not
/// exported.
fn attach_document_contents(exported: &mut Exported, declared: &Value) {
    for workspace in declared.as_array().into_iter().flatten() {
        let Some(entry) = exported
            .workspaces
            .iter_mut()
            .find(|entry| entry.value["workspaceId"] == workspace["workspaceId"])
        else {
            continue;
        };
        let Some(contents) = workspace
            .get("contents")
            .filter(|contents| contents.is_string())
        else {
            continue;
        };
        entry.value["contents"] = contents.clone();
        if contents != "managed" {
            continue;
        }
        if let Some(files) = workspace
            .get("files")
            .filter(|files| files.as_array().is_some_and(|files| !files.is_empty()))
        {
            entry.value["files"] = files.clone();
        } else if let Some(snapshot) = workspace
            .get("snapshotRef")
            .filter(|value| value.is_string())
        {
            entry.value["snapshotRef"] = snapshot.clone();
        }
    }
}

/// Where an export writes the files of workspaces kept as snapshots: one
/// folder per workspace under `files_dir`, named from the document, which
/// is written in `document_dir`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FilesExport<'a> {
    pub files_dir: Option<&'a Path>,
    pub document_dir: &'a Path,
}

/// Replace each exported workspace's `snapshotRef` with its files: the
/// snapshot, read through `api`, is written to `<files_dir>/<workspace id>`,
/// and each top-level file or folder in it is declared with `from`.
/// Applying the export makes the same snapshot again. A workspace's folder
/// must be absent or empty, so that nothing left from before is applied.
pub(crate) async fn export_workspace_files(
    api: &(impl crate::vfs_transfer::CasVfsApi + Sync),
    workspaces: &mut [Ordered],
    files: FilesExport<'_>,
) -> Result<()> {
    for entry in workspaces {
        let Some(snapshot) = entry
            .value
            .as_object_mut()
            .and_then(|value| value.remove("snapshotRef"))
        else {
            continue;
        };
        let snapshot = snapshot.as_str().context("a snapshot reference is text")?;
        let id = entry.value["workspaceId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let files_dir = files.files_dir.with_context(|| {
            format!(
                "the workspace {id} holds files; name a directory to write them to with --files-dir"
            )
        })?;
        let folder = files_dir.join(&id);
        if std::fs::read_dir(&folder).is_ok_and(|mut entries| entries.next().is_some()) {
            bail!(
                "{} is not empty; remove it, or name another directory with --files-dir",
                folder.display()
            );
        }
        crate::vfs_transfer::materialize_snapshot(api, snapshot, &folder, false)
            .await
            .with_context(|| {
                format!("write the files of workspace {id} to {}", folder.display())
            })?;
        let mut names: Vec<_> = std::fs::read_dir(&folder)
            .with_context(|| format!("read {}", folder.display()))?
            .map(|item| item.map(|item| item.file_name()))
            .collect::<std::io::Result<_>>()?;
        names.sort();
        let declared: Vec<Value> = names
            .into_iter()
            .map(|name| {
                let path = name.to_string_lossy().into_owned();
                json!({ "path": path, "from": include_path(&folder.join(&name), files.document_dir) })
            })
            .collect();
        if !declared.is_empty() {
            entry.value["files"] = Value::Array(declared);
        }
    }
    Ok(())
}

/// What a template owns is the template's to declare: the export leaves it
/// out, so applying the export never manages it. What the universe document
/// manages is the document's own and is exported.
fn leave_out_owned(exported: &mut Exported, templates: &super::templates::UniverseTemplates) {
    exported
        .model_defaults
        .retain(|slot, _| templates.owner("modelDefaults", slot).is_none());
    for section in ["credentials", "mcpServers", "profiles"] {
        if let Some(entries) = exported.section(section) {
            entries.retain(|entry| {
                entry.value[entry.first]
                    .as_str()
                    .is_none_or(|id| templates.owner(section, id).is_none())
            });
        }
    }
}

/// Export the shared vault with this handle or UUID. Through Platform the
/// document also says where the vault applies.
pub(crate) async fn vault(base: &ResolvedConnection, vault: &str) -> Result<Exported> {
    let read = crate::api_client::HttpAgentApi::with_connection(base.clone())
        .request::<Value, Value>("deployment/vaults/read", json!({ "vault": vault }))
        .await
        .map_err(|error| anyhow::anyhow!("vault {vault}: {error}"))?;
    let view = &read["vault"];
    let handle = view["handle"]
        .as_str()
        .context("the vault has no handle")?
        .to_owned();
    let vault_id = view["vaultId"]
        .as_str()
        .context("server did not return the vault UUID")?
        .to_owned();
    let metadata: BTreeMap<String, String> = view
        .get("metadata")
        .map(|metadata| serde_json::from_value(metadata.clone()))
        .transpose()?
        .unwrap_or_default();
    let mut exported = Exported {
        schema_version: SCHEMA_VERSION,
        kind: Some(Kind::Vault),
        configuration: api::UniverseConfiguration {
            display_name: view["displayName"].as_str().map(str::to_owned),
            metadata: (!metadata.is_empty()).then_some(metadata),
            protected: None,
        },
        ..Exported::default()
    };
    let target = Target::for_vault(base.clone(), &handle, Some(vault_id.clone()));
    exported.handle = Some(handle);
    read_sections(&target, &vault_resources(), &mut exported).await?;
    if base.is_platform() {
        let rules = super::platform::export_vault_rules(&target, &vault_id)
            .await
            .context("read appliesTo")?;
        exported.applies_to = (!rules.is_empty()).then_some(rules);
    }
    Ok(exported)
}

/// The shared vaults of a universe's vault list, as (UUID, handle), in
/// lookup order.
fn shared_vaults(read: &Value) -> Vec<(String, String)> {
    read["vaults"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|vault| vault["own"] != json!(true))
        .filter_map(|vault| {
            let id = vault["vaultId"].as_str()?.to_owned();
            let handle = vault["handle"].as_str().unwrap_or(&id).to_owned();
            Some((id, handle))
        })
        .collect()
}

/// Reads name the vault of every reference by UUID. A document is portable:
/// a reference to the universe's own vault leaves the vault out, and one to
/// a shared vault names it by handle.
fn name_reference_vaults(
    exported: &mut Exported,
    universe_id: &str,
    handles: &BTreeMap<String, String>,
) {
    let name = |reference: &mut Value| {
        let Some(fields) = reference.as_object_mut() else {
            return;
        };
        match fields.get("vault").and_then(Value::as_str) {
            Some(vault) if vault == universe_id => {
                fields.remove("vault");
            }
            Some(vault) => {
                if let Some(handle) = handles.get(vault) {
                    fields.insert("vault".to_owned(), json!(handle));
                }
            }
            None => {}
        }
    };
    for server in &mut exported.mcp_servers {
        if let Some(credential) = server.value.get_mut("credential") {
            name(credential);
        }
        for header in server
            .value
            .get_mut("headers")
            .and_then(Value::as_object_mut)
            .into_iter()
            .flat_map(|headers| headers.values_mut())
        {
            name(header);
        }
    }
    for environment in &mut exported.environments {
        for binding in environment
            .value
            .get_mut("credentials")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if let Some(source) = binding.get_mut("source") {
                name(source);
            }
        }
    }
}

async fn read_sections(
    target: &Target,
    resources: &[Box<dyn Resource>],
    exported: &mut Exported,
) -> Result<()> {
    let mut environment_ids = Vec::new();
    for resource in resources {
        let section = resource.section();
        if resource.owns_scope() {
            continue;
        }
        let live = resource
            .read(target, &Wanted::all())
            .await
            .with_context(|| format!("read {section}"))?;
        let entries: Vec<(String, Value)> = live
            .iter()
            .filter(|(_, live)| live.exportable)
            .map(|(id, live)| {
                (
                    id.clone(),
                    export_entry(resource.as_ref(), target, id, live),
                )
            })
            .collect();
        match section {
            "modelDefaults" => {
                for (slot, entry) in entries {
                    exported.model_defaults.insert(slot, entry["model"].clone());
                }
            }
            "environments" => {
                environment_ids = entries.iter().map(|(id, _)| id.clone()).collect();
                exported.environments = ordered(resource.as_ref(), entries);
            }
            _ => {
                if let Some(target_section) = exported.section(section) {
                    *target_section = ordered(resource.as_ref(), entries);
                }
            }
        }
    }
    if !environment_ids.is_empty() {
        attach_credentials(target, environment_ids, &mut exported.environments).await?;
    }
    Ok(())
}

/// List the credential bindings of each exported environment under it.
///
/// A binding the runtime would refuse to write is left out, so the exported
/// document can be applied: `diff` and `apply` refuse a whole document that
/// declares one.
async fn attach_credentials(
    target: &Target,
    environment_ids: Vec<String>,
    environments: &mut [Ordered],
) -> Result<()> {
    let bindings = EnvironmentCredentials
        .read(target, &Wanted::only(environment_ids))
        .await
        .context("read environment credentials")?;
    // Read only when a binding names a provider's credential.
    let provider_kinds = if bindings
        .values()
        .any(|binding| binding.entry["source"]["providerId"].is_string())
    {
        provider_kinds(target).await?
    } else {
        BTreeMap::new()
    };
    for environment in environments {
        let Some(id) = environment.value["environmentId"].as_str() else {
            continue;
        };
        let credentials: Vec<Value> = bindings
            .values()
            .filter(|binding| binding.exportable && binding.entry["environmentId"] == json!(id))
            .filter(|binding| declarable_source(&binding.entry["source"], &provider_kinds))
            .map(|binding| {
                json!({ "envName": binding.entry["envName"], "source": binding.entry["source"] })
            })
            .collect();
        if !credentials.is_empty() {
            environment.value["credentials"] = json!(credentials);
        }
    }
    Ok(())
}

/// The kind of every provider, by id.
async fn provider_kinds(target: &Target) -> Result<BTreeMap<String, String>> {
    let response = target
        .call("providers/list", json!({}))
        .await
        .context("read providers")?;
    Ok(response["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|provider| {
            Some((
                provider["providerId"].as_str()?.to_owned(),
                provider["providerKind"].as_str()?.to_owned(),
            ))
        })
        .collect())
}

/// Whether a document may declare a binding with this source. The one
/// provider credential that can be bound is a model provider's API key. A
/// binding to any other provider's credential can only be left over from
/// before that rule; the runtime refuses it when it is resolved, and it is
/// state to remove, not configuration to carry into a document.
fn declarable_source(source: &Value, provider_kinds: &BTreeMap<String, String>) -> bool {
    match source["providerId"].as_str() {
        Some(provider_id) => provider_kinds
            .get(provider_id)
            .is_none_or(|kind| kind == "modelApiKey"),
        None => true,
    }
}

fn ordered(resource: &dyn Resource, entries: Vec<(String, Value)>) -> Vec<Ordered> {
    entries
        .into_iter()
        .map(|(_, value)| Ordered {
            first: resource.id_field(),
            value,
        })
        .collect()
}

/// The entry that declares a resource as it is: without the defaults, and
/// with a placeholder for where its secret comes from.
fn export_entry(resource: &dyn Resource, target: &Target, id: &str, live: &Live) -> Value {
    let mut entry = minimize(resource, target, resource.export_entry(live));
    if let Some(field) = resource.secret_field()
        && live.has_secret
        && let Some(fields) = entry.as_object_mut()
    {
        fields.insert(
            source_field(field),
            json!(placeholder_source(&format!(
                "{id}{}",
                secret_suffix(resource.section())
            ))),
        );
    }
    entry
}

/// Keeps the placeholder names of different kinds of secret apart.
fn secret_suffix(section: &str) -> &'static str {
    match section {
        "providers" => "_credential",
        "registrationKeys" => "_registration_key",
        _ => "",
    }
}

/// Drop every top-level field whose removal leaves the normal form
/// unchanged: it holds the default the server applies anyway.
pub(super) fn minimize(resource: &dyn Resource, target: &Target, entry: Value) -> Value {
    let Some(fields) = entry.as_object() else {
        return entry;
    };
    let mut minimal = entry.clone();
    for field in fields.keys() {
        if field == resource.id_field() {
            continue;
        }
        let mut candidate = minimal.clone();
        if let Some(candidate_fields) = candidate.as_object_mut() {
            candidate_fields.remove(field);
        }
        let input_default = resource
            .normalize(candidate.clone())
            .is_ok_and(|normal| normal == entry);
        let server_default = resource.server_filled().contains(&field.as_str())
            && resource.server_default_in(target, field).as_ref() == entry.get(field);
        if input_default || server_default {
            minimal = candidate;
        }
    }
    minimal
}

/// Write each profile to a file of its own and include it from the document.
pub(crate) fn split_profiles(
    exported: &mut Exported,
    profiles_dir: &Path,
    document_dir: &Path,
) -> Result<()> {
    std::fs::create_dir_all(profiles_dir)
        .with_context(|| format!("create {}", profiles_dir.display()))?;
    for profile in &mut exported.profiles {
        let Some(id) = profile.value["profileId"].as_str().map(str::to_owned) else {
            continue;
        };
        let file = profiles_dir.join(format!("{id}.json"));
        std::fs::write(&file, Format::Json.render(&*profile)?)
            .with_context(|| format!("write {}", file.display()))?;
        profile.value = json!({ "file": include_path(&file, document_dir) });
    }
    Ok(())
}

/// The path an include names: relative to the document when the file lies
/// below the document's directory, absolute otherwise.
fn include_path(file: &Path, document_dir: &Path) -> PathBuf {
    let absolute = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let file = absolute(file);
    match file.strip_prefix(absolute(document_dir)) {
        Ok(relative) => relative.to_path_buf(),
        Err(_) => file,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::resources::{Credentials, McpServers, Providers, RegistrationKeys};

    fn universe() -> Target {
        Target::new(
            crate::api_client::HttpAgentApi::with_connection(Default::default()),
            Some("00000000-0000-0000-0000-000000000001".to_owned()),
            false,
        )
    }

    #[test]
    fn bindable_is_exported_only_where_it_differs_from_its_vaults_default() {
        let live = |bindable: bool| Live {
            entry: Providers
                .normalize(json!({
                    "providerId": "model:openai",
                    "config": { "type": "modelApiKey" },
                    "bindable": bindable,
                }))
                .unwrap(),
            exportable: true,
            ..Live::default()
        };
        let shared = Target::for_vault(Default::default(), "research-shared", None);
        assert!(
            export_entry(&Providers, &universe(), "model:openai", &live(true))
                .get("bindable")
                .is_none()
        );
        assert_eq!(
            export_entry(&Providers, &universe(), "model:openai", &live(false))["bindable"],
            false
        );
        assert!(
            export_entry(&Providers, &shared, "model:openai", &live(false))
                .get("bindable")
                .is_none()
        );
        assert_eq!(
            export_entry(&Providers, &shared, "model:openai", &live(true))["bindable"],
            true
        );
    }

    #[test]
    fn a_credential_without_a_secret_is_exported_without_a_secret_source() {
        let live = |has_secret: bool| Live {
            entry: Credentials
                .normalize(json!({ "credentialId": "tracker-token", "displayName": "Tracker" }))
                .unwrap(),
            has_secret,
            exportable: true,
            ..Live::default()
        };
        // Applying the export keeps it without a secret.
        assert_eq!(
            export_entry(&Credentials, &universe(), "tracker-token", &live(false)),
            json!({ "credentialId": "tracker-token", "displayName": "Tracker" })
        );
        // One with a secret names where it comes from.
        assert_eq!(
            export_entry(&Credentials, &universe(), "tracker-token", &live(true))["secretFrom"],
            json!({ "env": "TRACKER_TOKEN" })
        );
    }

    #[test]
    fn a_model_provider_without_its_key_is_exported_without_a_credential_source() {
        let live = |has_secret: bool| Live {
            entry: Providers
                .normalize(
                    json!({ "providerId": "model:openai", "config": { "type": "modelApiKey" } }),
                )
                .unwrap(),
            has_secret,
            exportable: true,
            ..Live::default()
        };
        // Applying the export keeps it without a key.
        assert_eq!(
            export_entry(&Providers, &universe(), "model:openai", &live(false)),
            json!({ "providerId": "model:openai", "config": { "type": "modelApiKey" } })
        );
        // One with a key names where it comes from.
        assert!(
            export_entry(&Providers, &universe(), "model:openai", &live(true))
                .get("secretFrom")
                .is_some()
        );
    }

    #[test]
    fn an_exported_entry_states_only_what_differs_from_the_defaults() {
        let live = Live {
            entry: McpServers
                .normalize(json!({
                    "serverId": "tracker",
                    "serverUrl": "https://tracker.example.com/mcp",
                    "defaultServerLabel": "tracker",
                    "allowPrivateNetwork": true,
                }))
                .unwrap(),
            exportable: true,
            ..Live::default()
        };
        assert_eq!(
            export_entry(&McpServers, &universe(), "tracker", &live),
            json!({
                "serverId": "tracker",
                "serverUrl": "https://tracker.example.com/mcp",
                "defaultServerLabel": "tracker",
                "allowPrivateNetwork": true,
            })
        );
    }

    #[test]
    fn an_exported_secret_is_a_placeholder_source_named_after_the_resource() {
        let live = Live {
            entry: RegistrationKeys
                .normalize(json!({
                    "registrationKeyId": "ci-runners",
                    "displayName": "CI runners",
                    "identityMode": "persistent",
                }))
                .unwrap(),
            has_secret: true,
            exportable: true,
            ..Live::default()
        };
        let mut live = live;
        // What the server filled in is left out again; a value someone
        // chose is kept.
        live.entry["ephemeralDisconnectGraceMs"] = json!(300_000);
        let entry = export_entry(&RegistrationKeys, &universe(), "ci-runners", &live);
        assert!(entry.get("ephemeralDisconnectGraceMs").is_none());
        live.entry["ephemeralDisconnectGraceMs"] = json!(60_000);
        assert_eq!(
            export_entry(&RegistrationKeys, &universe(), "ci-runners", &live)["ephemeralDisconnectGraceMs"],
            60_000
        );
        assert_eq!(
            entry["secretFrom"],
            json!({ "env": "CI_RUNNERS_REGISTRATION_KEY" })
        );
        assert!(entry.get("secret").is_none());
    }

    #[test]
    fn a_binding_the_runtime_would_refuse_is_not_exported() {
        let kinds = BTreeMap::from([
            ("model:openai".to_owned(), "modelApiKey".to_owned()),
            ("github:app".to_owned(), "gitHubApp".to_owned()),
            ("model:router".to_owned(), "modelEndpoint".to_owned()),
        ]);
        let provider = |id: &str| json!({ "type": "providerKey", "providerId": id });

        assert!(declarable_source(&provider("model:openai"), &kinds));
        // Left over from before only a model provider's key could be bound.
        assert!(!declarable_source(&provider("github:app"), &kinds));
        assert!(!declarable_source(&provider("model:router"), &kinds));
        // A provider the list does not name is not judged here.
        assert!(declarable_source(&provider("unknown"), &kinds));
        // A credential is bound by id, whatever provider issued it.
        assert!(declarable_source(
            &json!({ "type": "credential", "credentialId": "repo-token" }),
            &kinds
        ));
    }

    #[test]
    fn a_reference_names_a_shared_vault_by_handle_and_leaves_the_own_vault_out() {
        let own = "00000000-0000-0000-0000-000000000001";
        let shared = "00000000-0000-0000-0000-0000000000aa";
        let mut exported = Exported {
            mcp_servers: vec![Ordered {
                first: "serverId",
                value: json!({
                    "serverId": "tracker",
                    "credential": { "type": "credential", "credentialId": "own-token", "vault": own },
                    "headers": {
                        "x-api-key": { "type": "credential", "credentialId": "tracker-token", "vault": shared },
                        "x-tenant": { "type": "literal", "value": "acme" },
                    },
                }),
            }],
            environments: vec![Ordered {
                first: "environmentId",
                value: json!({
                    "environmentId": "build-box",
                    "credentials": [
                        { "envName": "OPENAI_API_KEY", "source": { "type": "providerKey", "providerId": "model:openai", "vault": shared } },
                        { "envName": "UNKNOWN", "source": { "type": "credential", "credentialId": "g", "vault": "elsewhere" } },
                    ],
                }),
            }],
            ..Exported::default()
        };
        let read = json!({ "vaults": [
            { "vaultId": own, "position": 0, "own": true },
            { "vaultId": shared, "position": 1, "own": false, "handle": "research-shared" },
        ]});
        let shared_vaults = shared_vaults(&read);
        assert_eq!(
            shared_vaults,
            [(shared.to_owned(), "research-shared".to_owned())]
        );
        name_reference_vaults(&mut exported, own, &shared_vaults.into_iter().collect());
        let server = &exported.mcp_servers[0].value;
        assert!(server["credential"].get("vault").is_none(), "{server}");
        assert_eq!(server["headers"]["x-api-key"]["vault"], "research-shared");
        assert!(server["headers"]["x-tenant"].get("vault").is_none());
        let bindings = &exported.environments[0].value["credentials"];
        assert_eq!(bindings[0]["source"]["vault"], "research-shared");
        // A vault the list does not name keeps its UUID.
        assert_eq!(bindings[1]["source"]["vault"], "elsewhere");
    }

    #[test]
    fn an_exported_vault_document_has_its_kind_and_no_universe_fields() {
        let exported = Exported {
            schema_version: SCHEMA_VERSION,
            kind: Some(Kind::Vault),
            handle: Some("research-shared".to_owned()),
            configuration: api::UniverseConfiguration {
                display_name: Some("Research shared".to_owned()),
                metadata: None,
                protected: None,
            },
            credentials: vec![Ordered {
                first: "credentialId",
                value: json!({ "credentialId": "tracker-token", "audience": "https://tracker.example.com" }),
            }],
            applies_to: Some(
                crate::config::platform::rule_entries(&json!([
                    { "vaultId": "v", "scope": "organization", "organizationId": "org-r", "organizationHandle": "research", "mode": "offered", "position": 0 },
                ]))
                .unwrap(),
            ),
            ..Exported::default()
        };
        let value = serde_json::to_value(&exported).unwrap();
        assert_eq!(value["kind"], "vault");
        assert_eq!(value["handle"], "research-shared");
        assert_eq!(value["displayName"], "Research shared");
        assert_eq!(
            value["appliesTo"],
            json!([{ "scope": "organization", "organization": "research", "mode": "offered" }])
        );
        assert!(value.get("vaults").is_none());
        assert!(value.get("protected").is_none(), "{value}");
        // What export writes, the document loader reads.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("vault.yaml");
        std::fs::write(&path, Format::Yaml.render(&exported).unwrap()).unwrap();
        let loaded = crate::config::document::load(&[path]).unwrap();
        assert_eq!(loaded[0].subject(), "vault research-shared");
        let crate::config::document::Document::Vault(vault) = &loaded[0].document else {
            panic!("a vault document");
        };
        assert_eq!(vault.applies_to.as_ref().map(Vec::len), Some(1));
    }

    #[test]
    fn workspaces_carry_their_contents_and_the_files_of_a_managed_one() {
        let mut exported = Exported {
            schema_version: SCHEMA_VERSION,
            kind: Some(Kind::Universe),
            handle: Some("research".to_owned()),
            workspaces: vec![
                Ordered::new(
                    "workspaceId",
                    json!({ "workspaceId": "docs", "displayName": "Docs" }),
                ),
                Ordered::new("workspaceId", json!({ "workspaceId": "notes" })),
                Ordered::new("workspaceId", json!({ "workspaceId": "scratch" })),
            ],
            ..Exported::default()
        };
        attach_document_contents(
            &mut exported,
            &json!([
                { "workspaceId": "docs", "contents": "managed", "files": [
                    { "path": "guide.md", "content": "Guide\n" },
                    { "path": "bin", "directory": [{ "path": "run.sh", "contentBase64": "IyE=", "executable": true }] },
                ] },
                { "workspaceId": "notes", "contents": "open", "files": [{ "path": "README.md", "content": "seed" }] },
                { "workspaceId": "scratch", "files": [{ "path": "seed.md", "content": "seed" }] },
                { "workspaceId": "gone", "contents": "managed", "files": [{ "path": "a.txt", "content": "a" }] },
            ]),
        );
        let value = serde_json::to_value(&exported).unwrap();
        assert_eq!(value["workspaces"][0]["contents"], "managed");
        assert_eq!(value["workspaces"][0]["files"][0]["path"], "guide.md");
        assert_eq!(
            value["workspaces"][0]["files"][1]["directory"][0]["executable"],
            true
        );
        // An open workspace's files are the universe's: the seed files stay out.
        assert_eq!(
            value["workspaces"][1],
            json!({ "workspaceId": "notes", "contents": "open" })
        );
        assert_eq!(value["workspaces"][2], json!({ "workspaceId": "scratch" }));
        assert_eq!(value["workspaces"].as_array().map(Vec::len), Some(3));
        // What export writes, the document loader reads.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("universe.yaml");
        std::fs::write(&path, Format::Yaml.render(&exported).unwrap()).unwrap();
        let loaded = crate::config::document::load(&[path]).unwrap();
        assert_eq!(loaded[0].subject(), "universe research");
    }

    /// Files on disk become a snapshot, uploaded and committed; exported,
    /// the snapshot is written back to disk and declared with `from`, and
    /// read again it makes the same snapshot.
    #[tokio::test(flavor = "current_thread")]
    async fn workspace_files_go_up_as_a_snapshot_and_come_back_as_the_same_files() {
        use crate::config::workspaces::{snapshot_workspaces, upload_snapshot};
        use crate::vfs_transfer::tests::FakeCasVfsApi;
        let source = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(source.path().join("skill/scripts")).unwrap();
        std::fs::write(source.path().join("skill/SKILL.md"), "# Skill\n").unwrap();
        std::fs::write(source.path().join("skill/scripts/run.sh"), "echo\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                source.path().join("skill/scripts/run.sh"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        std::fs::write(source.path().join("archive.zip"), vec![9u8; 512 * 1024]).unwrap();
        let declared: crate::config::document::WorkspaceEntry = serde_yaml::from_str(
            "workspaceId: kit\ncontents: managed\nfiles:\n  - { path: .agents/skills/review, from: skill }\n  - { path: assets/archive.zip, from: archive.zip }\n  - { path: README.md, content: Kit. }\n",
        )
        .unwrap();
        let (stored, snapshots) =
            snapshot_workspaces("template t", std::slice::from_ref(&declared), source.path())
                .unwrap();
        let api = FakeCasVfsApi::new([]);
        upload_snapshot(&api, &snapshots[0]).await.unwrap();
        let reference = stored[0]["snapshotRef"].clone();
        assert!(
            api.snapshots
                .lock()
                .unwrap()
                .contains_key(reference.as_str().unwrap())
        );
        // Uploaded again, nothing is sent: every blob is there.
        let sent = api.put_batches.lock().unwrap().len() + api.streamed.lock().unwrap().len();
        upload_snapshot(&api, &snapshots[0]).await.unwrap();
        assert_eq!(
            api.put_batches.lock().unwrap().len() + api.streamed.lock().unwrap().len(),
            sent
        );

        let output = tempfile::tempdir().unwrap();
        let files_dir = output.path().join("files");
        let mut workspaces = vec![
            Ordered::new("workspaceId", stored[0].clone()),
            Ordered::new("workspaceId", json!({ "workspaceId": "scratch" })),
        ];
        let files = FilesExport {
            files_dir: Some(&files_dir),
            document_dir: output.path(),
        };
        export_workspace_files(&api, &mut workspaces, files)
            .await
            .unwrap();
        assert!(workspaces[0].value.get("snapshotRef").is_none());
        assert_eq!(
            workspaces[0].value["files"],
            json!([
                { "path": ".agents", "from": "files/kit/.agents" },
                { "path": "README.md", "from": "files/kit/README.md" },
                { "path": "assets", "from": "files/kit/assets" },
            ])
        );
        assert_eq!(workspaces[1].value, json!({ "workspaceId": "scratch" }));
        let exported: crate::config::document::WorkspaceEntry =
            serde_json::from_value(workspaces[0].value.clone()).unwrap();
        let (again, _) = snapshot_workspaces("template t", &[exported], output.path()).unwrap();
        assert_eq!(again[0]["snapshotRef"], reference);

        // A folder that holds something already is not written over.
        let mut twice = vec![Ordered::new("workspaceId", stored[0].clone())];
        let error = format!(
            "{:#}",
            export_workspace_files(&api, &mut twice, files)
                .await
                .unwrap_err()
        );
        assert!(error.contains("is not empty"), "{error}");
        // Without a directory to write to, the export says how to give one.
        let mut without = vec![Ordered::new("workspaceId", stored[0].clone())];
        let error = format!(
            "{:#}",
            export_workspace_files(
                &api,
                &mut without,
                FilesExport {
                    files_dir: None,
                    document_dir: output.path()
                }
            )
            .await
            .unwrap_err()
        );
        assert!(error.contains("--files-dir"), "{error}");
    }

    #[test]
    fn an_entry_is_written_with_its_id_first() {
        let entry = Ordered {
            first: "serverId",
            value: json!({ "allowPrivateNetwork": true, "serverId": "tracker", "serverUrl": "u" }),
        };
        assert_eq!(
            serde_json::to_string(&entry).unwrap(),
            r#"{"serverId":"tracker","allowPrivateNetwork":true,"serverUrl":"u"}"#
        );
        assert!(
            serde_yaml::to_string(&entry)
                .unwrap()
                .starts_with("serverId: tracker\n")
        );
    }

    #[test]
    fn profiles_can_be_written_to_files_and_included() {
        let directory = tempfile::tempdir().unwrap();
        let mut exported = Exported {
            profiles: vec![Ordered {
                first: "profileId",
                value: json!({ "profileId": "reviewer", "displayName": "Reviewer" }),
            }],
            ..Exported::default()
        };
        split_profiles(
            &mut exported,
            &directory.path().join("profiles"),
            directory.path(),
        )
        .unwrap();
        assert_eq!(
            exported.profiles[0].value,
            json!({ "file": "profiles/reviewer.json" })
        );
        let written: Value = serde_json::from_str(
            &std::fs::read_to_string(directory.path().join("profiles/reviewer.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(written["displayName"], "Reviewer");
    }
}
