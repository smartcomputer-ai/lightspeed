//! The resources a document can hold: for each section, how an entry is
//! checked, how the current state is read in the same shape, and which
//! method writes it.
//!
//! Entries stay JSON. An entry is checked by decoding it into the API's own
//! input type and encoding it again, which rejects unknown fields and fills
//! in the defaults the server would. The current state is brought into the
//! same form from its read view, so the two can be compared field by field.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

use crate::api_client::HttpAgentApi;

/// What a document addresses: one universe, one shared vault, or the
/// deployment.
pub(crate) struct Target {
    pub api: HttpAgentApi,
    /// The universe's UUID. `None` for the deployment, for a shared vault,
    /// and for a universe that does not exist yet.
    pub universe_id: Option<String>,
    pub deployment: bool,
    /// The handle of the shared vault a vault document addresses.
    pub vault: Option<String>,
    /// That vault's UUID. `None` until the vault exists.
    pub vault_id: Option<String>,
    /// The UUIDs of the shared vaults a universe uses, by handle, as far as
    /// they are known: a reference that names its vault by handle is
    /// compared with what a read returns, which names it by UUID.
    pub vault_ids: BTreeMap<String, String>,
}

impl Target {
    /// A target that addresses one universe, or the deployment when
    /// `universe_id` is `None` and `deployment` is set.
    pub(crate) fn new(api: HttpAgentApi, universe_id: Option<String>, deployment: bool) -> Self {
        Self {
            api,
            universe_id,
            deployment,
            vault: None,
            vault_id: None,
            vault_ids: BTreeMap::new(),
        }
    }

    /// A target that addresses a shared vault: its credential requests go to
    /// the vault. `vault_id` is `None` for a vault that does not exist yet,
    /// which has no state.
    pub(crate) fn for_vault(
        connection: crate::connection::ResolvedConnection,
        handle: &str,
        vault_id: Option<String>,
    ) -> Self {
        let address = vault_id.clone().unwrap_or_else(|| handle.to_owned());
        Self {
            api: HttpAgentApi::with_connection(connection).in_vault(Some(address)),
            universe_id: None,
            deployment: false,
            vault: Some(handle.to_owned()),
            vault_id,
            vault_ids: BTreeMap::new(),
        }
    }

    /// Pin all subsequent requests to the resolved resource, even if its handle
    /// is renamed or reused while reconciliation is in progress.
    pub(crate) fn select_universe(&mut self, universe_id: String) {
        let connection = crate::connection::ResolvedConnection {
            universe: Some(universe_id.clone()),
            ..self.api.connection().clone()
        };
        self.api = HttpAgentApi::with_connection(connection);
        self.universe_id = Some(universe_id);
    }

    /// Pin the credential requests of a vault target to the vault's UUID.
    pub(crate) fn select_vault(&mut self, vault_id: String) {
        self.api = HttpAgentApi::with_connection(self.api.connection().clone())
            .in_vault(Some(vault_id.clone()));
        self.vault_id = Some(vault_id);
    }

    /// Whether there is anything to read: a universe or vault that does not
    /// exist yet has no state.
    pub(crate) fn exists(&self) -> bool {
        self.deployment || self.universe_id.is_some() || self.vault_id.is_some()
    }

    /// Whether the target is a shared vault rather than a universe's own.
    pub(crate) fn is_shared_vault(&self) -> bool {
        self.vault.is_some()
    }

    /// The `bindable` setting a model API key provider has when its entry
    /// leaves it out: allowed in a universe's own vault, refused in a
    /// shared one.
    pub(crate) fn bindable_default(&self) -> bool {
        !self.is_shared_vault()
    }

    /// A reference's vault named as a read names it: by UUID.
    fn vault_by_id(&self, reference: &mut Value) {
        if let Some(id) = reference
            .get("vault")
            .and_then(Value::as_str)
            .and_then(|vault| self.vault_ids.get(vault))
        {
            reference["vault"] = json!(id);
        }
    }

    pub(crate) async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.api
            .request::<Value, Value>(method, params)
            .await
            .map_err(|error| anyhow!("{method}: {error}"))
    }

    /// The universe's vaults in lookup order, with what each holds, as
    /// `vaults/list` returns them.
    pub(crate) async fn vault_list(&self) -> Result<Value> {
        let connection = crate::connection::ResolvedConnection {
            universe: Some(self.universe_id()?.to_owned()),
            ..self.api.connection().clone()
        };
        HttpAgentApi::with_connection(connection)
            .request::<Value, Value>(api::METHOD_VAULTS_LIST, json!({}))
            .await
            .map_err(|error| anyhow!("{}: {error}", api::METHOD_VAULTS_LIST))
    }

    pub(crate) fn universe_id(&self) -> Result<&str> {
        self.universe_id
            .as_deref()
            .context("the universe does not exist yet")
    }
}

/// A resource as it is now, in the form of a document entry.
#[derive(Clone, Debug, Default)]
pub(crate) struct Live {
    /// The entry that would declare the resource as it is, without a secret.
    pub entry: Value,
    /// The revision to guard a replacement with, where the resource has one.
    pub revision: Option<u64>,
    /// The first characters of a key's secret.
    pub key_prefix: Option<String>,
    /// Whether a secret is stored for it, so `export` names a source.
    pub has_secret: bool,
    /// Why this resource cannot be declared under its id, when it cannot.
    pub blocked: Option<String>,
    /// Whether `export` writes it. State, and resources that cannot be
    /// declared, are left out.
    pub exportable: bool,
}

/// Which resources a read is for. Sections that read one resource per call
/// look only at these.
#[derive(Clone, Debug, Default)]
pub(crate) struct Wanted {
    /// `None` reads everything, as `export` does.
    pub ids: Option<BTreeSet<String>>,
}

impl Wanted {
    pub(crate) fn all() -> Self {
        Self { ids: None }
    }

    pub(crate) fn only(ids: impl IntoIterator<Item = String>) -> Self {
        Self {
            ids: Some(ids.into_iter().collect()),
        }
    }

    fn includes(&self, id: &str) -> bool {
        self.ids.as_ref().is_none_or(|ids| ids.contains(id))
    }
}

#[async_trait]
pub(crate) trait Resource: Send + Sync {
    /// The document section, as written in a file.
    fn section(&self) -> &'static str;
    /// The field that identifies an entry.
    fn id_field(&self) -> &'static str;
    /// The wire field that carries a secret. A document declares
    /// `<field>From` instead.
    fn secret_field(&self) -> Option<&'static str> {
        None
    }
    /// Whether an entry must name a secret source.
    fn secret_required(&self) -> bool {
        self.secret_field().is_some()
    }
    /// What a plan says beside creating the resource, for example that it
    /// is created without the secret the entry leaves out. `vault` is the
    /// handle of the shared vault the document addresses, if any.
    fn create_note(
        &self,
        _id: &str,
        _entry: &Value,
        _secret: Option<&str>,
        _vault: Option<&str>,
    ) -> Option<String> {
        None
    }
    /// Settings that cannot change once the resource exists.
    fn fixed_fields(&self) -> &'static [&'static str] {
        &[]
    }
    /// Fields the server fills in when an entry leaves them out. A document
    /// that omits one accepts whatever the server chose.
    fn server_filled(&self) -> &'static [&'static str] {
        &[]
    }
    /// The value the server gives a field in `server_filled` when an entry
    /// leaves it out, where that is fixed. `export` leaves such a value out.
    fn server_default(&self, _field: &str) -> Option<Value> {
        None
    }
    /// [`Resource::server_default`] where the value depends on what the
    /// document addresses.
    fn server_default_in(&self, _target: &Target, field: &str) -> Option<Value> {
        self.server_default(field)
    }
    /// The id of an entry, for sections whose id spans several fields.
    fn id_of(&self, entry: &Value) -> Option<String> {
        entry
            .get(self.id_field())
            .and_then(Value::as_str)
            .map(str::to_owned)
    }
    /// Check one document entry and bring it into normal form.
    fn normalize(&self, entry: Value) -> Result<Value>;
    /// Take over values the server filled in below the top level.
    fn adopt(&self, _entry: &mut Value, _live: &Value) {}
    /// The entry as it is compared with the current state, where what an
    /// entry states depends on what the document addresses. The entry
    /// itself is what `apply` writes.
    fn in_target(&self, _target: &Target, entry: &Value) -> Value {
        entry.clone()
    }
    /// An entry that declares the absence of the resource.
    fn declares_absence(&self, _entry: &Value) -> bool {
        false
    }
    /// Whether an existing resource missing from the document is removed.
    /// Only lists that belong to a declared resource are owned like this.
    fn owns_scope(&self) -> bool {
        false
    }
    async fn read(&self, target: &Target, wanted: &Wanted) -> Result<BTreeMap<String, Live>>;
    /// Whether the stored secret differs from the supplied one.
    async fn secret_differs(
        &self,
        _target: &Target,
        _entry: &Value,
        _secret: Option<&str>,
        _live: &Live,
    ) -> Result<bool> {
        Ok(false)
    }
    async fn write(
        &self,
        target: &Target,
        entry: &Value,
        secret: Option<&str>,
        live: Option<&Live>,
    ) -> Result<()>;
    async fn remove(&self, _target: &Target, id: &str, _live: &Live) -> Result<()> {
        bail!("{} {id} cannot be removed by apply", self.section())
    }
    /// The entry `export` writes for a resource.
    fn export_entry(&self, live: &Live) -> Value {
        live.entry.clone()
    }
    /// The JSON Schema of the input an entry is checked against. Types it
    /// refers to are collected in the generator.
    fn input_schema(&self, generator: &mut schemars::SchemaGenerator) -> Value;
    /// Fields of that input a document never holds, besides the secret.
    fn undeclared_fields(&self) -> &'static [&'static str] {
        &[]
    }
}

