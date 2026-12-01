//! Planning and applying a document.
//!
//! Four phases, and nothing is written before the last one:
//!
//! 1. load: check every entry against its input type and the references
//!    between entries;
//! 2. read: resolve secret sources, find the universe, read the current
//!    state of the sections the document contains;
//! 3. plan: compare each entry with the current state;
//! 4. write: call the write method of each entry that differs, in
//!    dependency order.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    document::{Document, LoadedDocument, SecretSource, source_field},
    resources::{
        Credentials, EnvironmentCredentials, EnvironmentProviders, Environments, Live, McpServers,
        ModelDefaults, Profiles, Providers, RegistrationKeys, Resource, Target, Wanted,
    },
};
use crate::{api_client::HttpAgentApi, connection::ResolvedConnection};

/// The sections of a universe document, in the order they are written:
/// what is referenced comes before what references it.
pub(crate) fn universe_resources() -> Vec<Box<dyn Resource>> {
    vec![
        Box::new(Credentials),
        Box::new(Providers),
        Box::new(ModelDefaults),
        Box::new(McpServers),
        Box::new(EnvironmentProviders),
        Box::new(RegistrationKeys),
        Box::new(Environments),
        Box::new(EnvironmentCredentials),
        Box::new(Profiles),
    ]
}

/// One checked entry of a document.
struct Entry {
    id: String,
    body: Value,
    secret: Option<SecretSource>,
}

/// What `apply` does, or would do, to one resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Action {
    Create,
    Update,
    Remove,
    Unchanged,
    /// The document asks for something `apply` will not do.
    Conflict,
    /// The write was attempted and refused.
    Failed,
}

impl Action {
    fn changes(self) -> bool {
        matches!(self, Self::Create | Self::Update | Self::Remove)
    }

    /// The word for a planned step, and for one that was carried out.
    fn label(self, done: bool) -> &'static str {
        match (self, done) {
            (Self::Create, false) => "create",
            (Self::Create, true) => "created",
            (Self::Update, false) => "update",
            (Self::Update, true) => "updated",
            (Self::Remove, false) => "remove",
            (Self::Remove, true) => "removed",
            (Self::Unchanged, _) => "unchanged",
            (Self::Conflict, _) => "conflict",
            (Self::Failed, _) => "failed",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Step {
    /// `universe <handle>`.
    pub subject: String,
    pub section: &'static str,
    pub id: String,
    pub action: Action,
    /// The fields that differ, for an update.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
    /// The stored secret differs from the supplied one.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub secret_replaced: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Set once `apply` carried the step out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
    #[serde(skip)]
    pub(super) work: Option<Work>,
}

/// A universe to create, as the document and the command describe it.
#[derive(Clone, Debug)]
pub(super) struct Creation {
    handle: String,
    protected: bool,
    metadata: Value,
    initial_owner: Option<Value>,
    name: String,
    universe_id: uuid::Uuid,
    /// The handle of the organization the document names, if any.
    organization: Option<String>,
}

/// What a step needs to be carried out.
#[derive(Clone, Debug)]
pub(super) enum Work {
    Platform(super::platform::PlatformWork),
    ConfigureUniverse {
        configuration: Value,
    },
    CreateUniverse(Creation),
    Write {
        resource: usize,
        entry: Value,
        secret: Option<String>,
        live: Option<Live>,
    },
    Remove {
        resource: usize,
        live: Live,
    },
}

impl Step {
    pub(super) fn new(
        subject: &str,
        section: &'static str,
        id: impl Into<String>,
        action: Action,
    ) -> Self {
        Self {
            subject: subject.to_owned(),
            section,
            id: id.into(),
            action,
            fields: Vec::new(),
            secret_replaced: false,
            message: None,
            done: false,
            work: None,
        }
    }

    pub(super) fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// One line for people: `update  mcpServers/tracker (serverUrl, secret)`.
    pub(crate) fn line(&self) -> String {
        let mut details = self.fields.clone();
        if self.secret_replaced {
            details.push("secret".to_owned());
        }
        let mut line = format!(
            "  {:<11} {}/{}",
            self.action.label(self.done),
            self.section,
            self.id
        );
        if !details.is_empty() && self.action == Action::Update {
            line.push_str(&format!(" ({})", details.join(", ")));
        }
        if let Some(message) = &self.message {
            line.push_str(&format!(": {message}"));
        }
        line
    }
}

/// The plan for one document and what is needed to carry it out.
pub(crate) struct DocumentPlan {
    pub subject: String,
    pub steps: Vec<Step>,
    target: Target,
    resources: Vec<Box<dyn Resource>>,
}

impl DocumentPlan {
    pub(crate) fn has_changes(&self) -> bool {
        self.steps.iter().any(|step| step.action.changes())
    }

    pub(crate) fn has_conflicts(&self) -> bool {
        self.steps
            .iter()
            .any(|step| step.action == Action::Conflict)
    }
}

/// Phase 1 alone for a universe document: every entry is checked against
/// its input type. Needs no connection.
#[cfg(test)]
pub(crate) fn check_universe(document: &super::document::UniverseDocument) -> Result<()> {
    document
        .configuration()
        .validate()
        .map_err(anyhow::Error::msg)?;
    let sections = universe_sections(document)?;
    for resource in universe_resources() {
        if let Some(raw) = sections.get(resource.section()) {
            check_entries(resource.as_ref(), raw)?;
        }
    }
    Ok(())
}

/// Phases 1 to 3 for one document.
pub(crate) async fn plan_with_owner(
    base: &ResolvedConnection,
    loaded: &LoadedDocument,
    initial_owner: Option<Value>,
    requested_universe_id: Option<uuid::Uuid>,
    declared: &super::platform::Declared,
) -> Result<DocumentPlan> {
    let subject = loaded.subject();
    let document = match &loaded.document {
        Document::Organization(organization) => {
            let target = connect(base, None).await?;
            let steps = super::platform::plan_organization(
                base,
                &target,
                &subject,
                organization,
                loaded.directory(),
            )
            .await?;
            return Ok(DocumentPlan {
                subject,
                steps,
                target,
                resources: Vec::new(),
            });
        }
        Document::Universe(document) => document,
    };
    if document.organization.is_some() || document.access.is_some() {
        super::platform::require_platform(base, &format!("{subject}: organization and access"))?;
    }
    let (resources, sections, handle) = (
        universe_resources(),
        universe_sections(document)?,
        Some(document.handle.clone()),
    );

    let configuration = {
        let configuration = document.configuration();
        configuration.validate().map_err(anyhow::Error::msg)?;
        serde_json::to_value(configuration)?
    };
    // Phase 1: every entry is checked before anything is read or written.
    let mut entries: BTreeMap<&'static str, Vec<Entry>> = BTreeMap::new();
    for resource in &resources {
        let Some(raw) = sections.get(resource.section()) else {
            continue;
        };
        entries.insert(resource.section(), check_entries(resource.as_ref(), raw)?);
    }
    let defined: BTreeMap<&'static str, BTreeSet<String>> = entries
        .iter()
        .map(|(section, entries)| {
            (
                *section,
                entries.iter().map(|entry| entry.id.clone()).collect(),
            )
        })
        .collect();

    // Phase 2: secrets first, so a missing one fails before any call.
    let mut secrets: BTreeMap<(&'static str, String), String> = BTreeMap::new();
    let mut missing = Vec::new();
    for (section, entries) in &entries {
        for entry in entries {
            let Some(source) = &entry.secret else {
                continue;
            };
            match source.resolve(loaded.directory()) {
                Ok(value) => {
                    secrets.insert((section, entry.id.clone()), value);
                }
                Err(error) => missing.push(format!("{section}/{}: {error:#}", entry.id)),
            }
        }
    }
    if !missing.is_empty() {
        bail!(
            "{subject}: secrets are missing, nothing was read or written:\n  {}",
            missing.join("\n  ")
        );
    }

    let target = connect(base, handle.as_deref()).await?;
    if let (Some(requested), Some(existing)) =
        (requested_universe_id, target.universe_id.as_deref())
    {
        anyhow::ensure!(
            requested.to_string() == existing,
            "--universe-id differs from the existing universe UUID"
        );
    }
    let mut steps = Vec::new();
    if let Some(handle) = &handle
        && target.universe_id.is_none()
    {
        if base.is_platform() {
            anyhow::ensure!(
                document.organization.is_some() || base.selected_organization().is_some(),
                "Platform creation requires the document's organization, --organization ID or platform organization use ID"
            );
        } else {
            anyhow::ensure!(
                initial_owner.is_none(),
                "initial Owner applies only to Platform provisioning"
            );
        }
        let universe_id = requested_universe_id.unwrap_or_else(uuid::Uuid::new_v4);
        let mut step = Step::new(&subject, "universe", handle, Action::Create).with_message(
            format!("universeId {universe_id}; retry with --universe-id {universe_id}"),
        );
        step.work = Some(Work::CreateUniverse(Creation {
            handle: handle.clone(),
            initial_owner,
            universe_id,
            name: configuration["displayName"]
                .as_str()
                .unwrap_or(handle)
                .to_owned(),
            protected: configuration["protected"].as_bool().unwrap_or(true),
            metadata: configuration
                .get("metadata")
                .cloned()
                .unwrap_or_else(|| json!({})),
            organization: document.organization.clone(),
        }));
        steps.push(step);
    }
    let home =
        if base.is_platform() && (document.organization.is_some() || document.access.is_some()) {
            let (home, conflict) = super::platform::check_home(
                &target,
                &subject,
                document.organization.as_deref(),
                declared,
            )
            .await?;
            steps.extend(conflict);
            home
        } else {
            None
        };

    if configuration
        .as_object()
        .is_some_and(|fields| !fields.is_empty())
        && (target.exists() || (!base.is_platform() && configuration.get("displayName").is_some()))
    {
        let current = if target.exists() {
            target
                .call(
                    "deployment/universes/read",
                    json!({"universe": target.universe_id}),
                )
                .await?["universe"]
                .clone()
        } else {
            // Creation already applies metadata and protection. Only the
            // direct runtime needs a separate display-name update.
            let mut created = configuration.clone();
            created.as_object_mut().unwrap().remove("displayName");
            created
        };
        let fields: Vec<String> = configuration
            .as_object()
            .unwrap()
            .iter()
            .filter(|(field, value)| current.get(*field) != Some(*value))
            .map(|(field, _)| field.clone())
            .collect();
        let mut step = Step::new(
            &subject,
            "universeConfiguration",
            handle.as_deref().unwrap_or_default(),
            if fields.is_empty() {
                Action::Unchanged
            } else {
                Action::Update
            },
        );
        if !fields.is_empty() {
            let changed = fields
                .iter()
                .map(|field| (field.clone(), configuration[field].clone()))
                .collect::<serde_json::Map<_, _>>();
            step.fields = fields;
            step.work = Some(Work::ConfigureUniverse {
                configuration: Value::Object(changed),
            });
        }
        steps.push(step);
    }

    let mut state: BTreeMap<&'static str, BTreeMap<String, Live>> = BTreeMap::new();
    for resource in &resources {
        let Some(section_entries) = entries.get(resource.section()) else {
            continue;
        };
        let wanted = wanted_for(resource.as_ref(), section_entries, &sections);
        let live = resource
            .read(&target, &wanted)
            .await
            .with_context(|| format!("{subject}: read {}", resource.section()))?;
        state.insert(resource.section(), live);
    }
    check_references(
        &subject, &resources, &entries, &defined, &target, &mut state,
    )
    .await?;
    check_bound_credentials(&subject, &entries, &state)?;

    // Phase 3.
    for (index, resource) in resources.iter().enumerate() {
        let Some(section_entries) = entries.get(resource.section()) else {
            continue;
        };
        let live = &state[resource.section()];
        for entry in section_entries {
            let secret = secrets
                .get(&(resource.section(), entry.id.clone()))
                .cloned();
            steps.push(
                plan_entry(
                    &subject,
                    index,
                    resource.as_ref(),
                    &target,
                    entry,
                    secret,
                    live.get(&entry.id),
                )
                .await?,
            );
        }
        if resource.owns_scope() {
            let listed: BTreeSet<&str> = section_entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect();
            for (id, existing) in live {
                if !listed.contains(id.as_str()) {
                    let mut step = Step::new(&subject, resource.section(), id, Action::Remove);
                    step.work = Some(Work::Remove {
                        resource: index,
                        live: existing.clone(),
                    });
                    steps.push(step);
                }
            }
        }
    }
    if base.is_platform()
        && !base
            .principal
            .as_ref()
            .is_some_and(|principal| principal.platform_admin)
    {
        for step in &mut steps {
            if step.section == "environmentProviders" && step.action.changes() {
                step.action = Action::Conflict;
                step.work = None;
                step.message = Some(
                    "changing deployment provider admission requires Platform Admin; have an administrator manage this binding, or omit environmentProviders from this document"
                        .to_owned(),
                );
            }
        }
    }
    if let Some(access) = &document.access {
        steps.extend(
            super::platform::plan_access(
                &target,
                &subject,
                &document.handle,
                access,
                home.as_ref(),
                declared,
            )
            .await
            .with_context(|| format!("{subject}: read access"))?,
        );
    }
    Ok(DocumentPlan {
        subject,
        steps,
        target,
        resources,
    })
}

/// Phase 4. Stops at the first refusal; every write is safe to repeat, so
/// running `apply` again continues from there.
pub(crate) async fn apply(plan: &mut DocumentPlan) -> Result<()> {
    if plan.has_conflicts() {
        bail!(
            "{}: the document asks for changes apply will not make; nothing was written",
            plan.subject
        );
    }
    for index in 0..plan.steps.len() {
        let Some(work) = plan.steps[index].work.clone() else {
            continue;
        };
        let result = match work {
            Work::Platform(work) => super::platform::run(&plan.target, work).await,
            Work::ConfigureUniverse { mut configuration } => {
                configuration["universe"] = json!(plan.target.universe_id);
                plan.target
                    .call("deployment/universes/configuration/put", configuration)
                    .await
                    .map(drop)
            }
            Work::CreateUniverse(creation) => create_universe(&mut plan.target, creation).await,
            Work::Write {
                resource,
                entry,
                secret,
                live,
            } => {
                plan.resources[resource]
                    .write(&plan.target, &entry, secret.as_deref(), live.as_ref())
                    .await
            }
            Work::Remove { resource, live } => {
                let id = plan.steps[index].id.clone();
                plan.resources[resource]
                    .remove(&plan.target, &id, &live)
                    .await
            }
        };
        match result {
            Ok(()) => plan.steps[index].done = true,
            Err(error) => {
                let step = &mut plan.steps[index];
                step.action = Action::Failed;
                step.message = Some(format!("{error:#}"));
                bail!(
                    "{}: {}/{} failed; later changes were not attempted. Run `config apply` again once it is resolved.",
                    plan.subject,
                    step.section,
                    step.id
                );
            }
        }
    }
    Ok(())
}

async fn create_universe(target: &mut Target, creation: Creation) -> Result<()> {
    let Creation {
        handle,
        protected,
        metadata,
        initial_owner,
        name,
        universe_id,
        organization,
    } = creation;
    let handle = handle.as_str();
    let platform = target.api.connection().is_platform();
    eprintln!(
        "Provisioning universe {handle}: {universe_id}. Retry this document with --universe-id {universe_id} if interrupted."
    );
    let mut params = json!({ "universeId": universe_id.to_string(), "handle": handle, "protected":protected,"metadata":metadata });
    let response = if platform {
        params["organizationId"] = json!(match &organization {
            Some(handle) => super::platform::organization_id(target, handle).await?,
            None => target
                .api
                .connection()
                .selected_organization()
                .context("Platform creation needs an organization")?
                .to_owned(),
        });
        params["name"] = json!(name);
        if let Some(owner) = initial_owner {
            params["initialOwner"] = owner;
        }
        target
            .api
            .call_platform("platform/universes/create", params)
            .await?
    } else {
        target.call("deployment/universes/create", params).await?
    };
    let created_id = response["universe"][if platform {
        "lightspeedUniverseId"
    } else {
        "universeId"
    }]
    .as_str()
    .context("server did not return the created universe")?;
    anyhow::ensure!(
        created_id == universe_id.to_string(),
        "server returned a different universe UUID than requested"
    );
    target.select_universe(created_id.to_owned());
    Ok(())
}

/// Resolve the document's handle and pin the client to the universe's UUID.
pub(crate) async fn connect(base: &ResolvedConnection, handle: Option<&str>) -> Result<Target> {
    let Some(handle) = handle else {
        return Ok(Target {
            api: HttpAgentApi::with_connection(base.clone()),
            universe_id: None,
            deployment: true,
        });
    };
    let api = HttpAgentApi::with_connection(ResolvedConnection {
        universe: Some(handle.to_owned()),
        ..base.clone()
    });
    let read = api
        .request::<Value, Value>("deployment/universes/read", json!({ "universe": handle }))
        .await;
    let universe_id = match read {
        Ok(outcome) => Some(
            outcome["universe"]["universeId"]
                .as_str()
                .context("server did not return the existing universe UUID")?
                .to_owned(),
        ),
        Err(error) if error.kind == api::AgentApiErrorKind::NotFound => None,
        Err(error) if error.kind == api::AgentApiErrorKind::Forbidden => {
            bail!(
                "universe {handle}: {error}. Configuration commands need permission to access this universe"
            )
        }
        Err(error) => bail!("universe {handle}: {error}"),
    };
    let mut target = Target {
        api,
        universe_id: None,
        deployment: false,
    };
    if let Some(universe_id) = universe_id {
        target.select_universe(universe_id);
    }
    Ok(target)
}

/// The raw entries of each section. Model defaults become one entry per
/// slot, and the credential lists of environments one entry per binding.
fn universe_sections(
    document: &super::document::UniverseDocument,
) -> Result<BTreeMap<&'static str, Vec<Value>>> {
    let mut sections: BTreeMap<&'static str, Vec<Value>> = BTreeMap::new();
    let mut put = |section: &'static str, entries: &Option<Vec<Value>>| {
        if let Some(entries) = entries {
            sections.insert(section, entries.clone());
        }
    };
    put("credentials", &document.credentials);
    put("providers", &document.providers);
    put("mcpServers", &document.mcp_servers);
    put("environmentProviders", &document.environment_providers);
    put("registrationKeys", &document.registration_keys);
    put("environments", &document.environments);
    put("profiles", &document.profiles);
    if let Some(defaults) = &document.model_defaults {
        sections.insert(
            "modelDefaults",
            defaults
                .iter()
                .map(|(slot, model)| json!({ "slot": slot, "model": model }))
                .collect(),
        );
    }
    if let Some(environments) = &document.environments {
        let mut bindings = Vec::new();
        let mut owned = false;
        for environment in environments {
            let Some(credentials) = environment.get("credentials") else {
                continue;
            };
            owned = true;
            let environment_id = environment["environmentId"].clone();
            let credentials = credentials.as_array().with_context(|| {
                format!("environments/{environment_id}: credentials must be a list")
            })?;
            for credential in credentials {
                let mut binding = credential.clone();
                let Some(fields) = binding.as_object_mut() else {
                    bail!("environments/{environment_id}: a credential must be an object");
                };
                if fields.contains_key("environmentId") {
                    bail!(
                        "environments/{environment_id}: unknown field `environmentId` in a credential; it is the environment it is listed under"
                    );
                }
                fields.insert("environmentId".to_owned(), environment_id.clone());
                bindings.push(binding);
            }
        }
        if owned {
            sections.insert("environments.credentials", bindings);
        }
    }
    Ok(sections)
}

/// Phase 1 for one section: take the secret source out of each entry, refuse
/// what a document must not hold, and normalize.
fn check_entries(resource: &dyn Resource, raw: &[Value]) -> Result<Vec<Entry>> {
    let section = resource.section();
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for (position, raw_entry) in raw.iter().enumerate() {
        let mut body = raw_entry.clone();
        let label = resource
            .id_of(&body)
            .map(|id| format!("{section}/{id}"))
            .unwrap_or_else(|| format!("{section}[{position}]"));
        let Some(fields) = body.as_object_mut() else {
            bail!("{label}: an entry must be an object");
        };
        for mechanic in ["dryRun", "expectedRevision", "requestId"] {
            if fields.contains_key(mechanic) {
                bail!("{label}: unknown field `{mechanic}`; apply supplies it");
            }
        }
        let mut secret = None;
        if let Some(field) = resource.secret_field() {
            if fields.contains_key(field) {
                bail!(
                    "{label}: a document never holds a secret; name where `{field}` comes from with `{}`",
                    source_field(field)
                );
            }
            match fields.remove(&source_field(field)) {
                Some(source) => {
                    secret = Some(serde_json::from_value::<SecretSource>(source).map_err(
                        |error| {
                            anyhow!(
                                "{label}: `{}` must be {{ env: NAME }} or {{ file: PATH }}: {error}",
                                source_field(field)
                            )
                        },
                    )?);
                }
                None if resource.secret_required() => bail!(
                    "{label}: `{}` is missing; it names where the secret comes from",
                    source_field(field)
                ),
                None => {}
            }
        }
        let body = resource
            .normalize(body)
            .map_err(|error| anyhow!("{label}: {error:#}"))?;
        let id = resource
            .id_of(&body)
            .with_context(|| format!("{label}: `{}` is missing", resource.id_field()))?;
        if !seen.insert(id.clone()) {
            bail!("{section}/{id} is declared twice");
        }
        entries.push(Entry { id, body, secret });
    }
    Ok(entries)
}

/// Which resources a section's read is for.
fn wanted_for(
    resource: &dyn Resource,
    entries: &[Entry],
    sections: &BTreeMap<&'static str, Vec<Value>>,
) -> Wanted {
    if resource.owns_scope() {
        // The environments whose `credentials` list the document owns.
        return Wanted::only(
            sections
                .get("environments")
                .into_iter()
                .flatten()
                .filter(|environment| environment.get("credentials").is_some())
                .filter_map(|environment| environment["environmentId"].as_str())
                .map(str::to_owned),
        );
    }
    Wanted::only(entries.iter().map(|entry| entry.id.clone()))
}

/// The resources an entry refers to, as (section, id).
fn references(section: &str, entry: &Value) -> Vec<(&'static str, String)> {
    let mut found = Vec::new();
    let mut add = |section: &'static str, id: &Value| {
        if let Some(id) = id.as_str() {
            found.push((section, id.to_owned()));
        }
    };
    match section {
        "providers" => {
            add("credentials", &entry["config"]["grantId"]);
            // An endpoint header may carry a credential's token.
            for header in entry["config"]["endpoint"]["headers"]
                .as_object()
                .into_iter()
                .flatten()
            {
                add("credentials", &header.1["grantId"]);
            }
        }
        "mcpServers" => {
            add("credentials", &entry["credential"]["grantId"]);
            for header in entry["headers"].as_object().into_iter().flatten() {
                add("credentials", &header.1["grantId"]);
            }
        }
        "environments" => {
            if entry["source"]["type"] == "registered" {
                add("registrationKeys", &entry["source"]["registrationKeyId"]);
            }
        }
        "environments.credentials" => {
            add("credentials", &entry["source"]["grantId"]);
            add("providers", &entry["source"]["providerId"]);
        }
        "profiles" => {
            for attachment in entry["config"]["features"]["environments"]["environments"]
                .as_array()
                .into_iter()
                .flatten()
            {
                add("environments", &attachment["environmentId"]);
            }
        }
        _ => {}
    }
    found
}