/// The schema of an input type itself; the types it refers to stay
/// references into the generator's definitions.
pub(crate) fn schema_of<P: schemars::JsonSchema>(
    generator: &mut schemars::SchemaGenerator,
) -> Value {
    P::json_schema(generator).to_value()
}

/// Decode an entry into the API's input type and encode it again. Unknown
/// fields are an error at every level.
fn strict<P: DeserializeOwned + Serialize>(entry: Value) -> Result<Value> {
    Ok(serde_json::to_value(decode_strict::<P>(entry)?)?)
}

fn decode_strict<P: DeserializeOwned>(entry: Value) -> Result<P> {
    let mut unknown = Vec::new();
    let typed: P = serde_ignored::deserialize(entry, |path| unknown.push(path.to_string()))
        .map_err(|error| anyhow!("{error}"))?;
    match unknown.as_slice() {
        [] => Ok(typed),
        [field] => bail!("unknown field `{field}`"),
        fields => bail!("unknown fields `{}`", fields.join("`, `")),
    }
}

/// Decode the entry of a vault resource, which never names its vault: the
/// target the document is applied to does.
fn decode_in_vault<P: DeserializeOwned>(entry: Value) -> Result<P> {
    if entry.get("vault").is_some() {
        bail!("unknown field `vault`");
    }
    decode_strict::<P>(with(entry, "vault", json!("")))
}

/// Bring a read view into the input type's form. Fields the input does not
/// have are dropped.
fn from_view<P: DeserializeOwned + Serialize>(view: Value) -> Result<Value> {
    let typed: P = serde_json::from_value(view)?;
    Ok(serde_json::to_value(typed)?)
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn without(mut value: Value, fields: &[&str]) -> Value {
    if let Some(map) = value.as_object_mut() {
        for field in fields {
            map.remove(*field);
        }
    }
    value
}

fn with(mut value: Value, field: &str, content: Value) -> Value {
    if let Some(map) = value.as_object_mut() {
        map.insert(field.to_owned(), content);
    }
    value
}

fn text<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field).and_then(Value::as_str)
}

/// A reference that leaves its vault out was looked up through the
/// universe's vaults when it was written, and is stored with the vault it was
/// found in. While it names the same resource, it takes over that vault, so
/// declaring it again changes nothing.
fn adopt_vault(reference: &mut Value, live: &Value, id_field: &str) {
    let names_same = reference.get("type") == live.get("type")
        && reference.get(id_field).is_some()
        && reference.get(id_field) == live.get(id_field);
    if names_same
        && reference.get("vault").is_none_or(Value::is_null)
        && let Some(vault) = live.get("vault").filter(|vault| !vault.is_null())
        && let Some(fields) = reference.as_object_mut()
    {
        fields.insert("vault".to_owned(), vault.clone());
    }
}

/// The id field of a credential reference: a credential, or a provider whose key
/// is bound.
fn reference_id_field(reference: &Value) -> &'static str {
    if reference.get("providerId").is_some() {
        "providerId"
    } else {
        "credentialId"
    }
}

fn list(value: &Value, field: &str) -> Vec<Value> {
    value
        .get(field)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

// --- credentials -------------------------------------------------------------

/// Token credentials (`credentials/put`). The runtime compares the supplied
/// secret itself, so a dry run says whether it would be replaced. An entry may
/// leave the secret out so it is managed elsewhere, for example in the UI:
/// such an entry writes only the credential's settings, keeps the stored
/// secret, and creates a missing credential without one.
pub(crate) struct Credentials;

impl Credentials {
    pub(super) fn params(entry: &Value, secret: Option<&str>, dry_run: bool) -> Value {
        let mut params = entry.clone();
        if let Some(secret) = secret {
            params = with(params, "secret", json!(secret));
        }
        if dry_run {
            params = with(params, "dryRun", json!(true));
        }
        params
    }

    /// A credential's read view as a resource, by its id.
    pub(super) fn live(view: &Value) -> Option<(String, Live)> {
        let id = text(view, "credentialId")?.to_owned();
        let token_credential = text(view, "providerKind") == Some("staticToken");
        let active = text(view, "status") == Some("active");
        let entry = from_view::<api::CredentialPutParams>(view.clone())
            .map(|entry| without(entry, &["vault", "secret", "dryRun"]))
            .unwrap_or(Value::Null);
        Some((
            id,
            Live {
                entry,
                blocked: (!token_credential).then(|| {
                    "is not a token credential: it was created through a sign-in flow".to_owned()
                }),
                exportable: token_credential && active,
                // One declared without its secret is exported without a
                // source, so applying the export keeps it that way.
                has_secret: view["hasSecret"] == json!(true),
                ..Live::default()
            },
        ))
    }
}

#[async_trait]
impl Resource for Credentials {
    fn section(&self) -> &'static str {
        "credentials"
    }
    fn id_field(&self) -> &'static str {
        "credentialId"
    }
    fn secret_field(&self) -> Option<&'static str> {
        Some("secret")
    }
    fn secret_required(&self) -> bool {
        false
    }
    fn create_note(
        &self,
        id: &str,
        _entry: &Value,
        secret: Option<&str>,
        vault: Option<&str>,
    ) -> Option<String> {
        secret.is_none().then(|| match vault {
            Some(vault) => {
                format!(
                    "no secret; set it with `lightspeed credential replace {id} --vault {vault}`"
                )
            }
            None => {
                format!("no secret; set it in the UI or with `lightspeed credential replace {id}`")
            }
        })
    }
    /// Exposure says where the plain secret may go and is decided when the
    /// credential is created; the runtime refuses to change it, so `apply`
    /// reports the change as a conflict instead of attempting it.
    fn fixed_fields(&self) -> &'static [&'static str] {
        &["exposure"]
    }
    fn server_filled(&self) -> &'static [&'static str] {
        &["providerId"]
    }
    fn server_default(&self, field: &str) -> Option<Value> {
        // Token credentials belong to the built-in provider unless told
        // otherwise.
        (field == "providerId").then(|| json!("static"))
    }
    fn normalize(&self, entry: Value) -> Result<Value> {
        let typed = serde_json::to_value(decode_in_vault::<api::CredentialPutParams>(entry)?)?;
        Ok(without(typed, &["vault", "secret", "dryRun"]))
    }
    fn input_schema(&self, generator: &mut schemars::SchemaGenerator) -> Value {
        schema_of::<api::CredentialPutParams>(generator)
    }
    fn undeclared_fields(&self) -> &'static [&'static str] {
        &["vault", "dryRun"]
    }
    async fn read(&self, target: &Target, _wanted: &Wanted) -> Result<BTreeMap<String, Live>> {
        let mut live = BTreeMap::new();
        if !target.exists() {
            return Ok(live);
        }
        let response = target.call("credentials/list", json!({})).await?;
        live.extend(list(&response, "credentials").iter().filter_map(Self::live));
        Ok(live)
    }
    async fn secret_differs(
        &self,
        target: &Target,
        entry: &Value,
        secret: Option<&str>,
        _live: &Live,
    ) -> Result<bool> {
        // Without a secret the stored one is kept, so there is nothing to
        // compare.
        if secret.is_none() {
            return Ok(false);
        }
        let response = target
            .call("credentials/put", Self::params(entry, secret, true))
            .await?;
        Ok(response["secretReplaced"] == json!(true))
    }
    async fn write(
        &self,
        target: &Target,
        entry: &Value,
        secret: Option<&str>,
        _live: Option<&Live>,
    ) -> Result<()> {
        target
            .call("credentials/put", Self::params(entry, secret, false))
            .await
            .map(drop)
    }
}