/// A reference must resolve to an entry of the document or to a resource
/// that already exists in the target.
async fn check_references(
    subject: &str,
    resources: &[Box<dyn Resource>],
    entries: &BTreeMap<&'static str, Vec<Entry>>,
    defined: &BTreeMap<&'static str, BTreeSet<String>>,
    target: &Target,
    state: &mut BTreeMap<&'static str, BTreeMap<String, Live>>,
) -> Result<()> {
    let mut dangling = Vec::new();
    for (section, section_entries) in entries {
        for entry in section_entries {
            for (referenced, id) in references(section, &entry.body) {
                if defined.get(referenced).is_some_and(|ids| ids.contains(&id)) {
                    continue;
                }
                let known = match state.get(referenced) {
                    Some(live) if live.contains_key(&id) => true,
                    _ => {
                        // The section is not in the document, or the read
                        // was limited to the document's own entries.
                        let resource = resources
                            .iter()
                            .find(|resource| resource.section() == referenced)
                            .context("referenced section has no resource")?;
                        let live = resource
                            .read(target, &Wanted::only([id.clone()]))
                            .await
                            .with_context(|| format!("{subject}: read {referenced}"))?;
                        let known = live.contains_key(&id);
                        state.entry(referenced).or_default().extend(live);
                        known
                    }
                };
                if !known {
                    dangling.push(format!(
                        "{section}/{} refers to {referenced}/{id}, which is neither in the document nor in the target",
                        entry.id
                    ));
                }
            }
        }
    }
    if !dangling.is_empty() {
        bail!(
            "{subject}: unresolved references, nothing was written:\n  {}",
            dangling.join("\n  ")
        );
    }
    Ok(())
}