// --- request headers ---------------------------------------------------------

/// Brings the configured request headers of an entry into the form the
/// runtime stores, for an MCP server and a model endpoint alike. Names are
/// stored lowercased, so an entry is compared under the same spelling, and
/// one header written in two cases would be two values for one name. A secret
/// written as a literal is refused here as well as by the runtime, so `diff`
/// reports it before `apply` has written anything.
fn normalize_request_headers(headers: Option<&mut Value>, what: &str) -> Result<()> {
    let Some(headers) = headers.and_then(Value::as_object_mut) else {
        return Ok(());
    };
    let mut lowercased = Map::new();
    for (name, value) in std::mem::take(headers) {
        let lower = name.to_ascii_lowercase();
        if value["type"] == "literal" && api::is_credential_only_header(&lower) {
            bail!(
                "{what} `{lower}` carries a secret: declare the value under `credentials` and write the header as {{ type: credential, credentialId: ... }}"
            );
        }
        if lowercased.insert(lower.clone(), value).is_some() {
            bail!("{what} `{lower}` is given more than once; header names are case-insensitive");
        }
    }
    *headers = lowercased;
    Ok(())
}

// --- providers ---------------------------------------------------------------

/// Model providers and GitHub Apps (`providers/put`). A provider's
/// secret is optional: an entry without `secretFrom` leaves it to be
/// managed elsewhere, for example under Models in the UI. Such an entry writes
/// only the provider's settings and keeps the stored secret, and creates
/// a missing model API key provider without its key. With a secret, a dry
/// run says whether it would change.
pub(crate) struct Providers;

impl Providers {
    pub(super) fn params(entry: &Value, secret: Option<&str>, dry_run: bool) -> Value {
        let mut params = entry.clone();
        if let Some(secret) = secret {
            params = with(params, "secret", json!(secret));
        }
        if dry_run {
            params = with(params, "dryRun", json!(true));
        }
        params
    }

    /// The dry run that says whether the stored secret would be
    /// replaced. The answer depends on the secret alone, and the runtime
    /// checks every credential a header names even in a dry run. A document
    /// may declare such a credential itself, and it is written only when the
    /// plan is applied, so header credentials are left out of the question.
    /// The reference check has already found each of them in the document or
    /// in the target, and the runtime checks them when the provider is
    /// written.
    fn secret_probe(entry: &Value, secret: Option<&str>) -> Value {
        let mut params = Self::params(entry, secret, true);
        if let Some(headers) = params
            .pointer_mut("/config/endpoint/headers")
            .and_then(Value::as_object_mut)
        {
            headers.retain(|_, header| header["type"] != "credential");
        }
        params
    }

    /// A provider's read view as a resource, by its id.
    pub(super) fn live(view: &Value) -> Option<(String, Live)> {
        let id = text(view, "providerId")?.to_owned();
        // Kinds the put method cannot express are not configuration a
        // document can hold.
        let entry = from_view::<api::CredentialProviderPutParams>(view.clone())
            .map(|entry| without(entry, &["vault", "secret", "dryRun"]));
        let live = match entry {
            Ok(entry) => Live {
                entry,
                exportable: text(view, "status") == Some("active"),
                has_secret: view["hasSecret"] == json!(true),
                ..Live::default()
            },
            Err(_) => Live {
                blocked: Some("is of a kind that cannot be declared".to_owned()),
                ..Live::default()
            },
        };
        Some((id, live))
    }
}

#[async_trait]
impl Resource for Providers {
    fn section(&self) -> &'static str {
        "providers"
    }
    fn id_field(&self) -> &'static str {
        "providerId"
    }
    fn secret_field(&self) -> Option<&'static str> {
        Some("secret")
    }
    fn secret_required(&self) -> bool {
        false
    }
    fn create_note(
        &self,
        id: &str,
        entry: &Value,
        secret: Option<&str>,
        vault: Option<&str>,
    ) -> Option<String> {
        let id = id.strip_prefix("model:").unwrap_or(id);
        (secret.is_none() && text(&entry["config"], "type") == Some("modelApiKey")).then(|| {
            match vault {
                Some(vault) => format!(
                    "no API key; set it with `lightspeed models provider put {id} --vault {vault}` and an API key source"
                ),
                None => "no API key; set it under Models".to_owned(),
            }
        })
    }
    fn normalize(&self, entry: Value) -> Result<Value> {
        // A document states what a provider is, never an action on its
        // stored secret: leaving `secretFrom` out keeps the key.
        if entry.get("clearSecret").is_some() {
            bail!(
                "unknown field `clearSecret`; a document never removes a provider's secret, leaving `secretFrom` out keeps it"
            );
        }
        let mut typed = decode_in_vault::<api::CredentialProviderPutParams>(entry)?;
        typed.provider_id = typed.config.registry_id(&typed.provider_id);
        let mut entry = without(serde_json::to_value(typed)?, &["vault", "secret", "dryRun"]);
        normalize_request_headers(
            entry.pointer_mut("/config/endpoint/headers"),
            "endpoint header",
        )?;
        // A provider's references stay in the vault that holds it.
        for (name, header) in entry["config"]["endpoint"]["headers"]
            .as_object()
            .into_iter()
            .flatten()
        {
            if header.get("vault").is_some() {
                bail!(
                    "endpoint header `{name}` names a vault; its credential is always in the provider's own vault, so leave `vault` out"
                );
            }
        }
        Ok(entry)
    }
    /// Whether a model API key may be bound into environments defaults by
    /// vault, so an entry that leaves it out accepts the stored setting.
    fn server_filled(&self) -> &'static [&'static str] {
        &["bindable"]
    }
    fn server_default_in(&self, target: &Target, field: &str) -> Option<Value> {
        (field == "bindable").then(|| json!(target.bindable_default()))
    }
    fn input_schema(&self, generator: &mut schemars::SchemaGenerator) -> Value {
        schema_of::<api::CredentialProviderPutParams>(generator)
    }
    fn undeclared_fields(&self) -> &'static [&'static str] {
        &["vault", "dryRun", "clearSecret"]
    }
    fn adopt(&self, entry: &mut Value, live: &Value) {
        // A GitHub App without a base URL gets the public one.
        let filled = &live["config"]["apiBaseUrl"];
        if let Some(config) = entry.get_mut("config").and_then(Value::as_object_mut)
            && config.get("type") == Some(&json!("githubApp"))
            && !config.contains_key("apiBaseUrl")
            && !filled.is_null()
        {
            config.insert("apiBaseUrl".to_owned(), filled.clone());
        }
    }
    async fn read(&self, target: &Target, _wanted: &Wanted) -> Result<BTreeMap<String, Live>> {
        let mut live = BTreeMap::new();
        if !target.exists() {
            return Ok(live);
        }
        let response = target.call("providers/list", json!({})).await?;
        live.extend(list(&response, "providers").iter().filter_map(Self::live));
        Ok(live)
    }
    async fn secret_differs(
        &self,
        target: &Target,
        entry: &Value,
        secret: Option<&str>,
        live: &Live,
    ) -> Result<bool> {
        // Left out, the stored secret is kept, so there is nothing to
        // compare; only a change to another kind drops the one it holds.
        if secret.is_none() {
            let kind = |entry: &Value| text(&entry["config"], "type").map(str::to_owned);
            return Ok(live.has_secret && kind(entry) != kind(&live.entry));
        }
        let response = target
            .call("providers/put", Self::secret_probe(entry, secret))
            .await?;
        Ok(response["secretReplaced"] == json!(true))
    }
    async fn write(
        &self,
        target: &Target,
        entry: &Value,
        secret: Option<&str>,
        _live: Option<&Live>,
    ) -> Result<()> {
        target
            .call("providers/put", Self::params(entry, secret, false))
            .await
            .map(drop)
    }
}

// --- model defaults ----------------------------------------------------------

/// Model defaults (`models/defaults/put`), one entry per slot. In a document
/// the section is a map of slot to model; `null` clears a slot.
pub(crate) struct ModelDefaults;

pub(crate) const MODEL_DEFAULT_SLOTS: [&str; 2] = ["agentRun", "speechToText"];