/// What a document binds into an environment must be something the runtime
/// will bind: commands on the machine receive the plain value, so a
/// credential has to be retrievable, and the only provider credential that
/// may be bound is a model provider's API key. The runtime refuses anything
/// else when the binding is written; this refuses the document before
/// anything is written. Runs after the references are resolved, so a
/// credential or provider that is only in the target has been read.
fn check_bound_credentials(
    subject: &str,
    entries: &BTreeMap<&'static str, Vec<Entry>>,
    state: &BTreeMap<&'static str, BTreeMap<String, Live>>,
) -> Result<()> {
    let declared = |section: &str, id: &str| -> Option<&Value> {
        entries
            .get(section)
            .and_then(|declared| declared.iter().find(|entry| entry.id == id))
            .map(|entry| &entry.body)
    };
    let stored = |section: &str, id: &str| -> Option<&Value> {
        state
            .get(section)
            .and_then(|live| live.get(id))
            .map(|live| &live.entry)
    };
    // The resource as the document declares it, or else as it is now.
    let resource = |section: &str, id: &str| declared(section, id).or_else(|| stored(section, id));
    let mut refused = Vec::new();
    for binding in entries
        .get("environments.credentials")
        .into_iter()
        .flatten()
    {
        let source = &binding.body["source"];
        if let Some(grant_id) = source["grantId"].as_str()
            && let Some(fix) = brokered_binding_fix(
                grant_id,
                declared("credentials", grant_id),
                stored("credentials", grant_id),
            )
        {
            refused.push(format!(
                "environments.credentials/{} binds credentials/{grant_id}, {fix}",
                binding.id
            ));
        }
        if let Some(provider_id) = source["providerId"].as_str()
            && let Some(kind) = resource("providers", provider_id)
                .and_then(|provider| provider["config"]["type"].as_str())
            && kind != "modelApiKey"
        {
            let fix = if kind == "githubApp" {
                "is a GitHub App, whose private key cannot be bound. Bind a retrievable GitHub App installation credential instead, which supplies a short-lived installation token"
            } else {
                "is not a model API key provider. Only a model provider's stored API key can be bound"
            };
            refused.push(format!(
                "environments.credentials/{} binds the credential of providers/{provider_id}, which {fix}",
                binding.id
            ));
        }
    }
    if !refused.is_empty() {
        bail!(
            "{subject}: credentials that cannot be bound into an environment, nothing was written:\n  {}",
            refused.join("\n  ")
        );
    }
    Ok(())
}