#[async_trait]
impl Resource for ModelDefaults {
    fn section(&self) -> &'static str {
        "modelDefaults"
    }
    fn id_field(&self) -> &'static str {
        "slot"
    }
    fn normalize(&self, entry: Value) -> Result<Value> {
        let typed = strict::<api::ModelDefaultsPutParams>(entry)?;
        Ok(without(typed, &["expectedRevision"]))
    }
    /// In a document the section is a map of slot to model, so this is the
    /// schema of one model.
    fn input_schema(&self, generator: &mut schemars::SchemaGenerator) -> Value {
        schema_of::<api::ModelConfig>(generator)
    }
    fn declares_absence(&self, entry: &Value) -> bool {
        entry.get("model").is_none_or(Value::is_null)
    }
    async fn read(&self, target: &Target, _wanted: &Wanted) -> Result<BTreeMap<String, Live>> {
        let mut live = BTreeMap::new();
        if !target.exists() {
            return Ok(live);
        }
        let response = target.call("models/defaults/read", json!({})).await?;
        for slot in MODEL_DEFAULT_SLOTS {
            let model = &response["defaults"][slot];
            if !model.is_null() {
                live.insert(
                    slot.to_owned(),
                    Live {
                        entry: json!({ "slot": slot, "model": model }),
                        exportable: true,
                        ..Live::default()
                    },
                );
            }
        }
        Ok(live)
    }
    async fn write(
        &self,
        target: &Target,
        entry: &Value,
        _secret: Option<&str>,
        _live: Option<&Live>,
    ) -> Result<()> {
        // Both slots share one revision, so a guard read before the first
        // write would refuse the second. The slots are independent.
        let params = json!({ "slot": entry["slot"], "model": entry.get("model") });
        target.call("models/defaults/put", params).await.map(drop)
    }
}

// --- MCP servers -------------------------------------------------------------

/// MCP server records (`mcp/servers/put`).
pub(crate) struct McpServers;

#[async_trait]
impl Resource for McpServers {
    fn section(&self) -> &'static str {
        "mcpServers"
    }
    fn id_field(&self) -> &'static str {
        "serverId"
    }
    fn normalize(&self, entry: Value) -> Result<Value> {
        let mut entry = strict::<api::McpServerInput>(entry)?;
        normalize_request_headers(entry.get_mut("headers"), "MCP server header")?;
        Ok(entry)
    }
    fn input_schema(&self, generator: &mut schemars::SchemaGenerator) -> Value {
        schema_of::<api::McpServerInput>(generator)
    }
    fn in_target(&self, target: &Target, entry: &Value) -> Value {
        let mut entry = entry.clone();
        if let Some(credential) = entry.get_mut("credential") {
            target.vault_by_id(credential);
        }
        for header in entry
            .get_mut("headers")
            .and_then(Value::as_object_mut)
            .into_iter()
            .flat_map(|headers| headers.values_mut())
        {
            target.vault_by_id(header);
        }
        entry
    }
    fn adopt(&self, entry: &mut Value, live: &Value) {
        if let Some(credential) = entry.get_mut("credential") {
            adopt_vault(credential, &live["credential"], "credentialId");
        }
        for (name, header) in entry
            .get_mut("headers")
            .and_then(Value::as_object_mut)
            .into_iter()
            .flatten()
        {
            adopt_vault(header, &live["headers"][name.as_str()], "credentialId");
        }
    }
    async fn read(&self, target: &Target, _wanted: &Wanted) -> Result<BTreeMap<String, Live>> {
        let mut live = BTreeMap::new();
        if !target.exists() {
            return Ok(live);
        }
        let response = target.call("mcp/servers/list", json!({})).await?;
        for view in list(&response, "servers") {
            let Some(id) = text(&view, "serverId").map(str::to_owned) else {
                continue;
            };
            let revision = view["revision"].as_u64();
            let entry = from_view::<api::McpServerInput>(without(
                view,
                &["revision", "createdAtMs", "updatedAtMs"],
            ))
            .with_context(|| format!("MCP server {id}"))?;
            live.insert(
                id,
                Live {
                    entry,
                    revision,
                    exportable: true,
                    ..Live::default()
                },
            );
        }
        Ok(live)
    }
    async fn write(
        &self,
        target: &Target,
        entry: &Value,
        _secret: Option<&str>,
        live: Option<&Live>,
    ) -> Result<()> {
        let mut params = json!({ "server": entry });
        if let Some(revision) = live.and_then(|live| live.revision) {
            params["expectedRevision"] = json!(revision);
        }
        target.call("mcp/servers/put", params).await.map(drop)
    }
}

// --- environment providers ---------------------------------------------------

/// Deployment providers this universe is bound to, for providers that are
/// not available to every universe
/// (`deployment/environment-providers/bindings/put`).
pub(crate) struct EnvironmentProviders;

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProviderBindingEntry {
    provider_id: String,
}

#[async_trait]
impl Resource for EnvironmentProviders {
    fn section(&self) -> &'static str {
        "environmentProviders"
    }
    fn id_field(&self) -> &'static str {
        "providerId"
    }
    fn normalize(&self, entry: Value) -> Result<Value> {
        strict::<ProviderBindingEntry>(entry)
    }
    fn input_schema(&self, generator: &mut schemars::SchemaGenerator) -> Value {
        schema_of::<ProviderBindingEntry>(generator)
    }
    async fn read(&self, target: &Target, _wanted: &Wanted) -> Result<BTreeMap<String, Live>> {
        let mut live = BTreeMap::new();
        if !target.exists() {
            return Ok(live);
        }
        // A provider available to every universe needs no binding, so a
        // document that names one finds it in place; only real bindings are
        // exported.
        let response = target
            .call("environments/providers/list", json!({}))
            .await?;
        for view in list(&response, "providers") {
            let Some(id) = text(&view, "providerId").map(str::to_owned) else {
                continue;
            };
            live.insert(
                id.clone(),
                Live {
                    entry: json!({ "providerId": id }),
                    exportable: view["availableToAllUniverses"] != true,
                    ..Live::default()
                },
            );
        }
        Ok(live)
    }
    async fn write(
        &self,
        target: &Target,
        entry: &Value,
        _secret: Option<&str>,
        _live: Option<&Live>,
    ) -> Result<()> {
        let params = json!({
            "universe": target.universe_id()?,
            "providerId": entry["providerId"],
        });
        target
            .call("deployment/environment-providers/bindings/put", params)
            .await
            .map(drop)
    }
}

// --- registration keys -------------------------------------------------------

/// Environment registration keys (`environments/registration-keys/put`).
pub(crate) struct RegistrationKeys;

#[async_trait]
impl Resource for RegistrationKeys {
    fn section(&self) -> &'static str {
        "registrationKeys"
    }
    fn id_field(&self) -> &'static str {
        "registrationKeyId"
    }
    fn secret_field(&self) -> Option<&'static str> {
        Some("secret")
    }
    fn fixed_fields(&self) -> &'static [&'static str] {
        &["identityMode"]
    }
    fn server_filled(&self) -> &'static [&'static str] {
        &["ephemeralDisconnectGraceMs"]
    }
    fn server_default(&self, field: &str) -> Option<Value> {
        (field == "ephemeralDisconnectGraceMs").then(|| json!(300_000))
    }
    fn normalize(&self, entry: Value) -> Result<Value> {
        let typed =
            strict::<api::EnvironmentRegistrationKeyPutParams>(with(entry, "secret", json!("")))?;
        Ok(without(typed, &["secret"]))
    }
    fn input_schema(&self, generator: &mut schemars::SchemaGenerator) -> Value {
        schema_of::<api::EnvironmentRegistrationKeyPutParams>(generator)
    }
    async fn read(&self, target: &Target, _wanted: &Wanted) -> Result<BTreeMap<String, Live>> {
        let mut live = BTreeMap::new();
        if !target.exists() {
            return Ok(live);
        }
        let response = target
            .call("environments/registration-keys/list", json!({}))
            .await?;
        for view in list(&response, "registrationKeys") {
            let Some(id) = text(&view, "registrationKeyId").map(str::to_owned) else {
                continue;
            };
            let status = text(&view, "status").unwrap_or_default().to_owned();
            let key_prefix = text(&view, "keyPrefix").map(str::to_owned);
            let entry = from_view::<api::EnvironmentRegistrationKeyPutParams>(with(
                view,
                "secret",
                json!(""),
            ))
            .map(|entry| without(entry, &["secret"]))
            .with_context(|| format!("registration key {id}"))?;
            live.insert(
                id,
                Live {
                    entry,
                    key_prefix,
                    blocked: (status == "revoked").then(|| {
                        "is revoked; a revoked key is never restored, so declare it under a new id"
                            .to_owned()
                    }),
                    exportable: status == "active",
                    has_secret: true,
                    ..Live::default()
                },
            );
        }
        Ok(live)
    }
    async fn secret_differs(
        &self,
        _target: &Target,
        _entry: &Value,
        secret: Option<&str>,
        live: &Live,
    ) -> Result<bool> {
        Ok(prefix_differs(secret, live))
    }
    async fn write(
        &self,
        target: &Target,
        entry: &Value,
        secret: Option<&str>,
        _live: Option<&Live>,
    ) -> Result<()> {
        let secret = secret.context("a registration key needs its secret")?;
        target
            .call(
                "environments/registration-keys/put",
                with(entry.clone(), "secret", json!(secret)),
            )
            .await
            .map(drop)
    }
}

/// A key lists the first characters of its secret, which is enough to see
/// that another secret is stored without sending the supplied one.
fn prefix_differs(secret: Option<&str>, live: &Live) -> bool {
    match (secret, live.key_prefix.as_deref()) {
        (Some(secret), Some(prefix)) => !secret.starts_with(prefix),
        _ => false,
    }
}

// --- environments ------------------------------------------------------------

/// Environments of all three kinds. An entry's `source` has the shape of the
/// `source` object the API returns, reduced to its settings, and decides
/// which method creates the environment.
pub(crate) struct Environments;

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EnvironmentEntry {
    environment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
    source: EnvironmentSourceEntry,
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum EnvironmentSourceEntry {
    /// A fixed machine whose daemon registers under `name`.
    Registered {
        registration_key_id: String,
        name: String,
    },
    Provisioned {
        provider_id: String,
        template_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idle: Option<api::EnvironmentIdlePolicyView>,
    },
    External {
        endpoint: String,
    },
}

impl Environments {
    fn create(target_entry: &Value) -> Result<(&'static str, Value)> {
        let source = &target_entry["source"];
        let mut params = object(without(target_entry.clone(), &["source"]));
        let method = match text(source, "type") {
            Some("registered") => {
                params.insert(
                    "registrationKeyId".to_owned(),
                    source["registrationKeyId"].clone(),
                );
                params.insert("name".to_owned(), source["name"].clone());
                "environments/registered/put"
            }
            Some("provisioned") => {
                params.insert("providerId".to_owned(), source["providerId"].clone());
                params.insert("templateId".to_owned(), source["templateId"].clone());
                if let Some(idle) = source.get("idle") {
                    params.insert("idle".to_owned(), idle.clone());
                }
                // A retried create converges on the same environment.
                params.insert(
                    "requestId".to_owned(),
                    target_entry["environmentId"].clone(),
                );
                "environments/create"
            }
            Some("external") => {
                params.insert("endpoint".to_owned(), source["endpoint"].clone());
                params.insert(
                    "requestId".to_owned(),
                    target_entry["environmentId"].clone(),
                );
                "environments/external/create"
            }
            other => bail!("unknown environment source type {other:?}"),
        };
        Ok((method, Value::Object(params)))
    }

    /// The settings of a `source` view, without what the runtime observed.
    fn source_entry(source: &Value) -> Option<Value> {
        match text(source, "type")? {
            "registered" => Some(json!({
                "type": "registered",
                "registrationKeyId": source["registrationKeyId"],
                "name": source.get("name")?,
            })),
            "provisioned" => {
                let mut entry = json!({
                    "type": "provisioned",
                    "providerId": source["providerId"],
                    "templateId": source["templateId"],
                });
                if let Some(idle) = source.get("idle").filter(|idle| !idle.is_null()) {
                    entry["idle"] = idle.clone();
                }
                Some(entry)
            }
            "external" => Some(json!({ "type": "external", "endpoint": source["endpoint"] })),
            _ => None,
        }
    }
}

#[async_trait]
impl Resource for Environments {
    fn section(&self) -> &'static str {
        "environments"
    }
    fn id_field(&self) -> &'static str {
        "environmentId"
    }
    fn fixed_fields(&self) -> &'static [&'static str] {
        &["source"]
    }
    fn normalize(&self, entry: Value) -> Result<Value> {
        strict::<EnvironmentEntry>(without(entry, &["credentials"]))
    }
    fn input_schema(&self, generator: &mut schemars::SchemaGenerator) -> Value {
        schema_of::<EnvironmentEntry>(generator)
    }
    async fn read(&self, target: &Target, _wanted: &Wanted) -> Result<BTreeMap<String, Live>> {
        let mut live = BTreeMap::new();
        if !target.exists() {
            return Ok(live);
        }
        let mut after: Option<String> = None;
        loop {
            let mut params = json!({ "includeClosed": true, "limit": 500 });
            if let Some(after) = &after {
                params["after"] = json!(after);
            }
            let response = target.call("environments/list", params).await?;
            for view in list(&response, "environments") {
                let Some(id) = text(&view, "environmentId").map(str::to_owned) else {
                    continue;
                };
                let state = text(&view, "state").unwrap_or_default();
                let source = Self::source_entry(&view["source"]);
                let blocked = if state == "closed" {
                    Some(
                        "is closed; its id stays with the closed environment, so declare it under a new id"
                            .to_owned(),
                    )
                } else if source.is_none() {
                    Some("was registered by its daemon without a declaration".to_owned())
                } else {
                    None
                };
                let mut entry = json!({
                    "environmentId": id,
                    "metadata": view.get("metadata").cloned().unwrap_or_else(|| json!({})),
                    "source": source,
                });
                if let Some(name) = text(&view, "displayName") {
                    entry["displayName"] = json!(name);
                }
                live.insert(
                    id,
                    Live {
                        entry,
                        exportable: blocked.is_none() && matches!(state, "open" | "provisioning"),
                        blocked,
                        ..Live::default()
                    },
                );
            }
            after = text(&response, "nextAfter").map(str::to_owned);
            if after.is_none() {
                break;
            }
        }
        Ok(live)
    }
    async fn write(
        &self,
        target: &Target,
        entry: &Value,
        _secret: Option<&str>,
        live: Option<&Live>,
    ) -> Result<()> {
        let registered = text(&entry["source"], "type") == Some("registered");
        // Declaring a fixed machine again converges its name and metadata;
        // the other kinds are created once and then updated.
        if live.is_none() || registered {
            let (method, params) = Self::create(entry)?;
            return target.call(method, params).await.map(drop);
        }
        target
            .call("environments/update", without(entry.clone(), &["source"]))
            .await
            .map(drop)
    }
}

/// The credential bindings of declared environments
/// (`environments/credentials/bind`). An environment entry that has a
/// `credentials` list owns its bindings: one that is not listed is unbound.
pub(crate) struct EnvironmentCredentials;

impl EnvironmentCredentials {
    pub(crate) fn id(environment_id: &str, env_name: &str) -> String {
        format!("{environment_id}/{env_name}")
    }
}

#[async_trait]
impl Resource for EnvironmentCredentials {
    fn section(&self) -> &'static str {
        "environments.credentials"
    }
    fn id_field(&self) -> &'static str {
        "envName"
    }
    fn id_of(&self, entry: &Value) -> Option<String> {
        Some(Self::id(
            text(entry, "environmentId")?,
            text(entry, "envName")?,
        ))
    }
    fn owns_scope(&self) -> bool {
        true
    }
    fn normalize(&self, entry: Value) -> Result<Value> {
        strict::<api::EnvironmentCredentialBindParams>(entry)
    }
    fn input_schema(&self, generator: &mut schemars::SchemaGenerator) -> Value {
        schema_of::<api::EnvironmentCredentialBindParams>(generator)
    }
    fn in_target(&self, target: &Target, entry: &Value) -> Value {
        let mut entry = entry.clone();
        if let Some(source) = entry.get_mut("source") {
            target.vault_by_id(source);
        }
        entry
    }
    fn adopt(&self, entry: &mut Value, live: &Value) {
        if let Some(source) = entry.get_mut("source") {
            let id_field = reference_id_field(source);
            adopt_vault(source, &live["source"], id_field);
        }
    }
    /// A binding is listed under its environment.
    fn undeclared_fields(&self) -> &'static [&'static str] {
        &["environmentId"]
    }
    /// `wanted` names the environments whose bindings the document owns.
    async fn read(&self, target: &Target, wanted: &Wanted) -> Result<BTreeMap<String, Live>> {
        let mut live = BTreeMap::new();
        if !target.exists() {
            return Ok(live);
        }
        for environment_id in wanted.ids.iter().flatten() {
            // An environment the same apply is about to create has none.
            let Ok(response) = target
                .call(
                    "environments/credentials/list",
                    json!({ "environmentId": environment_id }),
                )
                .await
            else {
                continue;
            };
            for view in list(&response, "credentials") {
                let Some(env_name) = text(&view, "envName") else {
                    continue;
                };
                live.insert(
                    Self::id(environment_id, env_name),
                    Live {
                        entry: json!({
                            "environmentId": environment_id,
                            "envName": env_name,
                            "source": view["source"],
                        }),
                        exportable: true,
                        ..Live::default()
                    },
                );
            }
        }
        Ok(live)
    }
    async fn write(
        &self,
        target: &Target,
        entry: &Value,
        _secret: Option<&str>,
        _live: Option<&Live>,
    ) -> Result<()> {
        target
            .call("environments/credentials/bind", entry.clone())
            .await
            .map(drop)
    }
    async fn remove(&self, target: &Target, _id: &str, live: &Live) -> Result<()> {
        target
            .call(
                "environments/credentials/unbind",
                without(live.entry.clone(), &["source"]),
            )
            .await
            .map(drop)
    }
}