/// Why a bound credential cannot be bound and what to write instead, or
/// `None` when it can. Exposure is fixed once a credential exists, so the fix
/// depends on what is stored: a credential that is already retrievable (an
/// upgrade makes every bound credential so) only needs the document to say
/// it, while a stored brokered one cannot be turned and needs a new id.
fn brokered_binding_fix(
    grant_id: &str,
    declared: Option<&Value>,
    stored: Option<&Value>,
) -> Option<String> {
    const BROKERED: &str = "which is brokered: its value never leaves the runtime";
    const NEW_ID: &str = "Exposure cannot change once a credential exists, so declare a retrievable credential under a new id and bind that one";
    fn exposure(credential: Option<&Value>) -> Option<&str> {
        credential.and_then(|credential| credential["exposure"].as_str())
    }
    match (exposure(declared), exposure(stored)) {
        (Some("brokered"), Some("retrievable")) => Some(format!(
            "which the document declares as brokered although it is stored as retrievable. Add `exposure: retrievable` to credentials/{grant_id}: that states what is stored, and no new id is needed"
        )),
        (Some("brokered"), Some(_)) => Some(format!(
            "{BROKERED}. {NEW_ID}, with `exposure: retrievable`"
        )),
        (Some("brokered"), None) => Some(format!(
            "{BROKERED}. Declare the credential with `exposure: retrievable`"
        )),
        // Declared retrievable: a stored brokered one is reported as a
        // conflict on the credential itself.
        (Some(_), _) => None,
        (None, Some("brokered")) => Some(format!(
            "{BROKERED}. {NEW_ID}, with `exposure: retrievable`"
        )),
        (None, _) => None,
    }
}

/// Phase 3 for one entry.
async fn plan_entry(
    subject: &str,
    index: usize,
    resource: &dyn Resource,
    target: &Target,
    entry: &Entry,
    secret: Option<String>,
    live: Option<&Live>,
) -> Result<Step> {
    let section = resource.section();
    let write = |action: Action, live: Option<&Live>| {
        let mut step = Step::new(subject, section, &entry.id, action);
        step.work = Some(Work::Write {
            resource: index,
            entry: entry.body.clone(),
            secret: secret.clone(),
            live: live.cloned(),
        });
        step
    };
    let Some(live) = live else {
        if resource.declares_absence(&entry.body) {
            return Ok(Step::new(subject, section, &entry.id, Action::Unchanged));
        }
        let mut step = write(Action::Create, None);
        step.message = resource.create_note(&entry.id, &entry.body, secret.as_deref());
        return Ok(step);
    };
    if let Some(reason) = &live.blocked {
        return Ok(
            Step::new(subject, section, &entry.id, Action::Conflict).with_message(reason.clone())
        );
    }
    let fields = changed_fields(
        resource,
        &resource.in_target(target, &entry.body),
        &live.entry,
    );
    if let Some(fixed) = fields
        .iter()
        .find(|field| resource.fixed_fields().contains(&field.as_str()))
    {
        // Naming the stored value shows the way out that needs no new id:
        // a document that merely leaves the field out, or states the value
        // the resource had before an upgrade changed it, only has to say
        // what is stored.
        let message = match live.entry.get(fixed.as_str()) {
            Some(Value::Null) | None => format!(
                "`{fixed}` cannot be changed once the resource exists; declare it under a new id"
            ),
            Some(stored) => {
                let stored = stored
                    .as_str()
                    .map_or_else(|| stored.to_string(), str::to_owned);
                format!(
                    "`{fixed}` cannot be changed once the resource exists, and it is stored as `{stored}`; state that value, or declare the resource under a new id"
                )
            }
        };
        return Ok(Step::new(subject, section, &entry.id, Action::Conflict).with_message(message));
    }
    let secret_replaced = if resource.secret_field().is_some() {
        resource
            .secret_differs(target, &entry.body, secret.as_deref(), live)
            .await
            .with_context(|| format!("{subject}: compare the secret of {section}/{}", entry.id))?
    } else {
        false
    };
    if fields.is_empty() && !secret_replaced {
        return Ok(Step::new(subject, section, &entry.id, Action::Unchanged));
    }
    let mut step = write(Action::Update, Some(live));
    step.fields = fields;
    step.secret_replaced = secret_replaced;
    Ok(step)
}

/// The top-level fields in which an entry differs from the current state.
pub(crate) fn changed_fields(resource: &dyn Resource, entry: &Value, live: &Value) -> Vec<String> {
    let mut entry = entry.clone();
    resource.adopt(&mut entry, live);
    let present = |value: &Value, field: &str| value.get(field).filter(|v| !v.is_null()).cloned();
    let fields: BTreeSet<&String> = entry
        .as_object()
        .into_iter()
        .chain(live.as_object())
        .flat_map(|map| map.keys())
        .collect();
    fields
        .into_iter()
        .filter(|field| {
            let declared = present(&entry, field);
            // A document that leaves out a field the server fills in
            // accepts what the server chose.
            if declared.is_none() && resource.server_filled().contains(&field.as_str()) {
                return false;
            }
            declared != present(live, field)
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(resource: &dyn Resource, raw: Value) -> Result<Vec<Entry>> {
        check_entries(resource, raw.as_array().unwrap())
    }

    #[test]
    fn model_provider_aliases_share_a_registry_id_and_github_app_ids_stay_literal() {
        let model = json!({ "providerId": "router", "config": { "type": "modelOAuth", "grantId": "login" } });
        let legacy = json!({ "providerId": "model:router", "config": model["config"] });
        let github =
            json!({ "providerId": "router", "config": { "type": "githubApp", "appId": "12345" } });
        let declared = entries(&Providers, json!([model, github])).unwrap();
        assert_eq!(declared[0].id, "model:router");
        assert_eq!(declared[0].body, legacy);
        assert_eq!(declared[1].id, "router");

        let error = entries(&Providers, json!([model, legacy]))
            .err()
            .expect("duplicate provider");
        assert_eq!(
            error.to_string(),
            "providers/model:router is declared twice"
        );
    }

    #[test]
    fn a_secret_is_named_by_its_source_and_never_written_in_the_document() {
        let checked = entries(
            &Credentials,
            json!([{ "grantId": "tracker-token", "tokenFrom": { "env": "TRACKER_TOKEN" } }]),
        )
        .unwrap();
        assert_eq!(checked[0].id, "tracker-token");
        assert_eq!(
            checked[0].secret,
            Some(SecretSource::Env("TRACKER_TOKEN".to_owned()))
        );
        assert!(checked[0].body.get("tokenFrom").is_none());
        assert!(checked[0].body.get("token").is_none());

        for (raw, expected) in [
            (
                json!([{ "grantId": "t", "token": "plaintext" }]),
                "never holds a secret",
            ),
            (
                json!([{ "grantId": "t", "tokenFrom": { "vault": "x" } }]),
                "must be { env: NAME } or { file: PATH }",
            ),
            (
                json!([{ "grantId": "t", "tokenFrom": { "env": "T" }, "dryRun": true }]),
                "unknown field `dryRun`",
            ),
            (
                json!([
                    { "grantId": "t", "tokenFrom": { "env": "T" } },
                    { "grantId": "t", "tokenFrom": { "env": "T" } }
                ]),
                "declared twice",
            ),
        ] {
            let error = format!("{:#}", entries(&Credentials, raw).err().expect(expected));
            assert!(error.contains(expected), "{error}");
        }
        // A credential may leave its token out; its value is managed elsewhere.
        let kept = entries(&Credentials, json!([{ "grantId": "t" }])).unwrap();
        assert_eq!(kept[0].secret, None);
        // A provider's credential is optional.
        let provider = entries(
            &Providers,
            json!([{
                "providerId": "model:local",
                "config": { "type": "modelEndpoint", "endpoint": { "baseUrl": "http://127.0.0.1:1/v1", "apiKinds": ["openai:completions"] } },
            }]),
        )
        .unwrap();
        assert_eq!(provider[0].secret, None);
    }

    #[test]
    fn only_fields_that_differ_are_reported_and_server_choices_are_accepted() {
        let declared = RegistrationKeys
            .normalize(json!({
                "registrationKeyId": "runners",
                "displayName": "Runners",
                "identityMode": "persistent",
                "declaredOnly": true,
            }))
            .unwrap();
        let live = json!({
            "registrationKeyId": "runners",
            "displayName": "Runners",
            "identityMode": "persistent",
            "declaredOnly": true,
            // The server's default, which the document did not state.
            "ephemeralDisconnectGraceMs": 300000,
        });
        assert!(changed_fields(&RegistrationKeys, &declared, &live).is_empty());

        let edited = json!({
            "registrationKeyId": "runners",
            "displayName": "Renamed in the UI",
            "identityMode": "persistent",
            "maxActiveEnvironments": 9,
            "ephemeralDisconnectGraceMs": 300000,
        });
        assert_eq!(
            changed_fields(&RegistrationKeys, &declared, &edited),
            ["declaredOnly", "displayName", "maxActiveEnvironments"]
        );

        // A stated value is compared even when the server would fill it in.
        let stated = RegistrationKeys
            .normalize(json!({
                "registrationKeyId": "runners",
                "displayName": "Runners",
                "identityMode": "persistent",
                "declaredOnly": true,
                "ephemeralDisconnectGraceMs": 60000,
            }))
            .unwrap();
        assert_eq!(
            changed_fields(&RegistrationKeys, &stated, &live),
            ["ephemeralDisconnectGraceMs"]
        );
    }

    /// A document's target, for what depends only on whether it is the
    /// deployment. Nothing is sent.
    fn target(deployment: bool) -> Target {
        Target {
            api: HttpAgentApi::with_connection(Default::default()),
            universe_id: (!deployment).then(|| uuid::Uuid::nil().to_string()),
            deployment,
        }
    }

    #[test]
    fn model_defaults_and_environment_credentials_become_entries() {
        let document: super::super::document::UniverseDocument = serde_json::from_value(json!({
            "schemaVersion": 1,
            "kind": "universe",
            "handle": "research",
            "modelDefaults": {
                "agentRun": { "providerId": "primary", "apiKind": "openai:completions", "model": "large-1" },
                "speechToText": null,
            },
            "environments": [
                {
                    "environmentId": "build-box",
                    "source": { "type": "registered", "registrationKeyId": "runners", "name": "runner-0" },
                    "credentials": [
                        { "envName": "TRACKER_TOKEN", "source": { "type": "authGrant", "grantId": "tracker-token" } }
                    ],
                },
                { "environmentId": "lab", "source": { "type": "external", "endpoint": "wss://lab/envd" } },
            ],
        }))
        .unwrap();
        let sections = universe_sections(&document).unwrap();
        let defaults = entries(&ModelDefaults, json!(sections["modelDefaults"])).unwrap();
        assert_eq!(defaults.len(), 2);
        assert!(ModelDefaults.declares_absence(&defaults[1].body));

        let bindings = entries(
            &EnvironmentCredentials,
            json!(sections["environments.credentials"]),
        )
        .unwrap();
        assert_eq!(bindings[0].id, "build-box/TRACKER_TOKEN");
        // Only the environment that lists credentials has its bindings
        // owned by the document.
        let environments = entries(&Environments, json!(sections["environments"])).unwrap();
        let wanted = wanted_for(&EnvironmentCredentials, &bindings, &sections);
        assert_eq!(wanted.ids, Some(BTreeSet::from(["build-box".to_owned()])));
        assert!(environments[0].body.get("credentials").is_none());

        assert_eq!(
            references("environments", &environments[0].body),
            [("registrationKeys", "runners".to_owned())]
        );
        // A provider refers to the credential it signs in with and to every
        // credential one of its endpoint headers carries; a plain header
        // refers to nothing.
        let providers = entries(
            &Providers,
            json!([{
                "providerId": "model:router",
                "config": {
                    "type": "modelOAuth",
                    "grantId": "router-sign-in",
                    "endpoint": {
                        "baseUrl": "https://router.example/v1",
                        "apiKinds": ["openai:completions"],
                        "headers": {
                            "X-Api-Key": { "type": "credential", "grantId": "router-key" },
                            "x-title": { "type": "literal", "value": "Lightspeed" }
                        }
                    }
                }
            }]),
        )
        .unwrap();
        assert_eq!(
            references("providers", &providers[0].body),
            [
                ("credentials", "router-sign-in".to_owned()),
                ("credentials", "router-key".to_owned())
            ]
        );
        assert_eq!(
            references("environments.credentials", &bindings[0].body),
            [("credentials", "tracker-token".to_owned())]
        );
    }

    fn checked(
        section: &'static str,
        resource: &dyn Resource,
        raw: Value,
    ) -> (&'static str, Vec<Entry>) {
        (section, entries(resource, raw).unwrap())
    }

    fn live(entry: Value) -> Live {
        Live {
            entry,
            ..Live::default()
        }
    }

    fn bound(source: Value) -> (&'static str, Vec<Entry>) {
        checked(
            "environments.credentials",
            &EnvironmentCredentials,
            json!([{ "environmentId": "build-box", "envName": "TOKEN", "source": source }]),
        )
    }

    #[test]
    fn a_document_cannot_bind_a_brokered_credential_into_an_environment() {
        let binding = || bound(json!({ "type": "authGrant", "grantId": "repo-token" }));
        let declared = |exposure: &str| {
            checked(
                "credentials",
                &Credentials,
                json!([{ "grantId": "repo-token", "exposure": exposure, "tokenFrom": { "env": "T" } }]),
            )
        };

        // Declared in the same document.
        let retrievable = BTreeMap::from([declared("retrievable"), binding()]);
        check_bound_credentials("universe demo", &retrievable, &BTreeMap::new()).unwrap();
        let brokered = BTreeMap::from([declared("brokered"), binding()]);
        let error = check_bound_credentials("universe demo", &brokered, &BTreeMap::new())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("environments.credentials/build-box/TOKEN"),
            "{error}"
        );
        assert!(error.contains("credentials/repo-token"), "{error}");
        assert!(error.contains("`exposure: retrievable`"), "{error}");

        // A credential that leaves exposure out is brokered.
        let defaulted = BTreeMap::from([
            checked(
                "credentials",
                &Credentials,
                json!([{ "grantId": "repo-token", "tokenFrom": { "env": "T" } }]),
            ),
            binding(),
        ]);
        assert!(check_bound_credentials("universe demo", &defaulted, &BTreeMap::new()).is_err());

        // Only in the target: judged as it is stored.
        let only_binding = BTreeMap::from([binding()]);
        let stored = |exposure: &str| {
            BTreeMap::from([(
                "credentials",
                BTreeMap::from([(
                    "repo-token".to_owned(),
                    live(json!({ "grantId": "repo-token", "exposure": exposure })),
                )]),
            )])
        };
        check_bound_credentials("universe demo", &only_binding, &stored("retrievable")).unwrap();
        assert!(
            check_bound_credentials("universe demo", &only_binding, &stored("brokered")).is_err()
        );
    }

    #[test]
    fn the_fix_for_a_brokered_binding_depends_on_what_is_stored() {
        let brokered = json!({ "grantId": "repo-token", "exposure": "brokered" });
        let retrievable = json!({ "grantId": "repo-token", "exposure": "retrievable" });
        let fix = |declared: Option<&Value>, stored: Option<&Value>| {
            brokered_binding_fix("repo-token", declared, stored)
        };

        // Stored as retrievable, as every bound credential is after an
        // upgrade: the document only has to say so.
        let stated = fix(Some(&brokered), Some(&retrievable)).unwrap();
        assert!(
            stated.contains("Add `exposure: retrievable` to credentials/repo-token"),
            "{stated}"
        );
        assert!(stated.contains("no new id is needed"), "{stated}");

        // Stored as brokered: exposure cannot be turned, declared or not.
        for declared in [Some(&brokered), None] {
            let replaced = fix(declared, Some(&brokered)).unwrap();
            assert!(replaced.contains("under a new id"), "{replaced}");
        }

        // Not stored yet: the document decides, and nothing needs a new id.
        let created = fix(Some(&brokered), None).unwrap();
        assert!(created.contains("`exposure: retrievable`"), "{created}");
        assert!(!created.contains("new id"), "{created}");

        // Nothing to fix. A stored brokered credential declared retrievable
        // is the credential's own conflict, and a stored view that is not a
        // token credential is left to the runtime.
        assert_eq!(fix(Some(&retrievable), Some(&retrievable)), None);
        assert_eq!(fix(Some(&retrievable), Some(&brokered)), None);
        assert_eq!(fix(Some(&retrievable), None), None);
        assert_eq!(fix(None, Some(&retrievable)), None);
        assert_eq!(fix(None, Some(&Value::Null)), None);
        assert_eq!(fix(None, None), None);
    }

    #[test]
    fn a_document_binds_a_provider_credential_only_from_a_model_api_key_provider() {
        let provider = |config: Value| {
            BTreeMap::from([(
                "providers",
                BTreeMap::from([(
                    "p".to_owned(),
                    live(json!({ "providerId": "p", "config": config })),
                )]),
            )])
        };
        let binding = BTreeMap::from([bound(
            json!({ "type": "authProviderCredential", "providerId": "p" }),
        )]);

        check_bound_credentials(
            "universe demo",
            &binding,
            &provider(json!({ "type": "modelApiKey" })),
        )
        .unwrap();

        let github = check_bound_credentials(
            "universe demo",
            &binding,
            &provider(json!({ "type": "githubApp", "appId": "1" })),
        )
        .unwrap_err()
        .to_string();
        assert!(github.contains("providers/p"), "{github}");
        assert!(
            github.contains("GitHub App installation credential"),
            "{github}"
        );

        assert!(
            check_bound_credentials(
                "universe demo",
                &binding,
                &provider(json!({ "type": "modelOAuth", "grantId": "g" })),
            )
            .is_err()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_credentials_exposure_cannot_be_changed_by_apply() {
        let declared = entries(
            &Credentials,
            json!([{ "grantId": "repo-token", "exposure": "retrievable", "tokenFrom": { "env": "T" } }]),
        )
        .unwrap()
        .remove(0);
        let stored = live(json!({ "grantId": "repo-token", "exposure": "brokered" }));

        // Refused while planning: nothing is sent, not even the comparison
        // of the token.
        let step = plan_entry(
            "universe demo",
            0,
            &Credentials,
            &target(false),
            &declared,
            Some("token".to_owned()),
            Some(&stored),
        )
        .await
        .unwrap();
        assert_eq!(step.action, Action::Conflict);
        let message = step.message.expect("the conflict says why");
        assert!(
            message.contains("`exposure` cannot be changed"),
            "{message}"
        );
        assert!(message.contains("stored as `brokered`"), "{message}");

        // A document written before bound credentials became retrievable
        // leaves exposure out. The conflict names the stored value, which is
        // all the document has to state.
        let outdated = entries(
            &Credentials,
            json!([{ "grantId": "repo-token", "tokenFrom": { "env": "T" } }]),
        )
        .unwrap()
        .remove(0);
        let upgraded = live(json!({ "grantId": "repo-token", "exposure": "retrievable" }));
        let step = plan_entry(
            "universe demo",
            0,
            &Credentials,
            &target(false),
            &outdated,
            Some("token".to_owned()),
            Some(&upgraded),
        )
        .await
        .unwrap();
        assert_eq!(step.action, Action::Conflict);
        let message = step.message.expect("the conflict says why");
        assert!(message.contains("stored as `retrievable`"), "{message}");
        assert!(message.contains("state that value"), "{message}");
    }
    #[tokio::test(flavor = "current_thread")]
    async fn a_credential_without_its_token_is_written_without_a_value() {
        let declared = entries(
            &Credentials,
            json!([{ "grantId": "tracker-token", "displayName": "Tracker" }]),
        )
        .unwrap()
        .remove(0);
        // The target is unreachable: no step may ask the runtime to compare
        // a token, since none is declared.
        let plan = |stored: Option<Live>| {
            let declared = &declared;
            async move {
                plan_entry(
                    "universe demo",
                    0,
                    &Credentials,
                    &target(false),
                    declared,
                    None,
                    stored.as_ref(),
                )
                .await
                .unwrap()
            }
        };
        let written = |step: &Step| match &step.work {
            Some(Work::Write { entry, secret, .. }) => (entry.clone(), secret.clone()),
            other => panic!("expected a write, found {other:?}"),
        };

        // Settings as stored: unchanged, and nothing is sent.
        let step = plan(Some(live(declared.body.clone()))).await;
        assert_eq!(step.action, Action::Unchanged);
        assert!(step.work.is_none());

        // Other settings are updated without a token, which keeps the value.
        let renamed = with_field(&declared.body, "displayName", json!("Old tracker"));
        let step = plan(Some(live(renamed))).await;
        assert_eq!(step.action, Action::Update);
        assert_eq!(step.fields, ["displayName"]);
        assert!(!step.secret_replaced);
        assert_eq!(step.message, None);
        assert_eq!(written(&step).1, None);
        assert_eq!(
            step.line(),
            "  update      credentials/tracker-token (displayName)"
        );

        // A missing credential is created without a value, and the plan
        // says so.
        let step = plan(None).await;
        assert_eq!(step.action, Action::Create);
        let (entry, secret) = written(&step);
        assert_eq!(secret, None);
        assert_eq!(
            step.line(),
            "  create      credentials/tracker-token: no value; set it in the UI or with `lightspeed credential replace tracker-token`"
        );
        let params = Credentials::params(&entry, None, false);
        assert!(params.get("token").is_none(), "{params}");
        assert_eq!(params["displayName"], "Tracker");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_model_provider_without_its_key_is_written_without_one() {
        let declared = entries(
            &Providers,
            json!([{
                "providerId": "openai",
                "displayName": "OpenAI",
                "config": { "type": "modelApiKey" },
            }]),
        )
        .unwrap()
        .remove(0);
        assert_eq!(declared.secret, None);
        // The target is unreachable: no step may ask the runtime to compare
        // a key, since none is declared.
        let plan = |stored: Option<Live>| {
            let declared = &declared;
            async move {
                plan_entry(
                    "universe demo",
                    0,
                    &Providers,
                    &target(false),
                    declared,
                    None,
                    stored.as_ref(),
                )
                .await
                .unwrap()
            }
        };
        let written = |step: &Step| match &step.work {
            Some(Work::Write { entry, secret, .. }) => (entry.clone(), secret.clone()),
            other => panic!("expected a write, found {other:?}"),
        };
        let stored = |entry: Value, has_secret: bool| Live {
            entry,
            has_secret,
            exportable: true,
            ..Live::default()
        };

        // A missing provider is created without its key, and the plan says so.
        let step = plan(None).await;
        assert_eq!(step.action, Action::Create);
        assert_eq!(
            step.line(),
            "  create      providers/model:openai: no API key; set it under Models"
        );
        let (entry, secret) = written(&step);
        assert_eq!(secret, None);
        let params = Providers::params(&entry, None, false);
        assert_eq!(params["providerId"], "model:openai");
        assert!(params.get("credential").is_none(), "{params}");
        assert!(params.get("clearCredential").is_none(), "{params}");

        // Settings as stored, with or without a key: unchanged, nothing sent.
        for has_secret in [true, false] {
            let step = plan(Some(stored(declared.body.clone(), has_secret))).await;
            assert_eq!(step.action, Action::Unchanged);
            assert!(step.work.is_none());
        }

        // Other settings are updated without a key, which keeps the stored
        // one: never "(secret)".
        let renamed = with_field(&declared.body, "displayName", json!("Old name"));
        let step = plan(Some(stored(renamed, true))).await;
        assert_eq!(step.action, Action::Update);
        assert_eq!(step.fields, ["displayName"]);
        assert!(!step.secret_replaced);
        assert_eq!(written(&step).1, None);
        assert_eq!(
            step.line(),
            "  update      providers/model:openai (displayName)"
        );

        // A change of kind drops the key the provider held, and says so.
        let other_kind = with_field(
            &declared.body,
            "config",
            json!({ "type": "modelEndpoint", "endpoint": { "baseUrl": "http://127.0.0.1:1/v1", "apiKinds": ["openai:completions"] } }),
        );
        let step = plan(Some(stored(other_kind, true))).await;
        assert_eq!(step.action, Action::Update);
        assert!(step.secret_replaced);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_provider_that_takes_no_key_is_created_without_a_note() {
        let declared = entries(
            &Providers,
            json!([{
                "providerId": "model:local",
                "config": { "type": "modelEndpoint", "endpoint": { "baseUrl": "http://127.0.0.1:1/v1", "apiKinds": ["openai:completions"] } },
            }]),
        )
        .unwrap()
        .remove(0);
        let step = plan_entry(
            "universe demo",
            0,
            &Providers,
            &target(false),
            &declared,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(step.action, Action::Create);
        assert_eq!(step.message, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_credential_with_its_token_is_created_without_a_note() {
        let declared = entries(
            &Credentials,
            json!([{ "grantId": "tracker-token", "tokenFrom": { "env": "TRACKER_TOKEN" } }]),
        )
        .unwrap()
        .remove(0);
        let step = plan_entry(
            "universe demo",
            0,
            &Credentials,
            &target(false),
            &declared,
            Some("tracker-token-value".to_owned()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(step.action, Action::Create);
        assert_eq!(step.message, None);
        let Some(Work::Write { entry, secret, .. }) = &step.work else {
            panic!("expected a write");
        };
        let params = Credentials::params(entry, secret.as_deref(), false);
        assert_eq!(params["token"], "tracker-token-value");
    }

    fn with_field(entry: &Value, field: &str, value: Value) -> Value {
        let mut entry = entry.clone();
        entry[field] = value;
        entry
    }

    #[test]
    fn a_step_reads_as_one_line() {
        let mut step = Step::new("universe research", "mcpServers", "tracker", Action::Update);
        step.fields = vec!["serverUrl".to_owned()];
        step.secret_replaced = true;
        assert_eq!(
            step.line(),
            "  update      mcpServers/tracker (serverUrl, secret)"
        );
        step.done = true;
        assert!(step.line().starts_with("  updated "));
        let conflict = Step::new("universe research", "profiles", "bot", Action::Conflict)
            .with_message("is revoked");
        assert_eq!(conflict.line(), "  conflict    profiles/bot: is revoked");
    }
}