// --- profiles ----------------------------------------------------------------

/// Agent profiles (`profiles/put`). An entry is the profile the API calls
/// `AgentProfileInput`, which is also what `profile export` writes.
pub(crate) struct Profiles;

const PROFILE_FIELDS: [&str; 7] = [
    "profileId",
    "displayName",
    "description",
    "config",
    "instructions",
    "metadata",
    "retention",
];

impl Profiles {
    /// Instructions stored as a blob reference mean nothing in another
    /// universe, so a document carries the text.
    async fn inline_instructions(target: &Target, profile: &mut Value) -> Result<()> {
        let Some(blob_ref) = profile["instructions"]
            .get("blobRef")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return Ok(());
        };
        use base64::Engine as _;
        let blob = target
            .call("blobs/read", json!({ "blobRef": blob_ref }))
            .await?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(text(&blob, "bytesBase64").unwrap_or_default())
            .context("decode profile instructions")?;
        let instructions =
            String::from_utf8(bytes).context("profile instructions are not UTF-8 text")?;
        profile["instructions"] = json!({ "type": "text", "text": instructions });
        Ok(())
    }
}

#[async_trait]
impl Resource for Profiles {
    fn section(&self) -> &'static str {
        "profiles"
    }
    fn id_field(&self) -> &'static str {
        "profileId"
    }
    fn normalize(&self, entry: Value) -> Result<Value> {
        // The profile body is flattened into the profile on the wire, which
        // hides unknown top-level fields from the decoder.
        if let Some(unknown) = entry.as_object().and_then(|map| {
            map.keys()
                .find(|key| !PROFILE_FIELDS.contains(&key.as_str()))
        }) {
            bail!("unknown field `{unknown}`");
        }
        if entry["instructions"].get("blobRef").is_some() {
            bail!(
                "instructions must be text: a blob reference belongs to one universe and is not portable"
            );
        }
        strict::<api::AgentProfileInput>(entry)
    }
    fn input_schema(&self, generator: &mut schemars::SchemaGenerator) -> Value {
        schema_of::<api::AgentProfileInput>(generator)
    }
    async fn read(&self, target: &Target, wanted: &Wanted) -> Result<BTreeMap<String, Live>> {
        let mut live = BTreeMap::new();
        if !target.exists() {
            return Ok(live);
        }
        let response = target.call("profiles/list", json!({})).await?;
        for summary in list(&response, "profiles") {
            let Some(id) = text(&summary, "profileId").map(str::to_owned) else {
                continue;
            };
            if !wanted.includes(&id) {
                continue;
            }
            let read = target
                .call("profiles/read", json!({ "profileId": id }))
                .await?;
            let mut profile = read["profile"].clone();
            let revision = profile["revision"].as_u64();
            Self::inline_instructions(target, &mut profile).await?;
            let entry = from_view::<api::AgentProfileInput>(without(
                profile,
                &["revision", "createdAtMs", "updatedAtMs"],
            ))
            .with_context(|| format!("profile {id}"))?;
            live.insert(
                id,
                Live {
                    entry,
                    revision,
                    exportable: true,
                    ..Live::default()
                },
            );
        }
        Ok(live)
    }
    async fn write(
        &self,
        target: &Target,
        entry: &Value,
        _secret: Option<&str>,
        live: Option<&Live>,
    ) -> Result<()> {
        let mut params = json!({ "profile": entry });
        if let Some(revision) = live.and_then(|live| live.revision) {
            params["expectedRevision"] = json!(revision);
        }
        target.call("profiles/put", params).await.map(drop)
    }
}

// --- workspaces --------------------------------------------------------------

/// Workspaces (`vfs/workspaces/create`). An entry declares that a workspace
/// exists: a missing one is created with the entry's name, and an existing
/// one keeps its name. On a direct runtime connection a workspace is never
/// removed. An entry's `files` are planned and written apart (see
/// `workspaces::plan_workspace_contents`); the entry compared here is the
/// declaration alone.
pub(crate) struct Workspaces;

impl Workspaces {
    /// A workspace as a document declares it. The runtime takes ids and
    /// names a document refuses, such as `Docs`, from a client that creates
    /// workspaces directly; `export` leaves such a workspace out, so that
    /// applying the export still reads.
    fn live(view: &Value) -> Option<(String, Live)> {
        let id = text(view, "workspaceId")?.to_owned();
        let mut entry = json!({ "workspaceId": id });
        if let Some(name) = text(view, "displayName") {
            entry["displayName"] = json!(name);
        }
        let declarable = serde_json::from_value::<super::document::WorkspaceEntry>(entry.clone())
            .is_ok_and(|workspace| {
                super::workspaces::check_workspaces(std::slice::from_ref(&workspace)).is_ok()
            });
        Some((
            id,
            Live {
                entry,
                exportable: declarable,
                ..Live::default()
            },
        ))
    }
}

#[async_trait]
impl Resource for Workspaces {
    fn section(&self) -> &'static str {
        "workspaces"
    }
    fn id_field(&self) -> &'static str {
        "workspaceId"
    }
    fn normalize(&self, entry: Value) -> Result<Value> {
        let workspace: super::document::WorkspaceEntry = decode_strict(entry)?;
        super::workspaces::check_workspaces(std::slice::from_ref(&workspace))?;
        let mut declared = json!({ "workspaceId": workspace.workspace_id });
        if let Some(name) = workspace.display_name {
            declared["displayName"] = json!(name);
        }
        Ok(declared)
    }
    /// An existing workspace keeps its name: only a missing one is created
    /// with the entry's.
    fn adopt(&self, entry: &mut Value, live: &Value) {
        if let Some(fields) = entry.as_object_mut() {
            match live.get("displayName") {
                Some(name) => fields.insert("displayName".to_owned(), name.clone()),
                None => fields.remove("displayName"),
            };
        }
    }
    fn input_schema(&self, _generator: &mut schemars::SchemaGenerator) -> Value {
        super::schema::workspace_entry_schema(true)
    }
    async fn read(&self, target: &Target, wanted: &Wanted) -> Result<BTreeMap<String, Live>> {
        let mut live = BTreeMap::new();
        if !target.exists() {
            return Ok(live);
        }
        let Some(ids) = &wanted.ids else {
            let response = target
                .call(api::METHOD_VFS_WORKSPACES_LIST, json!({}))
                .await?;
            live.extend(list(&response, "workspaces").iter().filter_map(Self::live));
            return Ok(live);
        };
        for id in ids {
            match target
                .api
                .request::<Value, Value>(
                    api::METHOD_VFS_WORKSPACES_READ,
                    json!({ "workspaceId": id }),
                )
                .await
            {
                Ok(read) => live.extend(Self::live(&read["workspace"])),
                Err(error) if error.kind == api::AgentApiErrorKind::NotFound => {}
                Err(error) => bail!("{}: {error}", api::METHOD_VFS_WORKSPACES_READ),
            }
        }
        Ok(live)
    }
    async fn write(
        &self,
        target: &Target,
        entry: &Value,
        _secret: Option<&str>,
        live: Option<&Live>,
    ) -> Result<()> {
        if live.is_some() {
            return Ok(());
        }
        match target
            .api
            .request::<Value, Value>(api::METHOD_VFS_WORKSPACES_CREATE, entry.clone())
            .await
        {
            Ok(_) => Ok(()),
            // Created meanwhile by someone else: it exists, as declared.
            Err(error) if error.kind == api::AgentApiErrorKind::Conflict => Ok(()),
            Err(error) => bail!("{}: {error}", api::METHOD_VFS_WORKSPACES_CREATE),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workspace_entry_declares_only_that_the_workspace_exists() {
        let entry = Workspaces
            .normalize(json!({
                "workspaceId": "team-docs",
                "displayName": "Team docs",
                "files": [{ "path": "README.md", "content": "Team docs\n" }],
            }))
            .unwrap();
        assert_eq!(
            entry,
            json!({ "workspaceId": "team-docs", "displayName": "Team docs" })
        );
        // An existing workspace keeps its own name.
        let live = json!({ "workspaceId": "team-docs", "displayName": "Docs" });
        assert!(super::super::plan::changed_fields(&Workspaces, &entry, &live).is_empty());
        let unnamed = json!({ "workspaceId": "team-docs" });
        assert!(super::super::plan::changed_fields(&Workspaces, &entry, &unnamed).is_empty());
        let error = Workspaces
            .normalize(json!({ "workspaceId": "team-docs", "name": "x" }))
            .unwrap_err();
        assert!(format!("{error:#}").contains("unknown field"), "{error:#}");
        assert!(
            Workspaces
                .normalize(json!({ "workspaceId": "Team Docs" }))
                .is_err()
        );
    }

    #[test]
    fn a_workspace_a_document_cannot_declare_is_not_exported() {
        let exportable = |view: Value| Workspaces::live(&view).unwrap().1.exportable;
        assert!(exportable(
            json!({ "workspaceId": "team-docs", "displayName": "Team docs", "revision": 3 })
        ));
        assert!(exportable(
            json!({ "workspaceId": format!("workspace_{}", "0".repeat(32)) })
        ));
        for view in [
            json!({ "workspaceId": "Docs" }),
            json!({ "workspaceId": "team:docs" }),
            json!({ "workspaceId": "a".repeat(81) }),
            json!({ "workspaceId": "team-docs", "displayName": "" }),
            json!({ "workspaceId": "team-docs", "displayName": "n".repeat(101) }),
        ] {
            assert!(!exportable(view.clone()), "{view}");
        }
    }

    #[test]
    fn an_entry_is_checked_against_the_input_type_and_gets_its_defaults() {
        let entry = McpServers
            .normalize(json!({
                "serverId": "tracker",
                "serverUrl": "https://tracker.example.com/mcp",
                "defaultServerLabel": "tracker",
                "headers": { "x-token": { "type": "credential", "credentialId": "tracker-token" } },
            }))
            .unwrap();
        // Defaults the server would apply are part of the normal form, so
        // an entry that leaves them out equals one that states them.
        assert_eq!(entry["status"], "active");
        assert_eq!(entry["allowPrivateNetwork"], false);
        assert_eq!(entry["headers"]["x-token"]["credentialId"], "tracker-token");

        let error = McpServers
            .normalize(json!({
                "serverId": "tracker",
                "serverUrl": "https://tracker.example.com/mcp",
                "defaultServerLabel": "tracker",
                "serverURL": "typo",
            }))
            .unwrap_err()
            .to_string();
        assert!(error.contains("serverURL"), "{error}");
    }

    #[test]
    fn an_mcp_server_header_is_compared_under_its_lowercase_name() {
        let server = |headers: Value| {
            McpServers.normalize(json!({
                "serverId": "tracker",
                "serverUrl": "https://tracker.example.com/mcp",
                "defaultServerLabel": "tracker",
                "headers": headers,
            }))
        };
        // The stored names are lowercase, so the entry equals what a read
        // returns and declaring it again changes nothing.
        let entry = server(json!({
            "X-Api-Key": { "type": "credential", "credentialId": "tracker-token" },
            "X-Tenant": { "type": "literal", "value": "acme" },
        }))
        .unwrap();
        assert_eq!(
            entry["headers"],
            json!({
                "x-api-key": { "type": "credential", "credentialId": "tracker-token" },
                "x-tenant": { "type": "literal", "value": "acme" },
            })
        );

        let error = server(json!({
            "X-Tenant": { "type": "literal", "value": "a" },
            "x-tenant": { "type": "literal", "value": "b" },
        }))
        .unwrap_err()
        .to_string();
        assert!(error.contains("x-tenant"), "{error}");

        // A name that carries a secret takes a credential, in any spelling:
        // a plain value would be returned to every reader of the server.
        for name in ["api-key", "X-Api-Key"] {
            let error = server(json!({ name: { "type": "literal", "value": "sk-plain" } }))
                .unwrap_err()
                .to_string();
            assert!(error.contains(&name.to_ascii_lowercase()), "{error}");
            assert!(!error.contains("sk-plain"), "{error}");
        }
    }

    fn universe() -> Target {
        Target::new(
            HttpAgentApi::with_connection(Default::default()),
            Some("00000000-0000-0000-0000-000000000001".to_owned()),
            false,
        )
    }

    #[test]
    fn a_reference_without_a_vault_takes_over_the_one_it_was_stored_with() {
        let entry = McpServers
            .normalize(json!({
                "serverId": "tracker",
                "serverUrl": "https://tracker.example.com/mcp",
                "defaultServerLabel": "tracker",
                "credential": { "type": "credential", "credentialId": "tracker-token" },
                "headers": { "x-api-key": { "type": "credential", "credentialId": "tracker-key" } },
            }))
            .unwrap();
        // The runtime looked each up through the universe's vaults and
        // returns the vault it found.
        let mut live = entry.clone();
        live["credential"]["vault"] = json!("vault-1");
        live["headers"]["x-api-key"]["vault"] = json!("vault-2");
        let target = universe();
        assert!(
            crate::config::plan::changed_fields(
                &McpServers,
                &McpServers.in_target(&target, &entry),
                &live
            )
            .is_empty()
        );
        // Another credential is a change, even with its vault left out.
        let mut other = entry.clone();
        other["headers"]["x-api-key"]["credentialId"] = json!("other-key");
        assert_eq!(
            crate::config::plan::changed_fields(&McpServers, &other, &live),
            ["headers"]
        );
        // A vault named by handle compares by the UUID it has.
        let mut named = entry.clone();
        named["headers"]["x-api-key"]["vault"] = json!("research-shared");
        named["credential"]["vault"] = json!("vault-1");
        let mut target = universe();
        target
            .vault_ids
            .insert("research-shared".to_owned(), "vault-2".to_owned());
        assert!(
            crate::config::plan::changed_fields(
                &McpServers,
                &McpServers.in_target(&target, &named),
                &live
            )
            .is_empty()
        );
        // A vault named differently from the stored one is a change.
        named["headers"]["x-api-key"]["vault"] = json!("vault-3");
        assert_eq!(
            crate::config::plan::changed_fields(
                &McpServers,
                &McpServers.in_target(&target, &named),
                &live
            ),
            ["headers"]
        );
    }

    #[test]
    fn a_binding_source_takes_over_the_vault_it_was_stored_with() {
        for source in [
            json!({ "type": "credential", "credentialId": "repo-token" }),
            json!({ "type": "providerKey", "providerId": "model:openai" }),
        ] {
            let entry = EnvironmentCredentials
                .normalize(json!({ "environmentId": "e", "envName": "TOKEN", "source": source }))
                .unwrap();
            let mut live = entry.clone();
            live["source"]["vault"] = json!("vault-1");
            assert!(
                crate::config::plan::changed_fields(&EnvironmentCredentials, &entry, &live)
                    .is_empty(),
                "{source}"
            );
        }
    }

    #[test]
    fn bindable_left_out_keeps_the_stored_setting_and_defaults_by_vault() {
        let provider = |bindable: Option<bool>| {
            let mut entry =
                json!({ "providerId": "model:openai", "config": { "type": "modelApiKey" } });
            if let Some(bindable) = bindable {
                entry["bindable"] = json!(bindable);
            }
            Providers.normalize(entry).unwrap()
        };
        let own = universe();
        let shared = Target::for_vault(Default::default(), "research-shared", None);
        assert!(own.bindable_default() && !shared.bindable_default());
        assert_eq!(
            Providers.server_default_in(&own, "bindable"),
            Some(json!(true))
        );
        assert_eq!(
            Providers.server_default_in(&shared, "bindable"),
            Some(json!(false))
        );
        // Left out, the stored setting is kept, whatever it is.
        let live = with(provider(None), "bindable", json!(true));
        assert!(crate::config::plan::changed_fields(&Providers, &provider(None), &live).is_empty());
        // A stated setting is compared.
        assert!(
            crate::config::plan::changed_fields(&Providers, &provider(Some(true)), &live)
                .is_empty()
        );
        assert_eq!(
            crate::config::plan::changed_fields(&Providers, &provider(Some(false)), &live),
            ["bindable"]
        );
    }

    #[test]
    fn a_provider_endpoint_header_cannot_name_a_vault() {
        let error = Providers
            .normalize(json!({
                "providerId": "model:router",
                "config": {
                    "type": "modelEndpoint",
                    "endpoint": {
                        "baseUrl": "https://router.example/v1",
                        "apiKinds": ["openai:completions"],
                        "headers": { "x-api-key": { "type": "credential", "credentialId": "k", "vault": "shared" } },
                    },
                },
            }))
            .unwrap_err()
            .to_string();
        assert!(error.contains("provider's own vault"), "{error}");
    }

    #[test]
    fn a_vault_target_addresses_the_vault_once_it_exists() {
        let mut target = Target::for_vault(Default::default(), "research-shared", None);
        assert!(!target.exists(), "a vault to create has no state");
        assert!(target.is_shared_vault());
        target.select_vault("vault-1".to_owned());
        assert!(target.exists());
        assert_eq!(target.vault_id.as_deref(), Some("vault-1"));
        assert!(!universe().is_shared_vault());
    }

    #[test]
    fn a_provider_entry_cannot_remove_the_stored_secret() {
        // Even `false`: the field is the API's action, not a setting.
        for clear in [true, false] {
            let error = Providers
                .normalize(json!({
                    "providerId": "model:openai",
                    "config": { "type": "modelApiKey" },
                    "clearSecret": clear,
                }))
                .unwrap_err()
                .to_string();
            assert!(error.contains("`clearSecret`"), "{error}");
        }
    }

    #[test]
    fn a_provider_endpoint_header_is_typed_and_compared_under_its_lowercase_name() {
        let provider = |headers: Value| {
            Providers.normalize(json!({
                "providerId": "model:router",
                "config": {
                    "type": "modelEndpoint",
                    "endpoint": {
                        "baseUrl": "https://router.example/v1",
                        "apiKinds": ["openai:completions"],
                        "headers": headers,
                    },
                },
            }))
        };
        let entry = provider(json!({
            "X-Api-Key": { "type": "credential", "credentialId": "router-key" },
            "x-title": { "type": "literal", "value": "Lightspeed" },
        }))
        .unwrap();
        // The stored names are lowercase, so the entry equals what a read
        // returns and declaring it again changes nothing.
        assert_eq!(
            entry["config"]["endpoint"]["headers"],
            json!({
                "x-api-key": { "type": "credential", "credentialId": "router-key" },
                "x-title": { "type": "literal", "value": "Lightspeed" },
            })
        );

        // A header is a tagged value; a bare string names no value source.
        provider(json!({ "x-title": "Lightspeed" })).unwrap_err();

        let error = provider(json!({
            "X-Title": { "type": "literal", "value": "a" },
            "x-title": { "type": "literal", "value": "b" },
        }))
        .unwrap_err()
        .to_string();
        assert!(error.contains("x-title"), "{error}");

        // A name that carries a secret takes a credential, in any spelling.
        for name in ["api-key", "X-Api-Key", "Proxy-Authorization"] {
            let error = provider(json!({ name: { "type": "literal", "value": "sk-plain" } }))
                .unwrap_err()
                .to_string();
            assert!(error.contains(&name.to_ascii_lowercase()), "{error}");
            assert!(!error.contains("sk-plain"), "{error}");
            provider(json!({ name: { "type": "credential", "credentialId": "router-key" } }))
                .unwrap();
        }

        // A provider without an endpoint has no headers to bring into form.
        Providers
            .normalize(json!({ "providerId": "model:openai", "config": { "type": "modelApiKey" } }))
            .unwrap();
    }

    #[test]
    fn the_secret_comparison_leaves_out_header_credentials() {
        // The document may declare `router-key` itself; it does not exist
        // when the plan is made, and the runtime would refuse a dry run that
        // names it.
        let entry = Providers
            .normalize(json!({
                "providerId": "model:router",
                "config": {
                    "type": "modelApiKey",
                    "endpoint": {
                        "baseUrl": "https://router.example/v1",
                        "apiKinds": ["openai:completions"],
                        "headers": {
                            "api-key": { "type": "credential", "credentialId": "router-key" },
                            "x-title": { "type": "literal", "value": "Lightspeed" },
                        },
                    },
                },
            }))
            .unwrap();

        let probe = Providers::secret_probe(&entry, Some("model-key"));
        assert_eq!(probe["dryRun"], true);
        assert_eq!(probe["secret"], "model-key");
        assert_eq!(
            probe["config"]["endpoint"]["headers"],
            json!({ "x-title": { "type": "literal", "value": "Lightspeed" } })
        );
        // What is left is still a declaration the runtime accepts, once the
        // client names the vault.
        decode_in_vault::<api::CredentialProviderPutParams>(probe).unwrap();

        // The write names every header.
        let write = Providers::params(&entry, Some("model-key"), false);
        assert_eq!(
            write["config"]["endpoint"]["headers"]["api-key"],
            json!({ "type": "credential", "credentialId": "router-key" })
        );
        assert!(write.get("dryRun").is_none());

        // A provider without an endpoint is asked as it is.
        let bare = json!({ "providerId": "model:openai", "config": { "type": "modelApiKey" } });
        assert_eq!(
            Providers::secret_probe(&bare, None),
            json!({
                "providerId": "model:openai",
                "config": { "type": "modelApiKey" },
                "dryRun": true,
            })
        );
    }

    #[test]
    fn unknown_fields_are_refused_at_every_level() {
        let nested = Credentials
            .normalize(json!({ "credentialId": "t", "displayNam": "typo" }))
            .unwrap_err()
            .to_string();
        assert!(nested.contains("unknown field `displayNam`"), "{nested}");

        let profile = Profiles
            .normalize(json!({ "profileId": "p", "displayNam": "typo" }))
            .unwrap_err()
            .to_string();
        assert!(profile.contains("unknown field `displayNam`"), "{profile}");

        let source = Environments
            .normalize(json!({
                "environmentId": "build-box",
                "source": { "type": "registered", "registrationKeyId": "runners", "name": "r-0", "daemonId": "x" },
            }))
            .unwrap_err()
            .to_string();
        assert!(source.contains("daemonId"), "{source}");
    }

    #[test]
    fn each_environment_kind_is_created_by_its_own_method() {
        let entry = |source: Value| {
            Environments
                .normalize(json!({ "environmentId": "e", "displayName": "E", "source": source }))
                .unwrap()
        };
        let (method, params) = Environments::create(&entry(json!({
            "type": "registered", "registrationKeyId": "runners", "name": "runner-0",
        })))
        .unwrap();
        assert_eq!(method, "environments/registered/put");
        assert_eq!(
            params,
            json!({
                "environmentId": "e",
                "displayName": "E",
                "metadata": {},
                "registrationKeyId": "runners",
                "name": "runner-0",
            })
        );

        let (method, params) = Environments::create(&entry(json!({
            "type": "provisioned", "providerId": "pods", "templateId": "default",
            "idle": { "stopAfterMs": 60000 },
        })))
        .unwrap();
        assert_eq!(method, "environments/create");
        assert_eq!(params["requestId"], "e", "a retried create converges");
        assert_eq!(params["idle"]["stopAfterMs"], 60000);

        let (method, params) = Environments::create(&entry(
            json!({ "type": "external", "endpoint": "wss://e/envd" }),
        ))
        .unwrap();
        assert_eq!(method, "environments/external/create");
        assert_eq!(params["endpoint"], "wss://e/envd");
    }

    #[test]
    fn a_source_view_is_reduced_to_its_settings() {
        assert_eq!(
            Environments::source_entry(&json!({
                "type": "registered", "registrationKeyId": "runners", "name": "runner-0",
                "daemonId": "daemon_1", "connected": true, "identityMode": "persistent",
            })),
            Some(
                json!({ "type": "registered", "registrationKeyId": "runners", "name": "runner-0" })
            )
        );
        // A daemon that registered itself is state, not configuration.
        assert_eq!(
            Environments::source_entry(&json!({
                "type": "registered", "registrationKeyId": "runners", "daemonId": "daemon_1",
            })),
            None
        );
        assert_eq!(
            Environments::source_entry(&json!({
                "type": "provisioned", "providerId": "pods", "templateId": "default",
                "targetId": "t-1", "observed": { "phase": "running" },
            })),
            Some(json!({ "type": "provisioned", "providerId": "pods", "templateId": "default" }))
        );
    }
    #[test]
    fn a_document_never_names_a_stored_secret() {
        // A binding names a credential or a model provider; a stored secret
        // is not a source.
        assert!(
            EnvironmentCredentials
                .normalize(json!({
                    "environmentId": "build-box",
                    "envName": "TOKEN",
                    "source": { "type": "directSecret", "secretId": "s" },
                }))
                .is_err()
        );
        for source in [
            json!({ "type": "credential", "credentialId": "repo-token" }),
            json!({ "type": "providerKey", "providerId": "model:openai" }),
        ] {
            let binding = EnvironmentCredentials
                .normalize(json!({
                    "environmentId": "build-box",
                    "envName": "TOKEN",
                    "source": source.clone(),
                }))
                .unwrap();
            assert_eq!(binding["source"], source);
        }
        assert!(
            Profiles
                .normalize(json!({
                    "profileId": "p",
                    "instructions": { "type": "textRef", "blobRef": "sha256:00" },
                }))
                .is_err()
        );
    }
}
