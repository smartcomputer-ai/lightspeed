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
    document::{
        Document, LoadedDocument, MAX_SHARED_VAULTS, SecretSource, VaultDocument, VaultRuleEntry,
        VaultRuleMode, source_field,
    },
    platform::{
        Declared, DeclaredVault, Home, UniverseOrganization, VaultRulesRead, check_home,
        universe_organization,
    },
    resources::{
        Credentials, EnvironmentCredentials, EnvironmentProviders, Environments, Live, McpServers,
        ModelDefaults, Profiles, Providers, RegistrationKeys, Resource, Target, Wanted, Workspaces,
    },
};
use crate::{
    api_client::HttpAgentApi,
    connection::{DeploymentAction, ResolvedConnection},
};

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
        Box::new(Workspaces),
        Box::new(Profiles),
    ]
}

/// The sections of a vault document, in the order they are written.
pub(crate) fn vault_resources() -> Vec<Box<dyn Resource>> {
    vec![Box::new(Credentials), Box::new(Providers)]
}

/// One checked entry of a document.
pub(super) struct Entry {
    pub(super) id: String,
    pub(super) body: Value,
    pub(super) secret: Option<SecretSource>,
}

/// What `apply` does, or would do, to one resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Action {
    Create,
    Update,
    Remove,
    /// An open workspace the document or a template no longer declares:
    /// it stays, with what was written into it, as the universe's own.
    Release,
    Unchanged,
    /// The document asks for something `apply` will not do.
    Conflict,
    /// The write was attempted and refused.
    Failed,
    /// Something the document names is left out, such as a vault the
    /// universe is not offered: a warning, not a change. `--strict` makes
    /// it a conflict.
    Skipped,
}

impl Action {
    pub(super) fn changes(self) -> bool {
        matches!(
            self,
            Self::Create | Self::Update | Self::Remove | Self::Release
        )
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
            (Self::Release, false) => "release",
            (Self::Release, true) => "released",
            (Self::Unchanged, _) => "unchanged",
            (Self::Conflict, _) => "conflict",
            (Self::Failed, _) => "failed",
            (Self::Skipped, _) => "skipped",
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
    /// Lines that follow the step, such as what a change does in each
    /// universe it reaches.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
    /// Set once `apply` carried the step out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
    #[serde(skip)]
    pub(super) work: Option<Work>,
    /// An entry of the universe document that the Platform writes, as
    /// its put reports it.
    #[serde(skip)]
    pub(super) document: bool,
    /// A step that only carries work out, such as one stage of the
    /// universe document's put; the report leaves it out unless it failed.
    #[serde(skip)]
    pub(crate) quiet: bool,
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
    /// The shared vaults the universe starts with, by handle or UUID.
    vaults: Vec<String>,
}

/// What a step needs to be carried out.
#[derive(Clone, Debug)]
pub(super) enum Work {
    Platform(super::platform::PlatformWork),
    ConfigureUniverse {
        configuration: Value,
    },
    CreateUniverse(Creation),
    /// Create the shared vault a vault document declares.
    CreateVault {
        params: Value,
    },
    /// Change a shared vault's display name or metadata.
    ConfigureVault {
        changes: Value,
    },
    /// Register an environment provider, or change its registration.
    PutEnvironmentProvider {
        params: Value,
    },
    /// Replace the shared vaults a universe uses.
    PutUniverseVaults {
        vaults: Vec<String>,
    },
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
    /// Create a workspace with its files, or replace the head of a managed
    /// one with them.
    WorkspaceContents(super::workspaces::WorkspaceContentsWork),
    /// Store the universe document's managed sections and apply them, all
    /// of them or one stage, after loading the snapshots its workspaces
    /// name into the universe.
    PutDocument {
        content: Value,
        starter: Option<bool>,
        stage: Option<&'static str>,
        snapshots: Vec<super::workspaces::WorkspaceSnapshot>,
    },
    /// Set the secret of a credential the universe document manages, once
    /// the Platform wrote its settings. The put carries the settings as they
    /// are stored, which the Platform's lock allows, and the expiry that
    /// belongs to the secret.
    CredentialSecret {
        id: String,
        secret: String,
        expires_at: Option<Value>,
    },
}

/// The stages of a universe document's put, by the `stage` they send.
const CREDENTIALS_STAGE: &str = "credentials";
const REST_STAGE: &str = "rest";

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
            details: Vec::new(),
            done: false,
            work: None,
            document: false,
            quiet: false,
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

    /// Under `--strict` a warning stops `diff` and `apply` as a conflict does.
    pub(crate) fn treat_warnings_as_conflicts(&mut self) {
        for step in &mut self.steps {
            if step.action == Action::Skipped {
                step.action = Action::Conflict;
                step.work = None;
            }
        }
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

/// Phase 1 alone for a vault document. Needs no connection.
#[cfg(test)]
pub(crate) fn check_vault(document: &VaultDocument) -> Result<()> {
    if let Some(rules) = &document.applies_to {
        super::document::check_rules(rules)?;
    }
    let entries = check_sections(&vault_resources(), &vault_sections(document))?;
    check_shared_vault_entries(&format!("vault {}", document.handle), &entries)
}

/// Phases 1 to 3 for one document.
pub(crate) async fn plan_with_owner(
    base: &ResolvedConnection,
    loaded: &LoadedDocument,
    initial_owner: Option<Value>,
    requested_universe_id: Option<uuid::Uuid>,
    declared: &mut Declared,
) -> Result<DocumentPlan> {
    let subject = loaded.subject();
    // A deployment workload reaches no organization or universe, except the
    // universes of personal organizations when it manages them: any other
    // such document is refused before anything of it is read. Which
    // organizations are personal, the Platform decides.
    let personal = base.holds(DeploymentAction::PersonalUniverses);
    let unreachable = match &loaded.document {
        Document::Organization(organization) if organization.personal.is_some() => None,
        Document::Organization(organization) => Some((
            "organization",
            &organization.handle,
            if personal {
                super::platform::WORKLOAD_NO_SHARED_ORGANIZATION
            } else {
                super::platform::WORKLOAD_HAS_NO_ORGANIZATION
            },
        )),
        Document::Universe(universe) if !personal => Some((
            "universe",
            &universe.handle,
            super::platform::WORKLOAD_HAS_NO_ORGANIZATION,
        )),
        Document::EnvironmentProvider(provider) => Some((
            "environmentProvider",
            &provider.provider_id,
            "a deployment workload does not configure environment providers; apply this document with a Platform Admin's credential, or leave it out",
        )),
        Document::Universe(_) | Document::Vault(_) | Document::Template(_) => None,
    };
    if let Some((section, handle, message)) = unreachable
        && base.is_deployment_workload()
    {
        let step = Step::new(&subject, section, handle, Action::Conflict).with_message(message);
        return Ok(DocumentPlan {
            subject,
            steps: vec![step],
            target: connect(base, None).await?,
            resources: Vec::new(),
        });
    }
    let document = match &loaded.document {
        Document::Organization(organization) => {
            let target = connect(base, None).await?;
            let steps = super::platform::plan_organization(
                base,
                &target,
                &subject,
                organization,
                loaded.directory(),
                declared,
            )
            .await?;
            return Ok(DocumentPlan {
                subject,
                steps,
                target,
                resources: Vec::new(),
            });
        }
        Document::Vault(vault) => return plan_vault(base, loaded, vault, declared).await,
        Document::EnvironmentProvider(provider) => {
            let (steps, target) = super::environment_providers::plan_environment_provider(
                base, loaded, provider, declared,
            )
            .await?;
            return Ok(DocumentPlan {
                subject,
                steps,
                target,
                resources: Vec::new(),
            });
        }
        Document::Template(template) => {
            let target = connect(base, None).await?;
            let steps = super::templates::plan_template(
                base,
                &target,
                &subject,
                template,
                loaded.directory(),
                declared,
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
    if document.templates.is_some() {
        super::platform::require_platform(base, &format!("{subject}: `templates`"))?;
    }
    if document.starter.is_some() {
        super::platform::require_platform(base, &format!("{subject}: `starter`"))?;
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
    let entries = check_sections(&resources, &sections)?;
    // Through Platform a universe's providers are its choices among those
    // the providers' rules offer, which the Platform writes as bindings.
    let mut entries = entries;
    let provider_choices = if base.is_platform() {
        entries
            .remove(super::environment_providers::UNIVERSE_SECTION)
            .map(|list| {
                super::environment_providers::wanted_ids(
                    &list.into_iter().map(|entry| entry.body).collect::<Vec<_>>(),
                )
            })
            .transpose()
            .with_context(|| subject.clone())?
    } else {
        None
    };
    let defined = defined_ids(&entries);
    // Through Platform the sections the Platform manages are its to apply,
    // as the universe's own install; over a direct runtime connection the
    // CLI writes them itself.
    let (content, snapshots) = if base.is_platform() {
        let (content, snapshots) =
            super::templates::document_content(&subject, document, loaded.directory())?;
        (Some(content), snapshots)
    } else {
        (None, Vec::new())
    };

    // Phase 2: secrets first, so a missing one fails before any call.
    let secrets = resolve_secrets(&subject, loaded.directory(), &entries)?;

    let mut target = connect(base, handle.as_deref()).await?;
    if let (Some(requested), Some(existing)) =
        (requested_universe_id, target.universe_id.as_deref())
    {
        anyhow::ensure!(
            requested.to_string() == existing,
            "--universe-id differs from the existing universe UUID"
        );
    }
    // Over a direct runtime connection the vaults are found before the
    // universe is planned: a universe that is created starts with them.
    // Through Platform they are the universe's choices, planned once its
    // organization is known.
    let (mut vaults_steps, listed_vaults, mut skipped) = match &document.vaults {
        Some(wanted) if !base.is_platform() => {
            let (steps, listed, skipped) =
                plan_universe_vaults(&target, &subject, &document.handle, wanted, declared).await?;
            (steps, Some(listed), skipped)
        }
        _ => (VaultListSteps::default(), None, Vec::new()),
    };
    let mut steps = Vec::new();
    if let Some(handle) = &handle
        && target.universe_id.is_none()
    {
        if base.is_platform() {
            anyhow::ensure!(
                initial_owner.is_none()
                    || !document
                        .organization
                        .as_ref()
                        .is_some_and(|name| declared.personal.contains_key(name)),
                "a personal organization's owner is the initial Owner; omit --owner-user and --owner-service-user"
            );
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
            vaults: listed_vaults
                .iter()
                .flatten()
                .map(|vault| vault.name.clone())
                .collect(),
        }));
        steps.push(step);
    }
    // Where the universe is decides what its `vaults` may choose; that is
    // read only where a rule has to be judged (see `PlatformVaults`).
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
    // Through Platform the universe's shared vaults are judged as they are
    // once the run is applied wherever the run may change them: the
    // document chooses vaults, a vault document of the run states rules, or
    // the universe is created with the vaults its rules require.
    let mut platform_vaults = (base.is_platform()
        && (document.vaults.is_some()
            || !target.exists()
            || declared.vaults.values().any(|vault| vault.rules.is_some())))
    .then(|| {
        PlatformVaults::new(
            base,
            &subject,
            target.universe_id.clone(),
            home.clone(),
            declared,
        )
    });
    let mut chosen = None;
    if let (Some(wanted), Some(vaults)) = (&document.vaults, platform_vaults.as_mut()) {
        let (choices, left_out, listed) =
            plan_universe_choices(&target, &subject, &document.handle, wanted, vaults).await?;
        vaults_steps = choices;
        skipped = left_out;
        chosen = Some(listed);
    }
    steps.extend(skipped);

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
    // Before the resources: a reference to a shared vault is written only
    // once the universe uses the vault.
    steps.extend(vaults_steps.before);
    if let Some(wanted) = &provider_choices {
        steps.extend(
            super::environment_providers::plan_universe_choices(
                &target,
                &subject,
                &document.handle,
                wanted,
                declared,
            )
            .await
            .with_context(|| format!("{subject}: read environmentProviders"))?,
        );
    }

    let mut state = read_state(&subject, &resources, &entries, &sections, &target).await?;
    let mut search = VaultSearch::new(
        base,
        &declared.vaults,
        target.universe_id.clone(),
        listed_vaults,
    );
    if let Some(vaults) = platform_vaults {
        search.plan_through(vaults, chosen);
    }
    let found = check_references(
        &subject,
        &resources,
        &entries,
        &defined,
        &target,
        &mut state,
        Some(&mut search),
    )
    .await?;
    target.vault_ids.extend(search.known_ids());
    check_bound_credentials(&subject, &entries, &state, &found.written)?;

    // What templates the universe links, and which of its resources they
    // own: a document never manages those. A universe the run creates is
    // checked once it exists (see `refuse_template_owned`).
    let universe_templates = match target.universe_id.as_deref() {
        Some(universe)
            if base.is_platform()
                && (document.templates.is_some()
                    || super::templates::template_resources()
                        .iter()
                        .any(|resource| sections.contains_key(resource.section()))
                    || declares_workspaces(document)) =>
        {
            Some(
                super::templates::read_universe_templates(&target, universe)
                    .await
                    .with_context(|| format!("{subject}: read templates"))?,
            )
        }
        _ => None,
    };

    // Phase 3. Through Platform the CLI plans only the sections the
    // Platform does not manage, and a model slot the document clears; the
    // Platform's dry run plans the rest.
    let mut document_ids: Vec<(&'static str, String)> = Vec::new();
    let mut expiries: BTreeMap<String, Value> = BTreeMap::new();
    let entries = if content.is_some() {
        let mut kept = BTreeMap::new();
        for (section, list) in entries {
            if !super::templates::is_document_section(section) {
                kept.insert(section, list);
                continue;
            }
            let (cleared, sent): (Vec<Entry>, Vec<Entry>) = list
                .into_iter()
                .partition(|entry| section == "modelDefaults" && entry.body["model"].is_null());
            for entry in &sent {
                if let Some(expiry) = entry
                    .body
                    .get("expiresAtMs")
                    .filter(|expiry| !expiry.is_null())
                {
                    expiries.insert(entry.id.clone(), expiry.clone());
                }
                document_ids.push((section, entry.id.clone()));
            }
            if !cleared.is_empty() {
                kept.insert(section, cleared);
            }
        }
        kept
    } else {
        entries
    };
    let mut planned =
        plan_sections(&subject, &resources, &entries, &state, &secrets, &target).await?;
    if let (Some(workspaces), None) = (&document.workspaces, &content) {
        super::workspaces::plan_workspace_contents(
            &subject,
            &target,
            workspaces,
            loaded.directory(),
            &mut planned,
        )
        .await?;
    }
    let (mut document_before, mut document_after) = match &content {
        Some(content) => {
            plan_document(
                &subject,
                &target,
                document,
                content,
                &snapshots,
                &document_ids,
                &DocumentSecrets {
                    secrets: &secrets,
                    expiries: &expiries,
                    state: &state,
                },
            )
            .await?
        }
        None => (Vec::new(), Vec::new()),
    };
    if let Some(templates) = &universe_templates {
        // A slot the document manages is cleared by leaving it out, which
        // the Platform does.
        planned.retain(|step| {
            step.section != "modelDefaults" || !templates.document_owns(step.section, &step.id)
        });
        super::templates::mark_owned(&mut planned, templates);
        super::templates::mark_owned(&mut document_before, templates);
        super::templates::mark_owned(&mut document_after, templates);
    }
    let mut template_steps = match &document.templates {
        Some(wanted) => {
            // What a template offers is judged by its rules where a template
            // document of the run states them, or where a connection holding
            // `manageTemplates` plans a universe that does not exist yet.
            let judges_rules = wanted
                .iter()
                .any(|name| matches!(declared.templates.get(name), Some(Some(_))))
                || (!target.exists() && base.holds(DeploymentAction::Templates));
            let organization = if judges_rules {
                let home = match &home {
                    Some(home) => Some(home.clone()),
                    None => {
                        check_home(
                            &target,
                            &subject,
                            document.organization.as_deref(),
                            declared,
                        )
                        .await?
                        .0
                    }
                };
                universe_organization(&target, home.as_ref())
                    .await
                    .with_context(|| format!("{subject}: read the universe's organization"))?
            } else {
                None
            };
            super::templates::plan_universe_templates(
                base,
                &target,
                &subject,
                &document.handle,
                wanted,
                universe_templates.as_ref(),
                organization.as_ref(),
                declared,
            )
            .await?
        }
        None => Vec::new(),
    };
    // Through Platform the templates are linked before the document's
    // sections are written, as the universe's settings and vaults are.
    if content.is_some() {
        steps.append(&mut template_steps);
    }
    // The Platform writes the document's credentials first, then the CLI
    // sets their secrets and writes its own sections, which may refer to
    // them, and then the Platform writes the rest of the document.
    document_before.extend(planned);
    document_before.extend(document_after);
    steps.extend(note_shared_references(document_before, &found));
    // After the resources: a vault is detached once nothing refers to it.
    steps.extend(vaults_steps.after);
    steps.append(&mut template_steps);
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

/// What setting the secrets of a universe document's credentials needs:
/// the resolved secrets, the expiries that go with them, and the stored
/// credentials.
struct DocumentSecrets<'a> {
    secrets: &'a BTreeMap<(&'static str, String), String>,
    expiries: &'a BTreeMap<String, Value>,
    state: &'a BTreeMap<&'static str, BTreeMap<String, Live>>,
}

/// The steps of the sections of a universe document the Platform manages
/// through Platform: the document itself, and each entry as a dry run of
/// its put reports it, or, for a universe the run creates, each entry
/// created. A credential whose secret the document names and that differs
/// from the stored one, or that does not exist yet, also has its secret set.
///
/// Returns the steps that come before the CLI's own sections (the document,
/// the stage that writes its credentials, and the credentials with their
/// secrets) and those that come after them (the stage that writes the rest,
/// removes what the document dropped and releases the sections it left out,
/// and the other entries). A universe that has no stored document and whose
/// document leaves every such section out has none.
async fn plan_document(
    subject: &str,
    target: &Target,
    document: &super::document::UniverseDocument,
    content: &Value,
    snapshots: &[super::workspaces::WorkspaceSnapshot],
    sent: &[(&'static str, String)],
    secrets: &DocumentSecrets<'_>,
) -> Result<(Vec<Step>, Vec<Step>)> {
    let handle = document.handle.as_str();
    let stored = match target.universe_id.as_deref() {
        Some(universe) => {
            super::platform::call(
                target,
                "platform/universes/document/read",
                json!({ "universe": universe }),
            )
            .await?
        }
        None => json!({ "document": null, "link": null }),
    };
    let current = Some(&stored["document"]).filter(|current| current.is_object());
    let manages = content
        .as_object()
        .is_some_and(|sections| !sections.is_empty())
        || document.starter.is_some();
    if !manages && current.is_none() {
        return Ok((Vec::new(), Vec::new()));
    }
    let starter = document.starter.unwrap_or(false);
    let mut fields = Vec::new();
    if let Some(current) = current {
        if super::templates::document_differs(&current["content"], content) {
            fields.push("content".to_owned());
        }
        if (current["starter"] == true) != starter {
            fields.push("starter".to_owned());
        }
    }
    let mut step = Step::new(
        subject,
        "universeDocument",
        handle,
        match (current, fields.is_empty()) {
            (None, _) => Action::Create,
            (Some(_), true) => Action::Unchanged,
            (Some(_), false) => Action::Update,
        },
    );
    step.fields = fields;
    step.document = true;
    if starter {
        step.message = Some(
            "a starter: what is missing is created, and nothing is managed afterwards".to_owned(),
        );
    }
    let mut entries = match target.universe_id.as_deref() {
        Some(universe) => {
            let mut params = json!({ "universe": universe, "content": content, "dryRun": true });
            if let Some(starter) = document.starter {
                params["starter"] = json!(starter);
            }
            match target
                .api
                .call_platform("platform/universes/document/put", params)
                .await
            {
                Ok(outcome) => {
                    if let Some(error) = outcome["plan"]["error"].as_str() {
                        step.action = Action::Conflict;
                        step.message = Some(format!(
                            "the Platform could not read the universe to plan the document: {error}"
                        ));
                        return Ok((vec![step], Vec::new()));
                    }
                    if step.action == Action::Unchanged
                        && matches!(
                            outcome["link"]["status"].as_str(),
                            Some("pending" | "incomplete")
                        )
                    {
                        step.action = Action::Update;
                        step.message = Some(
                            "its last apply did not write every entry; applied again".to_owned(),
                        );
                    }
                    super::templates::document_steps(subject, &outcome["plan"])
                }
                Err(error)
                    if matches!(
                        error.kind,
                        api::AgentApiErrorKind::Conflict
                            | api::AgentApiErrorKind::Rejected
                            | api::AgentApiErrorKind::InvalidRequest
                            | api::AgentApiErrorKind::Forbidden
                    ) =>
                {
                    step.action = Action::Conflict;
                    step.message = Some(error.message);
                    return Ok((vec![step], Vec::new()));
                }
                Err(error) => bail!("platform/universes/document/put: {error}"),
            }
        }
        // A universe the run creates has none of them yet.
        None => {
            let mut created: Vec<Step> = sent
                .iter()
                .map(|(section, id)| Step::new(subject, section, id, Action::Create))
                .collect();
            for entry in &mut created {
                entry.document = true;
            }
            created
        }
    };
    let conflicted = step.action == Action::Conflict
        || entries.iter().any(|entry| entry.action == Action::Conflict);
    let writes = step.action.changes() || entries.iter().any(|entry| entry.action.changes());
    let writes_credentials = entries
        .iter()
        .any(|entry| entry.section == "credentials" && entry.action.changes());
    for entry in entries
        .iter_mut()
        .filter(|entry| entry.section == "credentials")
    {
        if matches!(entry.action, Action::Conflict | Action::Remove) {
            continue;
        }
        let Some(secret) = secrets.secrets.get(&("credentials", entry.id.clone())) else {
            if entry.action == Action::Create {
                entry.message = Credentials.create_note(&entry.id, &Value::Null, None, None);
            }
            continue;
        };
        let replaced = match secrets
            .state
            .get("credentials")
            .and_then(|live| live.get(&entry.id))
        {
            Some(live) if live.blocked.is_some() => continue,
            Some(live) => {
                target
                    .call(
                        "credentials/put",
                        Credentials::params(&live.entry, Some(secret), true),
                    )
                    .await
                    .with_context(|| {
                        format!("{subject}: compare the secret of credentials/{}", entry.id)
                    })?["secretReplaced"]
                    == json!(true)
            }
            None => true,
        };
        if !replaced {
            continue;
        }
        entry.secret_replaced = true;
        if entry.action == Action::Unchanged {
            entry.action = Action::Update;
        }
        entry.work = Some(Work::CredentialSecret {
            id: entry.id.clone(),
            secret: secret.clone(),
            expires_at: secrets.expiries.get(&entry.id).cloned(),
        });
    }
    let (credentials, rest): (Vec<Step>, Vec<Step>) = entries
        .drain(..)
        .partition(|entry| entry.section == "credentials");
    let stage = |stage: &'static str| {
        let mut step = Step::new(
            subject,
            "universeDocument",
            format!("{handle} ({stage})"),
            Action::Unchanged,
        );
        step.quiet = true;
        step.work = Some(Work::PutDocument {
            content: content.clone(),
            starter: document.starter,
            stage: Some(stage),
            // The stage that writes workspaces loads their files first.
            snapshots: if stage == REST_STAGE {
                snapshots.to_vec()
            } else {
                Vec::new()
            },
        });
        step
    };
    let mut before = vec![step];
    let mut after = Vec::new();
    if writes && !conflicted {
        if writes_credentials {
            before.push(stage(CREDENTIALS_STAGE));
        }
        after.push(stage(REST_STAGE));
    }
    before.extend(credentials);
    after.extend(rest);
    Ok((before, after))
}

/// Phases 1 to 3 for a vault document: the vault is found by handle and
/// created when no vault has it, and its credentials and providers are
/// planned as a universe's are. Its rules (`appliesTo`) are Platform state
/// and are put after its contents.
async fn plan_vault(
    base: &ResolvedConnection,
    loaded: &LoadedDocument,
    document: &VaultDocument,
    declared: &Declared,
) -> Result<DocumentPlan> {
    let subject = loaded.subject();
    if document.applies_to.is_some() {
        anyhow::ensure!(
            base.is_platform(),
            "{subject}: `appliesTo` needs a Platform connection; a runtime has no rules"
        );
    }
    let resources = vault_resources();
    let sections = vault_sections(document);
    let entries = check_sections(&resources, &sections)?;
    check_shared_vault_entries(&subject, &entries)?;
    // Through Platform only a connection holding `manageVaults` reaches a
    // shared vault, so nobody else can even read what would change.
    if base.is_platform() && !base.holds(DeploymentAction::Vaults) {
        let step = Step::new(&subject, "vault", &document.handle, Action::Conflict).with_message(
            super::platform::lacks(base, DeploymentAction::Vaults, "a shared vault"),
        );
        return Ok(DocumentPlan {
            subject,
            steps: vec![step],
            target: Target::for_vault(base.clone(), &document.handle, None),
            resources,
        });
    }
    let defined = defined_ids(&entries);
    let secrets = resolve_secrets(&subject, loaded.directory(), &entries)?;

    let current = read_vault(base, &document.handle)
        .await
        .with_context(|| subject.clone())?;
    let vault_id = current
        .as_ref()
        .map(|vault| {
            vault["vaultId"]
                .as_str()
                .map(str::to_owned)
                .context("server did not return the existing vault UUID")
        })
        .transpose()?;
    let target = Target::for_vault(base.clone(), &document.handle, vault_id);
    let mut settings = serde_json::Map::new();
    if let Some(display_name) = &document.display_name {
        settings.insert("displayName".to_owned(), json!(display_name));
    }
    if let Some(metadata) = &document.metadata {
        settings.insert("metadata".to_owned(), json!(metadata));
    }
    let mut steps = Vec::new();
    match &current {
        None => {
            let mut params = settings.clone();
            params.insert("handle".to_owned(), json!(document.handle));
            let mut step = Step::new(&subject, "vault", &document.handle, Action::Create);
            step.work = Some(Work::CreateVault {
                params: Value::Object(params),
            });
            steps.push(step);
        }
        Some(current) if !settings.is_empty() => {
            let fields: Vec<String> = settings
                .iter()
                .filter(|(field, value)| current.get(field.as_str()) != Some(*value))
                .map(|(field, _)| field.clone())
                .collect();
            let mut step = Step::new(
                &subject,
                "vaultConfiguration",
                &document.handle,
                if fields.is_empty() {
                    Action::Unchanged
                } else {
                    Action::Update
                },
            );
            if !fields.is_empty() {
                step.work = Some(Work::ConfigureVault {
                    changes: Value::Object(
                        fields
                            .iter()
                            .map(|field| (field.clone(), settings[field].clone()))
                            .collect(),
                    ),
                });
                step.fields = fields;
            }
            steps.push(step);
        }
        Some(_) => {}
    }
    let mut state = read_state(&subject, &resources, &entries, &sections, &target).await?;
    // References inside a vault stay inside it: nothing is looked up in
    // other vaults.
    check_references(
        &subject, &resources, &entries, &defined, &target, &mut state, None,
    )
    .await?;
    steps.extend(plan_sections(&subject, &resources, &entries, &state, &secrets, &target).await?);
    // After the contents: a universe the rules attach the vault to finds
    // what the document declares in it.
    if let Some(rules) = &document.applies_to {
        steps.extend(
            super::platform::plan_vault_rules(&target, &subject, &document.handle, rules, declared)
                .await
                .with_context(|| format!("{subject}: read appliesTo"))?,
        );
    }
    Ok(DocumentPlan {
        subject,
        steps,
        target,
        resources,
    })
}

/// The shared vault with this handle, or `None` when there is none.
async fn read_vault(base: &ResolvedConnection, handle: &str) -> Result<Option<Value>> {
    match HttpAgentApi::with_connection(base.clone())
        .request::<Value, Value>("deployment/vaults/read", json!({ "vault": handle }))
        .await
    {
        Ok(read) => Ok(Some(read["vault"].clone())),
        Err(error) if error.kind == api::AgentApiErrorKind::NotFound => Ok(None),
        Err(error) => bail!("read vault {handle}: {error}"),
    }
}

/// What the runtime refuses in a shared vault, found before anything is
/// written.
///
/// A brokered credential stays in the runtime, which sends it only where
/// its audience allows. In a shared vault, any universe that uses the vault
/// could otherwise name a URL of its choosing, so such a credential needs an
/// audience.
///
/// The runtime refuses a shared-vault model provider that uses an OAuth
/// credential: there a provider takes an API key or no authentication.
fn check_shared_vault_entries(
    subject: &str,
    entries: &BTreeMap<&'static str, Vec<Entry>>,
) -> Result<()> {
    let section = |name: &str| entries.get(name).into_iter().flatten();
    let mut refused: Vec<String> = section("credentials")
        .filter(|entry| {
            entry.body["exposure"] != json!("retrievable")
                && entry.body.get("audience").is_none_or(Value::is_null)
        })
        .map(|entry| {
            format!(
                "credentials/{} is brokered and has no `audience`; in a shared vault a brokered credential needs one: the URL the runtime may send it to",
                entry.id
            )
        })
        .collect();
    refused.extend(
        section("providers")
            .filter(|entry| entry.body["config"]["type"] == json!("modelOAuth"))
            .map(|entry| {
                format!(
                    "providers/{} uses an OAuth credential (`modelOAuth`), which a shared vault does not hold; declare the provider in a universe document",
                    entry.id
                )
            }),
    );
    if !refused.is_empty() {
        bail!(
            "{subject}: entries the runtime refuses in a shared vault, nothing was written:\n  {}",
            refused.join("\n  ")
        );
    }
    Ok(())
}

/// The `vaults` of a universe document over a direct runtime connection,
/// where they are the universe's whole list. Each vault it names must be a
/// shared vault of the deployment or be declared by a vault document of the
/// run, which `apply` writes first; any other is left out with a warning. A
/// universe that is created starts with them; for one that exists, steps
/// replace its list when it differs. Returns those steps, the vaults in
/// lookup order, and the warnings.
async fn plan_universe_vaults(
    target: &Target,
    subject: &str,
    handle: &str,
    wanted: &[String],
    declared: &Declared,
) -> Result<(VaultListSteps, Vec<ListedVault>, Vec<Step>)> {
    let live = if target.exists() {
        read_universe_vaults(target)
            .await
            .with_context(|| format!("{subject}: read vaults"))?
    } else {
        Vec::new()
    };
    let mut listed = Vec::new();
    let mut unknown = Vec::new();
    for name in wanted {
        if let Some(found) = live.iter().find(|vault| vault.is(name)) {
            listed.push(ListedVault {
                name: name.clone(),
                ..found.clone()
            });
            continue;
        }
        if declared.vaults.contains_key(name) {
            listed.push(ListedVault {
                name: name.clone(),
                handle: Some(name.clone()),
                id: None,
            });
            continue;
        }
        match target
            .api
            .request::<Value, Value>("deployment/vaults/read", json!({ "vault": name }))
            .await
        {
            Ok(read) => listed.push(ListedVault::from_view(name, &read["vault"])),
            Err(error) if error.kind == api::AgentApiErrorKind::NotFound => {
                unknown.push(name.clone())
            }
            Err(error) => bail!("{subject}: read vault {name}: {error}"),
        }
    }
    let skipped = unknown
        .iter()
        .map(|name| {
            Step::new(subject, "universeVaults", handle, Action::Skipped).with_message(format!(
                "{name} is neither a shared vault nor declared by a vault document; left out of `vaults`"
            ))
        })
        .collect();
    if !target.exists() {
        return Ok((VaultListSteps::default(), listed, skipped));
    }
    let found: Vec<String> = listed.iter().map(|vault| vault.name.clone()).collect();
    Ok((
        vault_list_steps(subject, handle, &live, &found),
        listed,
        skipped,
    ))
}

/// The `vaults` of a universe document through Platform: the offered vaults
/// the universe chooses, in lookup order. Its required vaults are attached
/// whatever it chooses. What is offered is judged as `vaults` judges it once
/// the run's rules are put (see [`PlatformVaults`]). A vault that is
/// required, or not offered, is left out with a warning. Returns the steps
/// that put the choices, staged as a runtime list is, the warnings, and the
/// chosen vaults.
async fn plan_universe_choices(
    target: &Target,
    subject: &str,
    handle: &str,
    wanted: &[String],
    vaults: &mut PlatformVaults<'_>,
) -> Result<(VaultListSteps, Vec<Step>, Vec<ListedVault>)> {
    vaults.read().await?;
    let mut chosen = Vec::new();
    let mut skipped = Vec::new();
    for name in wanted {
        let mode = match vaults.mode(name) {
            Some(mode) => mode,
            // A universe that does not exist yet is offered what the
            // vault's rules give its organization. Only a Platform Admin
            // with an unrestricted credential reads rules; for anyone else
            // the Platform judges the choice when it is put.
            None if vaults.manages_vaults => match super::platform::vault_rules(target, name)
                .await
                .with_context(|| format!("{subject}: read the rules of vault {name}"))?
            {
                VaultRulesRead::Found(rules) => vaults
                    .organization
                    .as_ref()
                    .and_then(|organization| organization.mode_of(&rules)),
                VaultRulesRead::NoVault => None,
                VaultRulesRead::Forbidden => Some(VaultRuleMode::Offered),
            },
            None => Some(VaultRuleMode::Offered),
        };
        let warning = match mode {
            Some(VaultRuleMode::Offered) => {
                chosen.push(vaults.listed(name));
                continue;
            }
            Some(VaultRuleMode::Required) => {
                format!("{name} is required for {handle} and always attached; left out of `vaults`")
            }
            None => format!("{name} is not offered to {handle}; left out of `vaults`"),
        };
        skipped.push(
            Step::new(subject, "universeVaults", handle, Action::Skipped).with_message(warning),
        );
    }
    // Only the chosen vaults that stay offered may stay while the changes
    // are made: the run's rules drop the others before the universe is
    // written. The required vaults, and those the universe's installed
    // templates attach, share the universe's list with the chosen ones, so
    // fewer of the vaults that go can stay.
    let live = vaults.chosen();
    let (attached, added) = vaults.required();
    let template_vaults = vaults
        .template_vaults()
        .into_iter()
        .filter(|vault| !chosen.iter().any(|chosen| chosen.same(vault)))
        .count();
    let names: Vec<String> = chosen.iter().map(|vault| vault.name.clone()).collect();
    let steps = staged_vault_list_steps(
        subject,
        handle,
        &live,
        &names,
        MAX_SHARED_VAULTS.saturating_sub(attached.len() + added.len() + template_vaults),
        |vaults| Work::Platform(super::platform::PlatformWork::PutUniverseVaultChoices { vaults }),
    );
    Ok((steps, skipped, chosen))
}

/// A required vault with where it goes among a universe's required vaults
/// (see [`UniverseOrganization::required_place`]).
type PlacedVault = ((u8, u32), ListedVault);

/// A universe's shared vaults through Platform, as they are once the run is
/// applied: as the Platform reports them for the universe, and as the vault
/// documents of the run change their rules, which `apply` puts before any
/// universe is written. What it needs is read when first needed.
pub(super) struct PlatformVaults<'a> {
    base: &'a ResolvedConnection,
    subject: String,
    universe_id: Option<String>,
    home: Option<Home>,
    declared: &'a Declared,
    /// Whether this connection holds `manageVaults`, and so reads rules.
    manages_vaults: bool,
    /// What `platform/universes/vaults/read` returns, once read; empty for
    /// a universe that does not exist yet.
    entries: Option<Vec<Value>>,
    /// The universe's organization, read where a rule has to be judged.
    organization: Option<UniverseOrganization>,
}

impl<'a> PlatformVaults<'a> {
    pub(super) fn new(
        base: &'a ResolvedConnection,
        subject: &str,
        universe_id: Option<String>,
        home: Option<Home>,
        declared: &'a Declared,
    ) -> Self {
        Self {
            base,
            subject: subject.to_owned(),
            universe_id,
            home,
            declared,
            manages_vaults: base.holds(DeploymentAction::Vaults),
            entries: None,
            organization: None,
        }
    }

    fn target(&self) -> Target {
        Target::new(
            HttpAgentApi::with_connection(self.base.clone()),
            self.universe_id.clone(),
            false,
        )
    }

    /// Read, once, the universe's entries and, where a rule has to be
    /// judged, its organization: a vault document of the run states rules,
    /// or a connection holding `manageVaults` plans a universe that does
    /// not exist yet.
    async fn read(&mut self) -> Result<()> {
        if self.entries.is_some() {
            return Ok(());
        }
        let target = self.target();
        let subject = self.subject.clone();
        let entries = match self.universe_id.as_deref() {
            Some(universe) => super::platform::universe_vault_entries(&target, universe)
                .await
                .with_context(|| format!("{subject}: read vaults"))?,
            None => Vec::new(),
        };
        let judges_rules = self
            .declared
            .vaults
            .values()
            .any(|vault| vault.rules.is_some())
            || (self.manages_vaults && self.universe_id.is_none());
        if judges_rules {
            if self.home.is_none() {
                self.home = check_home(&target, &subject, None, self.declared).await?.0;
            }
            self.organization = universe_organization(&target, self.home.as_ref())
                .await
                .with_context(|| format!("{subject}: read the universe's organization"))?;
        }
        self.entries = Some(entries);
        Ok(())
    }

    fn entries(&self) -> &[Value] {
        self.entries.as_deref().unwrap_or_default()
    }

    fn entry(&self, name: &str) -> Option<&Value> {
        self.entries()
            .iter()
            .find(|entry| entry["handle"] == name || entry["vaultId"] == name)
    }

    /// The rules a vault document of the run states for this vault.
    fn declared_rules(&self, handle: Option<&str>) -> Option<&'a [VaultRuleEntry]> {
        self.declared.vaults.get(handle?)?.rules.as_deref()
    }

    /// The mode of a vault the Platform reports, once the run's rules are
    /// put.
    fn entry_mode(&self, entry: &Value) -> Option<VaultRuleMode> {
        match self.declared_rules(entry["handle"].as_str()) {
            Some(rules) => self
                .organization
                .as_ref()
                .and_then(|organization| organization.mode_of(rules)),
            None => serde_json::from_value(entry["mode"].clone()).ok(),
        }
    }

    /// The named vault's mode once the run's rules are put, where it is
    /// known without reading the vault's rules: `None` inside when no rule
    /// reaches the universe.
    fn mode(&self, name: &str) -> Option<Option<VaultRuleMode>> {
        if let Some(rules) = self.declared_rules(Some(name)) {
            return Some(
                self.organization
                    .as_ref()
                    .and_then(|organization| organization.mode_of(rules)),
            );
        }
        match self.entry(name) {
            Some(entry) => Some(self.entry_mode(entry)),
            // What an existing universe is offered, the Platform listed.
            None if self.universe_id.is_some() => Some(None),
            None => None,
        }
    }

    /// The named vault with its handle and UUID, as far as they are known.
    fn listed(&self, name: &str) -> ListedVault {
        match self.entry(name) {
            Some(entry) => ListedVault::from_view(name, entry),
            None => ListedVault {
                name: name.to_owned(),
                handle: self
                    .declared
                    .vaults
                    .contains_key(name)
                    .then(|| name.to_owned()),
                id: None,
            },
        }
    }

    /// The vaults the universe chose that stay offered once the run's rules
    /// are put, in order. The Platform drops a choice whose vault is no
    /// longer offered.
    fn chosen(&self) -> Vec<ListedVault> {
        let mut chosen: Vec<(i64, ListedVault)> = self
            .entries()
            .iter()
            .filter(|entry| entry["chosen"] == json!(true) && entry["mode"] == json!("offered"))
            .filter(|entry| self.entry_mode(entry) == Some(VaultRuleMode::Offered))
            .filter_map(|entry| {
                let id = entry["vaultId"].as_str()?;
                Some((
                    entry["position"].as_i64().unwrap_or(i64::MAX),
                    ListedVault::from_view(entry["handle"].as_str().unwrap_or(id), entry),
                ))
            })
            .collect();
        chosen.sort_by_key(|(position, _)| *position);
        chosen.into_iter().map(|(_, vault)| vault).collect()
    }

    /// The vaults the universe's installed templates attach that it neither
    /// chose nor is required to use, and that stay offered once the run's
    /// rules are put, in their order. A universe document never lists them.
    fn template_vaults(&self) -> Vec<ListedVault> {
        let mut attached: Vec<(i64, ListedVault)> = self
            .entries()
            .iter()
            .filter(|entry| {
                entry["templates"]
                    .as_array()
                    .is_some_and(|templates| !templates.is_empty())
                    && entry["chosen"] != json!(true)
                    && entry["attached"] == json!(true)
            })
            .filter(|entry| self.entry_mode(entry) == Some(VaultRuleMode::Offered))
            .filter_map(|entry| {
                let id = entry["vaultId"].as_str()?;
                Some((
                    entry["position"].as_i64().unwrap_or(i64::MAX),
                    ListedVault::from_view(entry["handle"].as_str().unwrap_or(id), entry),
                ))
            })
            .collect();
        attached.sort_by_key(|(position, _)| *position);
        attached.into_iter().map(|(_, vault)| vault).collect()
    }

    /// The universe's required vaults once the run's rules are put: those
    /// attached now that stay required, in their order, and those the run's
    /// rules newly require, each with where it goes among required vaults.
    fn required(&self) -> (Vec<ListedVault>, Vec<PlacedVault>) {
        let attached: Vec<ListedVault> = self
            .entries()
            .iter()
            .filter(|entry| entry["mode"] == json!("required") && entry["attached"] == json!(true))
            .filter(|entry| self.entry_mode(entry) == Some(VaultRuleMode::Required))
            .filter_map(|entry| {
                let id = entry["vaultId"].as_str()?;
                Some(ListedVault::from_view(
                    entry["handle"].as_str().unwrap_or(id),
                    entry,
                ))
            })
            .collect();
        let Some(organization) = &self.organization else {
            return (attached, Vec::new());
        };
        let added = self
            .declared
            .vaults
            .iter()
            .filter(|(handle, _)| !attached.iter().any(|vault| vault.is(handle)))
            .filter_map(|(handle, vault)| {
                let place = organization.required_place(vault.rules.as_deref()?)?;
                Some((place, self.listed(handle)))
            })
            .collect();
        (attached, added)
    }

    /// For a universe that does not exist yet: the vaults that the rules of
    /// vaults no document of the run states require for it, which the
    /// Platform attaches when it creates the universe. Only a Platform Admin
    /// with an unrestricted credential reads rules; for anyone else there
    /// are none to add.
    async fn required_at_creation(&self) -> Result<Vec<PlacedVault>> {
        let (Some(organization), true, None) =
            (&self.organization, self.manages_vaults, &self.universe_id)
        else {
            return Ok(Vec::new());
        };
        let target = self.target();
        let rules = match super::platform::all_vault_rules(&target).await? {
            Some(rules) if !rules.is_empty() => rules,
            _ => return Ok(Vec::new()),
        };
        let listed = target.call("deployment/vaults/list", json!({})).await?;
        Ok(listed["vaults"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|vault| {
                let (id, handle) = (vault["vaultId"].as_str()?, vault["handle"].as_str()?);
                if self.declared_rules(Some(handle)).is_some() {
                    return None;
                }
                let place = organization.required_place(rules.get(id)?)?;
                Some((place, ListedVault::from_view(handle, vault)))
            })
            .collect())
    }

    /// The universe's shared vaults in lookup order once the run is
    /// applied: `chosen`, or the chosen vaults that stay offered, then those
    /// its installed templates attach, then the required ones. Those
    /// attached now keep their order; the Platform places those the run
    /// newly requires by their rules, as here.
    async fn list(&mut self, chosen: Option<Vec<ListedVault>>) -> Result<Vec<ListedVault>> {
        self.read().await?;
        let mut list = chosen.unwrap_or_else(|| self.chosen());
        for vault in self.template_vaults() {
            if !list.iter().any(|listed| listed.same(&vault)) {
                list.push(vault);
            }
        }
        let (attached, mut added) = self.required();
        added.extend(
            self.required_at_creation()
                .await
                .with_context(|| format!("{}: read the rules of shared vaults", self.subject))?,
        );
        added.sort_by(|(a, first), (b, second)| (a, first.label()).cmp(&(b, second.label())));
        for vault in attached
            .into_iter()
            .chain(added.into_iter().map(|(_, vault)| vault))
        {
            if !list.iter().any(|listed| listed.same(&vault)) {
                list.push(vault);
            }
        }
        Ok(list)
    }
}

/// The steps that change a universe's vault list: one before the
/// resources, one after them, or both.
#[derive(Debug, Default)]
struct VaultListSteps {
    before: Option<Step>,
    after: Option<Step>,
}

/// How a universe's shared vaults go from `live` to `wanted`. The runtime
/// refuses to detach a vault that a record of the universe still refers to,
/// and refuses a reference to a vault the universe does not use. So a vault
/// is attached before the resources are written, which may come to refer to
/// it, and detached only after them, once they have moved their references
/// elsewhere or been removed. A list that only gains vaults or changes
/// their order is put once, before the resources; one that only loses
/// vaults, once after them; one that does both is put before with the
/// vaults it loses still at its end, and after without them.
fn vault_list_steps(
    subject: &str,
    handle: &str,
    live: &[ListedVault],
    wanted: &[String],
) -> VaultListSteps {
    staged_vault_list_steps(subject, handle, live, wanted, MAX_SHARED_VAULTS, |vaults| {
        Work::PutUniverseVaults { vaults }
    })
}

/// [`vault_list_steps`] for a list that `work` puts and that holds at most
/// `capacity` vaults. Through Platform the list is the universe's chosen
/// vaults, which share the universe's list with its required ones.
fn staged_vault_list_steps(
    subject: &str,
    handle: &str,
    live: &[ListedVault],
    wanted: &[String],
    capacity: usize,
    work: impl Fn(Vec<String>) -> Work,
) -> VaultListSteps {
    let step = |action: Action| Step::new(subject, "universeVaults", handle, action);
    let unchanged =
        live.len() == wanted.len() && live.iter().zip(wanted).all(|(vault, name)| vault.is(name));
    if unchanged {
        return VaultListSteps {
            before: Some(step(Action::Unchanged)),
            after: None,
        };
    }
    let put = |vaults: Vec<String>, message: String| {
        let mut step = step(Action::Update).with_message(message);
        step.work = Some(work(vaults));
        step
    };
    let described = |names: &[String]| {
        if names.is_empty() {
            "no shared vaults".to_owned()
        } else {
            names.join(", ")
        }
    };
    let dropped: Vec<&ListedVault> = live
        .iter()
        .filter(|vault| !wanted.iter().any(|name| vault.is(name)))
        .collect();
    if dropped.is_empty() {
        return VaultListSteps {
            before: Some(put(wanted.to_vec(), described(wanted))),
            after: None,
        };
    }
    let adds = wanted
        .iter()
        .any(|name| !live.iter().any(|vault| vault.is(name)));
    let kept_in_order = live
        .iter()
        .filter(|vault| !dropped.contains(vault))
        .zip(wanted)
        .all(|(vault, name)| vault.is(name));
    let detach = |vaults: &[&ListedVault]| {
        vaults
            .iter()
            .map(|vault| vault.label())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let after = put(
        wanted.to_vec(),
        format!("{}; detaches {}", described(wanted), detach(&dropped)),
    );
    if !adds && kept_in_order {
        return VaultListSteps {
            before: None,
            after: Some(after),
        };
    }
    // The vaults that go stay, after the ones the document wants, as far as
    // the list has room for them.
    let staying: Vec<&ListedVault> = dropped
        .into_iter()
        .take(capacity.saturating_sub(wanted.len()))
        .collect();
    if staying.is_empty() {
        return VaultListSteps {
            before: Some(after),
            after: None,
        };
    }
    let mut first = wanted.to_vec();
    first.extend(
        staying
            .iter()
            .map(|vault| vault.id.clone().unwrap_or_else(|| vault.name.clone())),
    );
    VaultListSteps {
        before: Some(put(
            first,
            format!(
                "{}, keeping {} until the changes below are written",
                described(wanted),
                detach(&staying)
            ),
        )),
        after: Some(after),
    }
}

/// The shared vaults a universe uses, in lookup order.
async fn read_universe_vaults(target: &Target) -> Result<Vec<ListedVault>> {
    let read = target.vault_list().await?;
    Ok(read["vaults"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|vault| vault["own"] != json!(true))
        .filter_map(|vault| {
            let id = vault["vaultId"].as_str()?;
            let name = vault["handle"].as_str().unwrap_or(id);
            Some(ListedVault::from_view(name, vault))
        })
        .collect())
}

/// A shared vault of a universe's list: as a document or the list names it,
/// with its handle and UUID where they are known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ListedVault {
    pub name: String,
    pub handle: Option<String>,
    pub id: Option<String>,
}

impl ListedVault {
    fn from_view(name: &str, view: &Value) -> Self {
        Self {
            name: name.to_owned(),
            handle: view["handle"].as_str().map(str::to_owned),
            id: view["vaultId"].as_str().map(str::to_owned),
        }
    }

    /// Whether `reference`, a handle or UUID, names this vault.
    fn is(&self, reference: &str) -> bool {
        self.name == reference
            || self.handle.as_deref() == Some(reference)
            || self.id.as_deref() == Some(reference)
    }

    /// The vault as a plan names it: by handle where it is known.
    fn label(&self) -> &str {
        self.handle.as_deref().unwrap_or(&self.name)
    }

    /// Whether both name the same vault, as far as their names tell.
    fn same(&self, other: &ListedVault) -> bool {
        other.is(&self.name)
            || self
                .handle
                .as_deref()
                .is_some_and(|handle| other.is(handle))
            || self.id.as_deref().is_some_and(|id| other.is(id))
    }
}

/// Where a reference was found outside the universe's own vault.
#[derive(Clone, Debug)]
pub(super) struct SharedReference {
    referenced: &'static str,
    id: String,
    /// The vault, as the plan names it.
    vault: String,
    /// The resource as a vault document of the run declares it.
    declared: Option<Value>,
    /// The resource as it is stored.
    stored: Option<Value>,
}

/// The references of each entry that were found in a shared vault, by
/// (section, entry id).
type SharedReferences = BTreeMap<(&'static str, String), Vec<SharedReference>>;

/// What a lookup in the shared vaults found.
enum Lookup {
    Found(SharedReference),
    /// No vault the lookup covers holds the resource.
    Missing,
    /// The reference names a vault the universe does not use.
    NotUsed,
    /// No vault this connection can read holds the resource, and this
    /// vault, which the universe starts to use, may: through Platform only a
    /// Platform Admin reads a vault the universe does not use yet.
    Unreadable(String),
}

/// Looks references up in the shared vaults a universe uses, as the runtime
/// does when it writes a reference: a named vault directly, otherwise each
/// vault in lookup order. A vault document of the run counts as written.
pub(super) struct VaultSearch<'a> {
    base: &'a ResolvedConnection,
    declared: &'a BTreeMap<String, DeclaredVault>,
    universe_id: Option<String>,
    /// The universe's shared vaults in lookup order, once known: from the
    /// document's `vaults`, or read when first needed.
    list: Option<Vec<ListedVault>>,
    /// Through Platform, where the run may change the universe's shared
    /// vaults: what decides them, and the vaults the document chooses.
    planned: Option<(PlatformVaults<'a>, Option<Vec<ListedVault>>)>,
    /// What each vault stores, by (vault, section), once read. `None` for a
    /// vault a document of the run creates, and for one this connection
    /// cannot read.
    stored: BTreeMap<(String, &'static str), Option<BTreeMap<String, Live>>>,
    /// Through Platform, what the vaults the universe uses store is read
    /// with the universe's vault list. Of a vault the universe does not use
    /// yet, only a Platform Admin reads what it stores; anyone else knows
    /// only what a vault document of the run declares in it.
    through_platform: bool,
    /// Whether this connection reads a vault's contents from the vault.
    reads_vaults: bool,
    /// Whether the universe's vault list has been read.
    attached_read: bool,
    /// The vaults, by label, whose contents this connection cannot read.
    unreadable: BTreeSet<String>,
}

impl<'a> VaultSearch<'a> {
    pub(super) fn new(
        base: &'a ResolvedConnection,
        declared: &'a BTreeMap<String, DeclaredVault>,
        universe_id: Option<String>,
        list: Option<Vec<ListedVault>>,
    ) -> Self {
        Self {
            base,
            declared,
            universe_id,
            list,
            planned: None,
            stored: BTreeMap::new(),
            through_platform: base.is_platform(),
            reads_vaults: !base.is_platform() || base.holds(DeploymentAction::Vaults),
            attached_read: false,
            unreadable: BTreeSet::new(),
        }
    }

    /// Look references up in the vaults the universe uses once the run is
    /// applied, `chosen` (or those it keeps) and its required vaults, not
    /// in the ones it uses now.
    fn plan_through(&mut self, vaults: PlatformVaults<'a>, chosen: Option<Vec<ListedVault>>) {
        self.planned = Some((vaults, chosen));
    }

    /// The universe's list of shared vaults, with what each stores, from
    /// one read of `vaults/list`.
    async fn read_attached(&mut self, universe_id: &str) -> Result<Vec<ListedVault>> {
        self.attached_read = true;
        let target = Target::new(
            HttpAgentApi::with_connection(ResolvedConnection {
                universe: Some(universe_id.to_owned()),
                ..self.base.clone()
            }),
            Some(universe_id.to_owned()),
            false,
        );
        let read = target
            .vault_list()
            .await
            .context("read the universe's vaults")?;
        type FromView = fn(&Value) -> Option<(String, Live)>;
        let sections: [(&'static str, FromView); 2] = [
            ("credentials", Credentials::live),
            ("providers", Providers::live),
        ];
        let mut list = Vec::new();
        for vault in read["vaults"].as_array().into_iter().flatten() {
            if vault["own"] == json!(true) {
                continue;
            }
            let Some(id) = vault["vaultId"].as_str() else {
                continue;
            };
            let listed = ListedVault::from_view(vault["handle"].as_str().unwrap_or(id), vault);
            for (section, from_view) in sections {
                let stored: BTreeMap<String, Live> = vault[section]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(from_view)
                    .collect();
                // Stored under each name the plan may know the vault by.
                for name in [Some(listed.label()), listed.id.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    self.stored
                        .insert((name.to_owned(), section), Some(stored.clone()));
                }
            }
            list.push(listed);
        }
        Ok(list)
    }

    /// A vault as the plan names it: by handle where the universe's list
    /// knows it, otherwise as given.
    async fn label(&mut self, vault: &str) -> Result<String> {
        Ok(self
            .list()
            .await?
            .iter()
            .find(|listed| listed.is(vault))
            .map_or_else(|| vault.to_owned(), |listed| listed.label().to_owned()))
    }

    /// The UUID of each vault known by handle.
    fn known_ids(&self) -> Vec<(String, String)> {
        self.list
            .iter()
            .flatten()
            .filter_map(|vault| Some((vault.label().to_owned(), vault.id.clone()?)))
            .collect()
    }

    async fn list(&mut self) -> Result<Vec<ListedVault>> {
        if let Some(list) = &self.list {
            return Ok(list.clone());
        }
        let list = if let Some((vaults, chosen)) = self.planned.as_mut() {
            vaults.list(chosen.take()).await?
        } else {
            // A universe that does not exist yet has only its own vault.
            match self.universe_id.clone() {
                Some(universe_id) if self.through_platform => {
                    self.read_attached(&universe_id).await?
                }
                Some(universe_id) => {
                    let target = Target::new(
                        HttpAgentApi::with_connection(self.base.clone()),
                        Some(universe_id.clone()),
                        false,
                    );
                    read_universe_vaults(&target)
                        .await
                        .context("read the universe's vaults")?
                }
                None => Vec::new(),
            }
        };
        self.list = Some(list.clone());
        Ok(list)
    }

    /// A resource of one vault: as its vault document declares it, and as
    /// it is stored.
    async fn entry(
        &mut self,
        vault: &ListedVault,
        section: &'static str,
        id: &str,
    ) -> Result<(Option<Value>, Option<Value>)> {
        let declared_vaults = self.declared;
        let declared_vault = vault
            .handle
            .as_deref()
            .and_then(|handle| declared_vaults.get(handle));
        let declared = declared_vault
            .and_then(|declared| declared.section(section))
            .and_then(|entries| entries.get(id))
            .cloned();
        let key = (vault.label().to_owned(), section);
        // Through Platform, what the vaults the universe uses store is read
        // with its list.
        if self.through_platform
            && !self.attached_read
            && let Some(universe_id) = self.universe_id.clone()
        {
            self.read_attached(&universe_id).await?;
        }
        if !self.stored.contains_key(&key) {
            let stored = if self.reads_vaults {
                let address = vault.id.clone().unwrap_or_else(|| vault.name.clone());
                let target = Target::for_vault(self.base.clone(), vault.label(), Some(address));
                let read = if section == "providers" {
                    Providers.read(&target, &Wanted::all()).await
                } else {
                    Credentials.read(&target, &Wanted::all()).await
                };
                match read {
                    Ok(stored) => Some(stored),
                    // A vault that a document of this run creates may not
                    // exist yet.
                    Err(_) if declared_vault.is_some() => None,
                    Err(error) => {
                        return Err(
                            error.context(format!("read {section} of vault {}", vault.label()))
                        );
                    }
                }
            } else {
                self.unreadable.insert(vault.label().to_owned());
                None
            };
            self.stored.insert(key.clone(), stored);
        }
        let stored = self.stored[&key]
            .as_ref()
            .and_then(|stored| stored.get(id))
            .map(|live| live.entry.clone());
        Ok((declared, stored))
    }

    /// Find a resource in the named shared vault, or else in the first of
    /// the universe's shared vaults that holds it. A vault this connection
    /// cannot read is passed over: the resource is reported missing from it
    /// only when no other vault holds it.
    async fn find(
        &mut self,
        section: &'static str,
        id: &str,
        vault: Option<&str>,
    ) -> Result<Lookup> {
        let list = self.list().await?;
        let candidates = match vault {
            Some(name) => match list.iter().find(|listed| listed.is(name)) {
                Some(listed) => vec![listed.clone()],
                None => return Ok(Lookup::NotUsed),
            },
            None => list,
        };
        let mut unreadable = None;
        for listed in candidates {
            let (declared, stored) = self.entry(&listed, section, id).await?;
            if declared.is_some() || stored.is_some() {
                return Ok(Lookup::Found(SharedReference {
                    referenced: section,
                    id: id.to_owned(),
                    vault: listed.label().to_owned(),
                    declared,
                    stored,
                }));
            }
            if unreadable.is_none() && self.unreadable.contains(listed.label()) {
                unreadable = Some(listed.label().to_owned());
            }
        }
        Ok(unreadable.map_or(Lookup::Missing, Lookup::Unreadable))
    }
}

/// The references of a document's entries that are found in a shared vault.
#[derive(Debug, Default)]
pub(super) struct FoundReferences {
    /// As the runtime resolves them when the entry is written.
    written: SharedReferences,
    /// As the stored record keeps them while the entry is not written: a
    /// reference that leaves its vault out keeps the vault it was stored
    /// with, even where a lookup now finds the resource elsewhere.
    kept: SharedReferences,
}

/// The plan shows the vault each reference to a shared vault resolved to:
/// the one a write resolves it to, or, for a record that is not written, the
/// one it keeps.
fn note_shared_references(mut steps: Vec<Step>, found: &FoundReferences) -> Vec<Step> {
    for step in &mut steps {
        let references = if step.action.changes() {
            &found.written
        } else {
            &found.kept
        };
        let Some(found) = references.get(&(step.section, step.id.clone())) else {
            continue;
        };
        let notes: Vec<String> = found
            .iter()
            .map(|reference| {
                format!(
                    "{}/{} from vault {}",
                    reference.referenced, reference.id, reference.vault
                )
            })
            .collect();
        let mut message = step.message.take().into_iter().collect::<Vec<_>>();
        message.extend(notes);
        step.message = Some(message.join("; "));
    }
    steps
}

/// The raw entries of a vault document's sections.
fn vault_sections(document: &VaultDocument) -> BTreeMap<&'static str, Vec<Value>> {
    let mut sections = BTreeMap::new();
    if let Some(credentials) = &document.credentials {
        sections.insert("credentials", credentials.clone());
    }
    if let Some(providers) = &document.providers {
        sections.insert("providers", providers.clone());
    }
    sections
}

/// The entries and rules of a vault document, entries in normal form, for
/// the universe documents of the same run that refer to them or choose the
/// vault. An entry that does not check is left out: planning the vault
/// document reports it.
pub(crate) fn declared_vault(document: &VaultDocument) -> DeclaredVault {
    let sections = vault_sections(document);
    let mut declared = DeclaredVault {
        rules: document.applies_to.clone(),
        ..DeclaredVault::default()
    };
    for resource in vault_resources() {
        let Some(raw) = sections.get(resource.section()) else {
            continue;
        };
        let entries: BTreeMap<String, Value> = raw
            .iter()
            .filter_map(|raw| {
                check_entries(resource.as_ref(), std::slice::from_ref(raw))
                    .ok()?
                    .pop()
            })
            .map(|entry| (entry.id, entry.body))
            .collect();
        match resource.section() {
            "credentials" => declared.credentials = entries,
            _ => declared.providers = entries,
        }
    }
    declared
}

/// Phase 1 for every section a document contains.
fn check_sections(
    resources: &[Box<dyn Resource>],
    sections: &BTreeMap<&'static str, Vec<Value>>,
) -> Result<BTreeMap<&'static str, Vec<Entry>>> {
    let mut entries = BTreeMap::new();
    for resource in resources {
        let Some(raw) = sections.get(resource.section()) else {
            continue;
        };
        entries.insert(resource.section(), check_entries(resource.as_ref(), raw)?);
    }
    Ok(entries)
}

fn defined_ids(
    entries: &BTreeMap<&'static str, Vec<Entry>>,
) -> BTreeMap<&'static str, BTreeSet<String>> {
    entries
        .iter()
        .map(|(section, entries)| {
            (
                *section,
                entries.iter().map(|entry| entry.id.clone()).collect(),
            )
        })
        .collect()
}

/// Phase 2 for secrets: every source is resolved, and all that are missing
/// are reported together before anything is read.
fn resolve_secrets(
    subject: &str,
    directory: &std::path::Path,
    entries: &BTreeMap<&'static str, Vec<Entry>>,
) -> Result<BTreeMap<(&'static str, String), String>> {
    let mut secrets = BTreeMap::new();
    let mut missing = Vec::new();
    for (section, entries) in entries {
        for entry in entries {
            let Some(source) = &entry.secret else {
                continue;
            };
            match source.resolve(directory) {
                Ok(value) => {
                    secrets.insert((*section, entry.id.clone()), value);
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
    Ok(secrets)
}

/// Phase 2 for state: the current state of each section the document
/// contains.
async fn read_state(
    subject: &str,
    resources: &[Box<dyn Resource>],
    entries: &BTreeMap<&'static str, Vec<Entry>>,
    sections: &BTreeMap<&'static str, Vec<Value>>,
    target: &Target,
) -> Result<BTreeMap<&'static str, BTreeMap<String, Live>>> {
    let mut state = BTreeMap::new();
    for resource in resources {
        let Some(section_entries) = entries.get(resource.section()) else {
            continue;
        };
        let wanted = wanted_for(resource.as_ref(), section_entries, sections);
        let live = resource
            .read(target, &wanted)
            .await
            .with_context(|| format!("{subject}: read {}", resource.section()))?;
        state.insert(resource.section(), live);
    }
    Ok(state)
}

/// Phase 3 for every section: a step per entry, and a removal for each
/// resource of an owned scope the document leaves out.
async fn plan_sections(
    subject: &str,
    resources: &[Box<dyn Resource>],
    entries: &BTreeMap<&'static str, Vec<Entry>>,
    state: &BTreeMap<&'static str, BTreeMap<String, Live>>,
    secrets: &BTreeMap<(&'static str, String), String>,
    target: &Target,
) -> Result<Vec<Step>> {
    let mut steps = Vec::new();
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
                    subject,
                    index,
                    resource.as_ref(),
                    target,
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
                    let mut step = Step::new(subject, resource.section(), id, Action::Remove);
                    step.work = Some(Work::Remove {
                        resource: index,
                        live: existing.clone(),
                    });
                    steps.push(step);
                }
            }
        }
    }
    Ok(steps)
}

/// Phase 4. Stops at the first refusal; every write is safe to repeat, so
/// running `apply` again continues from there.
pub(crate) async fn apply(
    plan: &mut DocumentPlan,
    personal: &mut super::platform::PersonalOrganizations,
) -> Result<()> {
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
        let creates_universe = matches!(work, Work::CreateUniverse(_));
        let result = match work {
            Work::Platform(work) => super::platform::run(&plan.target, work, personal).await,
            Work::ConfigureUniverse { mut configuration } => {
                configuration["universe"] = json!(plan.target.universe_id);
                plan.target
                    .call("deployment/universes/configuration/put", configuration)
                    .await
                    .map(drop)
            }
            Work::CreateUniverse(creation) => {
                create_universe(&mut plan.target, creation, personal).await
            }
            Work::CreateVault { params } => create_vault(&mut plan.target, params).await,
            Work::ConfigureVault { mut changes } => {
                changes["vault"] = json!(plan.target.vault_id);
                plan.target
                    .call("deployment/vaults/put", changes)
                    .await
                    .map(drop)
            }
            Work::PutEnvironmentProvider { params } => plan
                .target
                .call("deployment/environment-providers/put", params)
                .await
                .map(drop),
            Work::PutUniverseVaults { vaults } => {
                let params = json!({ "universe": plan.target.universe_id, "vaults": vaults });
                plan.target
                    .call("deployment/universes/vaults/put", params)
                    .await
                    .map(drop)
            }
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
            Work::WorkspaceContents(work) => {
                super::workspaces::write_workspace_contents(&plan.target.api, &work).await
            }
            Work::PutDocument {
                content,
                starter,
                stage,
                snapshots,
            } => put_document(plan, content, starter, stage, &snapshots).await,
            Work::CredentialSecret {
                id,
                secret,
                expires_at,
            } => set_credential_secret(&plan.target, &id, &secret, expires_at).await,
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
        if creates_universe {
            refuse_template_owned(plan, index + 1).await?;
        }
    }
    Ok(())
}

/// Through Platform a universe is created with its required templates
/// already applied, so they own what they wrote before the document's
/// sections are written. The plan could not see that: a document never
/// manages a resource a template owns, so a later step that would is a
/// conflict, and nothing more is written.
async fn refuse_template_owned(plan: &mut DocumentPlan, from: usize) -> Result<()> {
    if !plan.target.api.connection().is_platform()
        || !plan.steps[from..].iter().any(|step| {
            (step.work.is_some() || step.document) && super::templates::may_be_owned(step.section)
        })
    {
        return Ok(());
    }
    let universe = plan
        .target
        .universe_id
        .clone()
        .context("the created universe has no UUID")?;
    let templates = super::templates::read_universe_templates(&plan.target, &universe)
        .await
        .with_context(|| {
            format!(
                "{}: the universe was created; read its templates. Later changes were not attempted",
                plan.subject
            )
        })?;
    let owned = super::templates::mark_owned(&mut plan.steps[from..], &templates);
    if owned > 0 {
        bail!(
            "{}: the universe was created with its required templates, which manage {owned} of the document's entries; leave those out of the document and run `config apply` again. Later changes were not attempted.",
            plan.subject
        );
    }
    Ok(())
}

/// Put the universe document, all of it or one stage, and mark the entries
/// it wrote as done. An entry the Platform skipped or failed to write fails
/// the command with its message.
async fn put_document(
    plan: &mut DocumentPlan,
    content: Value,
    starter: Option<bool>,
    stage: Option<&'static str>,
    snapshots: &[super::workspaces::WorkspaceSnapshot],
) -> Result<()> {
    let universe = plan
        .target
        .universe_id
        .clone()
        .context("the universe does not exist")?;
    // The files go straight into the universe: the document names their
    // snapshots, which the Platform uses as they are.
    for snapshot in snapshots {
        super::workspaces::upload_snapshot(&plan.target.api, snapshot)
            .await
            .with_context(|| plan.subject.clone())?;
    }
    let mut params = json!({ "universe": universe, "content": content });
    if let Some(starter) = starter {
        params["starter"] = json!(starter);
    }
    if let Some(stage) = stage {
        params["stage"] = json!(stage);
    }
    let outcome =
        super::platform::call(&plan.target, "platform/universes/document/put", params).await?;
    let report = &outcome["link"]["report"];
    let mut failures: Vec<String> = report["error"]
        .as_str()
        .map(str::to_owned)
        .into_iter()
        .collect();
    for entry in report["entries"].as_array().into_iter().flatten() {
        if !matches!(entry["outcome"].as_str(), Some("failed" | "skipped")) {
            continue;
        }
        let Some((section, id)) = super::templates::entry_key(entry) else {
            continue;
        };
        let message = match (entry["message"].as_str(), entry["heldByTemplate"].as_str()) {
            (Some(message), _) => message.to_owned(),
            (None, Some(template)) => format!("template {template} manages it in this universe"),
            (None, None) => entry["outcome"].as_str().unwrap_or_default().to_owned(),
        };
        if let Some(step) = plan
            .steps
            .iter_mut()
            .find(|step| step.document && step.section == section && step.id == id)
        {
            step.action = Action::Failed;
            step.message = Some(message.clone());
        }
        failures.push(format!("{section}/{id}: {message}"));
    }
    for step in &mut plan.steps {
        if step.document
            && step.action.changes()
            && (stage != Some(CREDENTIALS_STAGE) || step.section == "credentials")
            && !(stage == Some(CREDENTIALS_STAGE) && step.action == Action::Remove)
            && step.work.is_none()
        {
            step.done = true;
        }
    }
    if !failures.is_empty() {
        bail!(
            "the Platform did not apply every entry of the universe document:\n  {}",
            failures.join("\n  ")
        );
    }
    Ok(())
}

/// Set the secret of a credential the universe document manages: its
/// settings as the Platform stored them, the secret, and its expiry.
async fn set_credential_secret(
    target: &Target,
    id: &str,
    secret: &str,
    expires_at: Option<Value>,
) -> Result<()> {
    let listed = target.call("credentials/list", json!({})).await?;
    let (_, live) = listed["credentials"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|view| view["credentialId"] == id)
        .find_map(Credentials::live)
        .with_context(|| format!("credentials/{id} does not exist after the Platform wrote the document's credentials"))?;
    let mut entry = live.entry;
    if let Some(fields) = entry.as_object_mut() {
        match expires_at {
            Some(expiry) => fields.insert("expiresAtMs".to_owned(), expiry),
            None => fields.remove("expiresAtMs"),
        };
    }
    target
        .call(
            "credentials/put",
            Credentials::params(&entry, Some(secret), false),
        )
        .await
        .map(drop)
}

async fn create_universe(
    target: &mut Target,
    creation: Creation,
    personal: &super::platform::PersonalOrganizations,
) -> Result<()> {
    let Creation {
        handle,
        protected,
        metadata,
        initial_owner,
        name,
        universe_id,
        organization,
        vaults,
    } = creation;
    let handle = handle.as_str();
    let platform = target.api.connection().is_platform();
    eprintln!(
        "Provisioning universe {handle}: {universe_id}. Retry this document with --universe-id {universe_id} if interrupted."
    );
    let mut params = json!({ "universeId": universe_id.to_string(), "handle": handle, "protected":protected,"metadata":metadata });
    let response = if platform {
        params["organizationId"] = json!(match &organization {
            Some(handle) if personal.contains_key(handle) => personal[handle]
                .id
                .clone()
                .context("personal organization has not been created")?,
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
        if !vaults.is_empty() {
            params["vaults"] = json!(vaults);
        }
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

/// Create the vault a vault document declares and pin the target to it.
async fn create_vault(target: &mut Target, params: Value) -> Result<()> {
    let response = target.call("deployment/vaults/create", params).await?;
    let vault_id = response["vault"]["vaultId"]
        .as_str()
        .context("server did not return the created vault")?;
    target.select_vault(vault_id.to_owned());
    Ok(())
}

/// Resolve the document's handle and pin the client to the universe's UUID.
pub(crate) async fn connect(base: &ResolvedConnection, handle: Option<&str>) -> Result<Target> {
    let Some(handle) = handle else {
        return Ok(Target::new(
            HttpAgentApi::with_connection(base.clone()),
            None,
            true,
        ));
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
    let mut target = Target::new(api, None, false);
    if let Some(universe_id) = universe_id {
        target.select_universe(universe_id);
    }
    Ok(target)
}

/// Whether a universe document declares a workspace, which a template may
/// own.
fn declares_workspaces(document: &super::document::UniverseDocument) -> bool {
    document
        .workspaces
        .as_ref()
        .is_some_and(|workspaces| !workspaces.is_empty())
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
    if let Some(workspaces) = &document.workspaces {
        sections.insert(
            "workspaces",
            workspaces
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()?,
        );
    }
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
pub(super) fn check_entries(resource: &dyn Resource, raw: &[Value]) -> Result<Vec<Entry>> {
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

/// The resources an entry refers to, as (section, id, vault). Only a
/// reference to a credential or a provider's key from an MCP server or an
/// environment binding may name a vault; see [`can_be_shared`].
fn references(section: &str, entry: &Value) -> Vec<(&'static str, String, Option<String>)> {
    let mut found = Vec::new();
    let mut add = |section: &'static str, reference: &Value, field: &str| {
        if let Some(id) = reference[field].as_str() {
            let vault = reference["vault"].as_str().map(str::to_owned);
            found.push((section, id.to_owned(), vault));
        }
    };
    match section {
        "providers" => {
            add("credentials", &entry["config"], "credentialId");
            // An endpoint header may carry a credential's secret.
            for header in entry["config"]["endpoint"]["headers"]
                .as_object()
                .into_iter()
                .flatten()
            {
                add("credentials", header.1, "credentialId");
            }
        }
        "mcpServers" => {
            add("credentials", &entry["credential"], "credentialId");
            for header in entry["headers"].as_object().into_iter().flatten() {
                add("credentials", header.1, "credentialId");
            }
        }
        "environments" => {
            if entry["source"]["type"] == "registered" {
                add("registrationKeys", &entry["source"], "registrationKeyId");
            }
        }
        "environments.credentials" => {
            add("credentials", &entry["source"], "credentialId");
            add("providers", &entry["source"], "providerId");
        }
        "profiles" => {
            for attachment in entry["config"]["features"]["environments"]["environments"]
                .as_array()
                .into_iter()
                .flatten()
            {
                add("environments", attachment, "environmentId");
            }
            // An attached snapshot names no workspace.
            for attachment in entry["config"]["features"]["vfs"]["workspaces"]
                .as_array()
                .into_iter()
                .flatten()
            {
                add("workspaces", attachment, "workspaceId");
            }
        }
        _ => {}
    }
    found
}

/// Whether a section's references are looked up in the universe's shared
/// vaults too. A provider's own references stay in the vault that holds it.
fn can_be_shared(section: &str) -> bool {
    matches!(section, "mcpServers" | "environments.credentials")
}

/// A reference must resolve to an entry of the document or to a resource
/// that already exists in the target. Where `vaults` is given, a reference
/// from an MCP server or environment binding may also resolve to a shared
/// vault the universe uses, as the runtime resolves it when the reference
/// is written; those are returned so the plan can show them.
async fn check_references(
    subject: &str,
    resources: &[Box<dyn Resource>],
    entries: &BTreeMap<&'static str, Vec<Entry>>,
    defined: &BTreeMap<&'static str, BTreeSet<String>>,
    target: &Target,
    state: &mut BTreeMap<&'static str, BTreeMap<String, Live>>,
    mut vaults: Option<&mut VaultSearch<'_>>,
) -> Result<FoundReferences> {
    let mut dangling = Vec::new();
    let mut found_references = FoundReferences::default();
    let own_vault = |vault: &str| target.universe_id.as_deref() == Some(vault);
    for (section, section_entries) in entries {
        for entry in section_entries {
            let kept_vaults = if can_be_shared(section) {
                let resource = resources
                    .iter()
                    .find(|resource| resource.section() == *section)
                    .context("referencing section has no resource")?;
                kept_vaults(
                    resource.as_ref(),
                    section,
                    &entry.body,
                    state.get(section).and_then(|live| live.get(&entry.id)),
                )
            } else {
                Vec::new()
            };
            let key = (*section, entry.id.clone());
            for (index, (referenced, id, vault)) in
                references(section, &entry.body).into_iter().enumerate()
            {
                // Left out, the vault the stored record keeps, where that is
                // a shared vault: the plan names it for a record it does not
                // write.
                let kept = kept_vaults
                    .get(index)
                    .cloned()
                    .flatten()
                    .filter(|kept| !own_vault(kept));
                if let Some(kept) = &kept {
                    let label = match vaults.as_deref_mut() {
                        Some(search) => search
                            .label(kept)
                            .await
                            .with_context(|| subject.to_owned())?,
                        None => kept.clone(),
                    };
                    found_references
                        .kept
                        .entry(key.clone())
                        .or_default()
                        .push(SharedReference {
                            referenced,
                            id: id.clone(),
                            vault: label,
                            declared: None,
                            stored: None,
                        });
                }
                // The universe's own vault is named by the universe's UUID.
                let own = vault.as_deref().is_none_or(own_vault);
                if own {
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
                    if known {
                        continue;
                    }
                }
                let search = match vaults.as_deref_mut() {
                    Some(search) if can_be_shared(section) && !(own && vault.is_some()) => search,
                    _ => {
                        dangling.push(match vault.as_deref().filter(|_| !own) {
                            Some(vault) => format!(
                                "{section}/{} refers to {referenced}/{id} in vault {vault}; a reference to a shared vault needs a direct runtime connection",
                                entry.id
                            ),
                            None => format!(
                                "{section}/{} refers to {referenced}/{id}, which is neither in the document nor in the target",
                                entry.id
                            ),
                        });
                        continue;
                    }
                };
                let named = vault.as_deref().filter(|_| !own);
                // Through Platform a shared vault is known only by its UUID.
                if search.through_platform
                    && let Some(vault) = named.filter(|vault| uuid::Uuid::parse_str(vault).is_err())
                {
                    dangling.push(format!(
                        "{section}/{} refers to {referenced}/{id} in vault {vault}; a reference to a shared vault by handle needs a direct runtime connection, or name the vault by its UUID",
                        entry.id
                    ));
                    continue;
                }
                match search
                    .find(referenced, &id, named)
                    .await
                    .with_context(|| subject.to_owned())?
                {
                    Lookup::Found(found) => {
                        if kept.is_none() {
                            found_references
                                .kept
                                .entry(key.clone())
                                .or_default()
                                .push(found.clone());
                        }
                        found_references
                            .written
                            .entry(key.clone())
                            .or_default()
                            .push(found);
                    }
                    Lookup::Missing => dangling.push(match named {
                        Some(vault) => format!(
                            "{section}/{} refers to {referenced}/{id} in vault {vault}, which neither its vault document nor the vault holds",
                            entry.id
                        ),
                        None => format!(
                            "{section}/{} refers to {referenced}/{id}, which is neither in the document nor in the target or a vault it uses",
                            entry.id
                        ),
                    }),
                    Lookup::NotUsed => dangling.push(format!(
                        "{section}/{} refers to {referenced}/{id} in vault {}, which the universe does not use; list the vault under `vaults`",
                        entry.id,
                        named.unwrap_or_default()
                    )),
                    Lookup::Unreadable(vault) => dangling.push(format!(
                        "{section}/{} refers to {referenced}/{id}, which may be in vault {vault}; through Platform only a Platform Admin reads a vault the universe does not use yet, so apply the universe's `vaults` first and then this reference",
                        entry.id
                    )),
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
    Ok(found_references)
}

/// For each reference of an entry, in the order [`references`] lists them:
/// the vault its stored record keeps it in, where the entry leaves the vault
/// out and names the same resource as the record. Such a reference takes
/// over the stored vault (see [`Resource::adopt`]), so the record is not
/// written again and keeps using that vault.
fn kept_vaults(
    resource: &dyn Resource,
    section: &str,
    entry: &Value,
    live: Option<&Live>,
) -> Vec<Option<String>> {
    let declared = references(section, entry);
    let Some(live) = live else {
        return vec![None; declared.len()];
    };
    let mut adopted = entry.clone();
    resource.adopt(&mut adopted, &live.entry);
    let adopted = references(section, &adopted);
    if adopted.len() != declared.len() {
        return vec![None; declared.len()];
    }
    declared
        .into_iter()
        .zip(adopted)
        .map(|((_, _, vault), (_, _, kept))| if vault.is_none() { kept } else { None })
        .collect()
}

/// What a document binds into an environment must be something the runtime
/// will bind: commands on the machine receive the plain value, so a
/// credential has to be retrievable, and the only provider credential that
/// may be bound is a model provider's API key, whose provider allows it
/// (`bindable`). The runtime refuses anything else when the binding is
/// written; this refuses the document before anything is written. Runs
/// after the references are resolved, so a credential or provider that is
/// only in the target, or in a shared vault, has been read.
fn check_bound_credentials(
    subject: &str,
    entries: &BTreeMap<&'static str, Vec<Entry>>,
    state: &BTreeMap<&'static str, BTreeMap<String, Live>>,
    shared: &SharedReferences,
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
    let mut refused = Vec::new();
    for binding in entries
        .get("environments.credentials")
        .into_iter()
        .flatten()
    {
        let source = &binding.body["source"];
        // A source found in a shared vault is judged as that vault holds it.
        let in_shared = |section: &str, id: &str| {
            shared
                .get(&("environments.credentials", binding.id.clone()))
                .into_iter()
                .flatten()
                .find(|found| found.referenced == section && found.id == id)
        };
        let lookup = |section: &str, id: &str| match in_shared(section, id) {
            Some(found) => (
                found.declared.as_ref(),
                found.stored.as_ref(),
                format!(" in vault {}", found.vault),
                false,
            ),
            None => (
                declared(section, id),
                stored(section, id),
                String::new(),
                true,
            ),
        };
        if let Some(credential_id) = source["credentialId"].as_str() {
            let (declared, stored, place, _) = lookup("credentials", credential_id);
            if let Some(fix) = brokered_binding_fix(credential_id, declared, stored) {
                refused.push(format!(
                    "environments.credentials/{} binds credentials/{credential_id}{place}, {fix}",
                    binding.id
                ));
            }
        }
        if let Some(provider_id) = source["providerId"].as_str() {
            let (declared, stored, place, own) = lookup("providers", provider_id);
            let provider = declared.or(stored);
            match provider.and_then(|provider| provider["config"]["type"].as_str()) {
                Some("modelApiKey") => {
                    // Left out, the stored setting stays; a provider that
                    // is not stored yet takes its vault's default.
                    let bindable = |provider: Option<&Value>| {
                        provider.and_then(|provider| provider["bindable"].as_bool())
                    };
                    if !bindable(declared).or(bindable(stored)).unwrap_or(own) {
                        refused.push(format!(
                            "environments.credentials/{} binds the API key of providers/{provider_id}{place}, which does not allow binding it into environments. Declare the provider with `bindable: true`",
                            binding.id
                        ));
                    }
                }
                Some(kind) => {
                    let fix = if kind == "githubApp" {
                        "is a GitHub App, whose private key cannot be bound. Bind a retrievable GitHub App installation credential instead, which supplies a short-lived installation token"
                    } else {
                        "is not a model API key provider. Only a model provider's stored API key can be bound"
                    };
                    refused.push(format!(
                        "environments.credentials/{} binds the credential of providers/{provider_id}{place}, which {fix}",
                        binding.id
                    ));
                }
                None => {}
            }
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
    credential_id: &str,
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
            "which the document declares as brokered although it is stored as retrievable. Add `exposure: retrievable` to credentials/{credential_id}: that states what is stored, and no new id is needed"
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
        step.message = resource.create_note(
            &entry.id,
            &entry.body,
            secret.as_deref(),
            target.vault.as_deref(),
        );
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
        let model = json!({ "providerId": "router", "config": { "type": "modelOAuth", "credentialId": "login" } });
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
            json!([{ "credentialId": "tracker-token", "secretFrom": { "env": "TRACKER_TOKEN" } }]),
        )
        .unwrap();
        assert_eq!(checked[0].id, "tracker-token");
        assert_eq!(
            checked[0].secret,
            Some(SecretSource::Env("TRACKER_TOKEN".to_owned()))
        );
        assert!(checked[0].body.get("secretFrom").is_none());
        assert!(checked[0].body.get("secret").is_none());

        for (raw, expected) in [
            (
                json!([{ "credentialId": "t", "secret": "plaintext" }]),
                "never holds a secret",
            ),
            (
                json!([{ "credentialId": "t", "secretFrom": { "vault": "x" } }]),
                "must be { env: NAME } or { file: PATH }",
            ),
            (
                json!([{ "credentialId": "t", "secretFrom": { "env": "T" }, "dryRun": true }]),
                "unknown field `dryRun`",
            ),
            (
                json!([
                    { "credentialId": "t", "secretFrom": { "env": "T" } },
                    { "credentialId": "t", "secretFrom": { "env": "T" } }
                ]),
                "declared twice",
            ),
        ] {
            let error = format!("{:#}", entries(&Credentials, raw).err().expect(expected));
            assert!(error.contains(expected), "{error}");
        }
        // A credential may leave its token out; its value is managed elsewhere.
        let kept = entries(&Credentials, json!([{ "credentialId": "t" }])).unwrap();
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
        Target::new(
            HttpAgentApi::with_connection(Default::default()),
            (!deployment).then(|| uuid::Uuid::nil().to_string()),
            deployment,
        )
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
                        { "envName": "TRACKER_TOKEN", "source": { "type": "credential", "credentialId": "tracker-token" } }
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
            [("registrationKeys", "runners".to_owned(), None)]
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
                    "credentialId": "router-sign-in",
                    "endpoint": {
                        "baseUrl": "https://router.example/v1",
                        "apiKinds": ["openai:completions"],
                        "headers": {
                            "X-Api-Key": { "type": "credential", "credentialId": "router-key" },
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
                ("credentials", "router-sign-in".to_owned(), None),
                ("credentials", "router-key".to_owned(), None)
            ]
        );
        assert_eq!(
            references("environments.credentials", &bindings[0].body),
            [("credentials", "tracker-token".to_owned(), None)]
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

    /// No reference was found in a shared vault.
    fn none() -> SharedReferences {
        SharedReferences::new()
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
        let binding = || bound(json!({ "type": "credential", "credentialId": "repo-token" }));
        let declared = |exposure: &str| {
            checked(
                "credentials",
                &Credentials,
                json!([{ "credentialId": "repo-token", "exposure": exposure, "secretFrom": { "env": "T" } }]),
            )
        };

        // Declared in the same document.
        let retrievable = BTreeMap::from([declared("retrievable"), binding()]);
        check_bound_credentials("universe demo", &retrievable, &BTreeMap::new(), &none()).unwrap();
        let brokered = BTreeMap::from([declared("brokered"), binding()]);
        let error = check_bound_credentials("universe demo", &brokered, &BTreeMap::new(), &none())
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
                json!([{ "credentialId": "repo-token", "secretFrom": { "env": "T" } }]),
            ),
            binding(),
        ]);
        assert!(
            check_bound_credentials("universe demo", &defaulted, &BTreeMap::new(), &none())
                .is_err()
        );

        // Only in the target: judged as it is stored.
        let only_binding = BTreeMap::from([binding()]);
        let stored = |exposure: &str| {
            BTreeMap::from([(
                "credentials",
                BTreeMap::from([(
                    "repo-token".to_owned(),
                    live(json!({ "credentialId": "repo-token", "exposure": exposure })),
                )]),
            )])
        };
        check_bound_credentials(
            "universe demo",
            &only_binding,
            &stored("retrievable"),
            &none(),
        )
        .unwrap();
        assert!(
            check_bound_credentials("universe demo", &only_binding, &stored("brokered"), &none())
                .is_err()
        );
    }

    #[test]
    fn the_fix_for_a_brokered_binding_depends_on_what_is_stored() {
        let brokered = json!({ "credentialId": "repo-token", "exposure": "brokered" });
        let retrievable = json!({ "credentialId": "repo-token", "exposure": "retrievable" });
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
        let binding = BTreeMap::from([bound(json!({ "type": "providerKey", "providerId": "p" }))]);

        check_bound_credentials(
            "universe demo",
            &binding,
            &provider(json!({ "type": "modelApiKey" })),
            &none(),
        )
        .unwrap();

        let github = check_bound_credentials(
            "universe demo",
            &binding,
            &provider(json!({ "type": "githubApp", "appId": "1" })),
            &none(),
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
                &provider(json!({ "type": "modelOAuth", "credentialId": "g" })),
                &none(),
            )
            .is_err()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_credentials_exposure_cannot_be_changed_by_apply() {
        let declared = entries(
            &Credentials,
            json!([{ "credentialId": "repo-token", "exposure": "retrievable", "secretFrom": { "env": "T" } }]),
        )
        .unwrap()
        .remove(0);
        let stored = live(json!({ "credentialId": "repo-token", "exposure": "brokered" }));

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
            json!([{ "credentialId": "repo-token", "secretFrom": { "env": "T" } }]),
        )
        .unwrap()
        .remove(0);
        let upgraded = live(json!({ "credentialId": "repo-token", "exposure": "retrievable" }));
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
    async fn a_credential_without_its_secret_is_written_without_one() {
        let declared = entries(
            &Credentials,
            json!([{ "credentialId": "tracker-token", "displayName": "Tracker" }]),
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
            "  create      credentials/tracker-token: no secret; set it in the UI or with `lightspeed credential replace tracker-token`"
        );
        let params = Credentials::params(&entry, None, false);
        assert!(params.get("secret").is_none(), "{params}");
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
        assert!(params.get("secret").is_none(), "{params}");
        assert!(params.get("clearSecret").is_none(), "{params}");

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
            json!([{ "credentialId": "tracker-token", "secretFrom": { "env": "TRACKER_TOKEN" } }]),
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
        assert_eq!(params["secret"], "tracker-token-value");
    }

    fn with_field(entry: &Value, field: &str, value: Value) -> Value {
        let mut entry = entry.clone();
        entry[field] = value;
        entry
    }

    fn vault_document(raw: Value) -> VaultDocument {
        serde_json::from_value(raw).unwrap()
    }

    fn shared(
        binding: &str,
        referenced: &'static str,
        id: &str,
        declared: Option<Value>,
        stored: Option<Value>,
    ) -> SharedReferences {
        BTreeMap::from([(
            ("environments.credentials", binding.to_owned()),
            vec![SharedReference {
                referenced,
                id: id.to_owned(),
                vault: "research-shared".to_owned(),
                declared,
                stored,
            }],
        )])
    }

    #[test]
    fn a_brokered_credential_in_a_vault_document_needs_an_audience() {
        let document = |credentials: Value| {
            vault_document(json!({
                "schemaVersion": 1, "kind": "vault", "handle": "research-shared",
                "credentials": credentials,
            }))
        };
        let error = check_vault(&document(json!([
            { "credentialId": "tracker-token", "secretFrom": { "env": "T" } },
            { "credentialId": "bounded", "audience": "https://tracker.example.com" },
            { "credentialId": "repo-token", "exposure": "retrievable" },
        ])))
        .unwrap_err()
        .to_string();
        assert!(error.contains("credentials/tracker-token"), "{error}");
        assert!(error.contains("`audience`"), "{error}");
        assert!(!error.contains("bounded"), "{error}");
        assert!(!error.contains("repo-token"), "{error}");
        check_vault(&document(json!([
            { "credentialId": "bounded", "audience": "https://tracker.example.com" },
        ])))
        .unwrap();
    }

    #[test]
    fn a_vault_document_takes_no_provider_that_uses_a_sign_in_credential() {
        let document = |providers: Value| {
            vault_document(json!({
                "schemaVersion": 1, "kind": "vault", "handle": "research-shared",
                "providers": providers,
            }))
        };
        let error = check_vault(&document(json!([
            { "providerId": "router", "config": { "type": "modelOAuth", "credentialId": "router-login" } },
            { "providerId": "openai", "config": { "type": "modelApiKey" } },
        ])))
        .unwrap_err()
        .to_string();
        assert!(error.contains("providers/model:router"), "{error}");
        assert!(
            error.contains("which a shared vault does not hold"),
            "{error}"
        );
        assert!(!error.contains("openai"), "{error}");
        // What a shared vault holds: API-key and endpoint model providers,
        // and GitHub Apps.
        check_vault(&document(json!([
            { "providerId": "openai", "config": { "type": "modelApiKey" } },
            {
                "providerId": "local",
                "config": {
                    "type": "modelEndpoint",
                    "endpoint": { "baseUrl": "http://localhost:11434/v1", "apiKinds": ["openai:completions"] },
                },
            },
            { "providerId": "github-app", "config": { "type": "githubApp", "appId": "12345" } },
        ])))
        .unwrap();
    }

    #[test]
    fn a_vault_document_declares_its_entries_for_the_run() {
        let declared = declared_vault(&vault_document(json!({
            "schemaVersion": 1, "kind": "vault", "handle": "research-shared",
            "credentials": [
                { "credentialId": "tracker-token", "audience": "https://t", "secretFrom": { "env": "T" } },
                { "credentialId": "typo", "displayNam": "x" },
            ],
            "providers": [{ "providerId": "openai", "config": { "type": "modelApiKey" } }],
        })));
        let credential = &declared.credentials["tracker-token"];
        assert!(credential.get("secretFrom").is_none(), "{credential}");
        assert!(!declared.credentials.contains_key("typo"));
        // Providers are known by the id the runtime stores them under.
        assert!(declared.providers.contains_key("model:openai"));
        assert!(declared.section("mcpServers").is_none());
    }

    #[test]
    fn a_reference_names_its_vault_and_only_server_and_binding_references_are_shared() {
        let server = McpServers
            .normalize(json!({
                "serverId": "tracker",
                "serverUrl": "https://tracker.example.com/mcp",
                "defaultServerLabel": "tracker",
                "credential": { "type": "credential", "credentialId": "own-token" },
                "headers": { "x-api-key": { "type": "credential", "credentialId": "tracker-token", "vault": "research-shared" } },
            }))
            .unwrap();
        assert_eq!(
            references("mcpServers", &server),
            [
                ("credentials", "own-token".to_owned(), None),
                (
                    "credentials",
                    "tracker-token".to_owned(),
                    Some("research-shared".to_owned())
                ),
            ]
        );
        assert!(can_be_shared("mcpServers") && can_be_shared("environments.credentials"));
        assert!(!can_be_shared("providers") && !can_be_shared("profiles"));
    }

    #[test]
    fn a_profile_refers_to_the_workspaces_it_attaches_but_not_to_a_snapshot() {
        let profile = json!({
            "profileId": "reviewer",
            "config": { "features": { "vfs": { "version": 1, "workspaces": [
                { "path": "/docs", "workspaceId": "team-docs", "access": "read" },
                { "path": "/seed", "snapshotRef": "sha256:00", "access": "read" },
            ]}}},
        });
        assert_eq!(
            references("profiles", &profile),
            [("workspaces", "team-docs".to_owned(), None)]
        );
        // The workspaces a document declares are resources of their own,
        // written before the profiles that attach them.
        let sections: Vec<&str> = universe_resources()
            .iter()
            .map(|resource| resource.section())
            .collect();
        let position = |section: &str| sections.iter().position(|s| *s == section).unwrap();
        assert!(position("workspaces") < position("profiles"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_vault_a_template_attaches_comes_between_the_chosen_and_the_required() {
        let base = ResolvedConnection::default();
        let declared = Declared::default();
        let mut vaults = PlatformVaults::new(
            &base,
            "universe research",
            Some("universe-1".to_owned()),
            None,
            &declared,
        );
        let template =
            json!([{ "templateId": "tpl-1", "handle": "analyst-tools", "displayName": null }]);
        vaults.entries = Some(vec![
            json!({ "vaultId": "id-r", "handle": "r", "mode": "required", "chosen": false, "attached": true, "position": 3, "templates": template }),
            json!({ "vaultId": "id-t", "handle": "t", "mode": "offered", "chosen": false, "attached": true, "position": 2, "templates": template }),
            json!({ "vaultId": "id-a", "handle": "a", "mode": "offered", "chosen": true, "attached": true, "position": 1, "templates": template }),
            json!({ "vaultId": "id-o", "handle": "o", "mode": "offered", "chosen": false, "attached": false, "position": null, "templates": [] }),
        ]);
        let labels = |list: Vec<ListedVault>| -> Vec<String> {
            list.iter().map(|vault| vault.label().to_owned()).collect()
        };
        // A vault the universe chose stays its choice, even where a
        // template lists it too; a required one is required.
        assert_eq!(labels(vaults.chosen()), ["a"]);
        assert_eq!(labels(vaults.template_vaults()), ["t"]);
        assert_eq!(labels(vaults.list(None).await.unwrap()), ["a", "t", "r"]);
        // The universe's choices come first, the template's vaults after.
        let chosen = vec![listed("o", "id-o")];
        assert_eq!(
            labels(vaults.list(Some(chosen)).await.unwrap()),
            ["o", "t", "r"]
        );
    }

    #[test]
    fn a_listed_vault_is_named_by_handle_or_uuid() {
        let listed = ListedVault::from_view(
            "research-shared",
            &json!({ "vaultId": "vault-1", "handle": "research-shared" }),
        );
        assert!(listed.is("research-shared") && listed.is("vault-1"));
        assert!(!listed.is("other"));
        assert_eq!(listed.label(), "research-shared");
        let by_id = ListedVault {
            name: "vault-1".to_owned(),
            handle: None,
            id: None,
        };
        assert_eq!(by_id.label(), "vault-1");
    }

    #[test]
    fn a_binding_to_a_shared_vault_is_judged_as_the_vault_holds_it() {
        // A brokered credential in a shared vault cannot be bound either.
        let binding = BTreeMap::from([bound(
            json!({ "type": "credential", "credentialId": "repo-token" }),
        )]);
        let brokered = shared(
            "build-box/TOKEN",
            "credentials",
            "repo-token",
            None,
            Some(json!({ "credentialId": "repo-token", "exposure": "brokered" })),
        );
        let error = check_bound_credentials("universe demo", &binding, &BTreeMap::new(), &brokered)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("credentials/repo-token in vault research-shared"),
            "{error}"
        );
        let retrievable = shared(
            "build-box/TOKEN",
            "credentials",
            "repo-token",
            Some(json!({ "credentialId": "repo-token", "exposure": "retrievable" })),
            None,
        );
        check_bound_credentials("universe demo", &binding, &BTreeMap::new(), &retrievable).unwrap();

        // A shared vault's model API key is bound only where its provider
        // allows it, which it does not unless it says so.
        let binding = BTreeMap::from([bound(
            json!({ "type": "providerKey", "providerId": "model:openai" }),
        )]);
        let provider = |bindable: Option<bool>| {
            let mut provider =
                json!({ "providerId": "model:openai", "config": { "type": "modelApiKey" } });
            if let Some(bindable) = bindable {
                provider["bindable"] = json!(bindable);
            }
            provider
        };
        for (declared, stored) in [(None, Some(provider(None))), (Some(provider(None)), None)] {
            let found = shared(
                "build-box/TOKEN",
                "providers",
                "model:openai",
                declared,
                stored,
            );
            let error =
                check_bound_credentials("universe demo", &binding, &BTreeMap::new(), &found)
                    .unwrap_err()
                    .to_string();
            assert!(error.contains("`bindable: true`"), "{error}");
            assert!(error.contains("in vault research-shared"), "{error}");
        }
        for (declared, stored) in [
            (Some(provider(Some(true))), None),
            (None, Some(provider(Some(true)))),
            // Left out, the stored setting stays.
            (Some(provider(None)), Some(provider(Some(true)))),
        ] {
            let found = shared(
                "build-box/TOKEN",
                "providers",
                "model:openai",
                declared,
                stored,
            );
            check_bound_credentials("universe demo", &binding, &BTreeMap::new(), &found).unwrap();
        }

        // A universe's own provider allows it unless it says otherwise.
        let own = |bindable: Option<bool>| {
            BTreeMap::from([(
                "providers",
                BTreeMap::from([("model:openai".to_owned(), live(provider(bindable)))]),
            )])
        };
        check_bound_credentials("universe demo", &binding, &own(None), &none()).unwrap();
        assert!(
            check_bound_credentials("universe demo", &binding, &own(Some(false)), &none()).is_err()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_secret_left_out_of_a_vault_document_is_set_through_the_vault() {
        let vault = Target::for_vault(Default::default(), "research-shared", None);
        let credential = entries(
            &Credentials,
            json!([{ "credentialId": "tracker-token", "audience": "https://t" }]),
        )
        .unwrap()
        .remove(0);
        let step = plan_entry(
            "vault research-shared",
            0,
            &Credentials,
            &vault,
            &credential,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            step.message.as_deref(),
            Some(
                "no secret; set it with `lightspeed credential replace tracker-token --vault research-shared`"
            )
        );
        let provider = entries(
            &Providers,
            json!([{ "providerId": "openai", "config": { "type": "modelApiKey" } }]),
        )
        .unwrap()
        .remove(0);
        let step = plan_entry(
            "vault research-shared",
            1,
            &Providers,
            &vault,
            &provider,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            step.message
                .as_deref()
                .unwrap()
                .contains("`lightspeed models provider put openai --vault research-shared`"),
            "{:?}",
            step.message
        );
    }

    #[test]
    fn the_plan_shows_the_vault_a_reference_resolved_to() {
        let in_vault = |vault: &str| {
            BTreeMap::from([(
                ("mcpServers", "tracker".to_owned()),
                vec![SharedReference {
                    referenced: "credentials",
                    id: "tracker-token".to_owned(),
                    vault: vault.to_owned(),
                    declared: None,
                    stored: None,
                }],
            )])
        };
        // A write resolves the reference again; a record that is not
        // written keeps the vault it was stored with.
        let found = FoundReferences {
            written: in_vault("research-shared"),
            kept: in_vault("old-shared"),
        };
        let steps = note_shared_references(
            vec![
                Step::new("universe research", "mcpServers", "tracker", Action::Create),
                Step::new("universe research", "mcpServers", "other", Action::Create),
                Step::new(
                    "universe research",
                    "mcpServers",
                    "tracker",
                    Action::Unchanged,
                ),
            ],
            &found,
        );
        assert_eq!(
            steps[0].line(),
            "  create      mcpServers/tracker: credentials/tracker-token from vault research-shared"
        );
        assert_eq!(steps[1].message, None);
        assert_eq!(
            steps[2].message.as_deref(),
            Some("credentials/tracker-token from vault old-shared")
        );
    }

    #[test]
    fn a_reference_that_leaves_its_vault_out_keeps_the_stored_one() {
        let server = |vault: Option<&str>| {
            let mut header = json!({ "type": "credential", "credentialId": "tracker-token" });
            if let Some(vault) = vault {
                header["vault"] = json!(vault);
            }
            McpServers
                .normalize(json!({
                    "serverId": "tracker",
                    "serverUrl": "https://tracker.example.com/mcp",
                    "defaultServerLabel": "tracker",
                    "credential": { "type": "credential", "credentialId": "own-token" },
                    "headers": { "x-api-key": header },
                }))
                .unwrap()
        };
        let stored = live(server(Some("vault-a")));
        // Left out: the stored vault. Named: the document's own choice.
        // Nothing stored: nothing kept.
        assert_eq!(
            kept_vaults(&McpServers, "mcpServers", &server(None), Some(&stored)),
            [None, Some("vault-a".to_owned())]
        );
        assert_eq!(
            kept_vaults(
                &McpServers,
                "mcpServers",
                &server(Some("vault-b")),
                Some(&stored)
            ),
            [None, None]
        );
        assert_eq!(
            kept_vaults(&McpServers, "mcpServers", &server(None), None),
            [None, None]
        );
        // Another credential is not kept in the stored one's vault.
        let mut other = server(None);
        other["headers"]["x-api-key"]["credentialId"] = json!("other-token");
        assert_eq!(
            kept_vaults(&McpServers, "mcpServers", &other, Some(&stored)),
            [None, None]
        );
    }

    fn listed(handle: &str, id: &str) -> ListedVault {
        ListedVault {
            name: handle.to_owned(),
            handle: Some(handle.to_owned()),
            id: Some(id.to_owned()),
        }
    }

    /// The vault lists a plan puts, before and after the resources.
    fn vault_puts(live: &[ListedVault], wanted: &[&str]) -> (Option<Value>, Option<Value>) {
        let wanted: Vec<String> = wanted.iter().map(|name| (*name).to_owned()).collect();
        let steps = vault_list_steps("universe research", "research", live, &wanted);
        let vaults = |step: Option<Step>| {
            step.and_then(|step| match step.work {
                Some(Work::PutUniverseVaults { vaults }) => Some(json!(vaults)),
                _ => None,
            })
        };
        (vaults(steps.before), vaults(steps.after))
    }

    #[test]
    fn a_vault_is_attached_before_the_resources_and_detached_after_them() {
        let (a, b, c) = (
            listed("a", "id-a"),
            listed("b", "id-b"),
            listed("c", "id-c"),
        );
        // Unchanged: one step that puts nothing.
        let steps = vault_list_steps(
            "universe research",
            "research",
            std::slice::from_ref(&a),
            &["a".to_owned()],
        );
        assert_eq!(
            steps.before.map(|step| step.action),
            Some(Action::Unchanged)
        );
        assert!(steps.after.is_none());
        // Only added, or only reordered: once, before the resources.
        assert_eq!(
            vault_puts(std::slice::from_ref(&a), &["a", "b"]),
            (Some(json!(["a", "b"])), None)
        );
        assert_eq!(
            vault_puts(&[a.clone(), b.clone()], &["b", "a"]),
            (Some(json!(["b", "a"])), None)
        );
        // Only dropped: once, after the resources, which may remove or move
        // what refers to the vault.
        assert_eq!(
            vault_puts(&[a.clone(), b.clone()], &["a"]),
            (None, Some(json!(["a"])))
        );
        assert_eq!(
            vault_puts(std::slice::from_ref(&a), &[]),
            (None, Some(json!([])))
        );
        // Dropped while another is added, as a reference moves from one to
        // the other: the new one is attached first and the old one kept
        // until the reference has moved.
        assert_eq!(
            vault_puts(std::slice::from_ref(&a), &["b"]),
            (Some(json!(["b", "id-a"])), Some(json!(["b"])))
        );
        // Dropped while the rest is reordered: the order the resources are
        // looked up in comes first.
        assert_eq!(
            vault_puts(&[a.clone(), b.clone(), c.clone()], &["c", "b"]),
            (Some(json!(["c", "b", "id-a"])), Some(json!(["c", "b"])))
        );
        // Without room for the vaults that go, the list is put once.
        let full: Vec<String> = (0..7).map(|index| format!("v{index}")).collect();
        let full: Vec<&str> = full.iter().map(String::as_str).collect();
        assert_eq!(
            vault_puts(std::slice::from_ref(&a), &full),
            (Some(json!(full)), None)
        );
        // With room for only some of them, those stay until after.
        let six = &full[..6];
        assert_eq!(
            vault_puts(&[a, b], six),
            (Some(json!([six, &["id-a"][..]].concat())), Some(json!(six)))
        );
    }

    #[test]
    fn chosen_vaults_are_staged_with_the_room_the_required_ones_leave() {
        let (a, b) = (listed("a", "id-a"), listed("b", "id-b"));
        let choices = |live: &[ListedVault], wanted: &[&str], capacity: usize| {
            let wanted: Vec<String> = wanted.iter().map(|name| (*name).to_owned()).collect();
            let steps = staged_vault_list_steps(
                "universe research",
                "research",
                live,
                &wanted,
                capacity,
                |vaults| {
                    Work::Platform(
                        super::super::platform::PlatformWork::PutUniverseVaultChoices { vaults },
                    )
                },
            );
            let vaults = |step: Option<Step>| {
                step.and_then(|step| match step.work {
                    Some(Work::Platform(
                        super::super::platform::PlatformWork::PutUniverseVaultChoices { vaults },
                    )) => Some(json!(vaults)),
                    _ => None,
                })
            };
            (vaults(steps.before), vaults(steps.after))
        };
        // A choice that replaces another keeps the old one until the
        // resources have moved away from it.
        assert_eq!(
            choices(std::slice::from_ref(&a), &["b"], 7),
            (Some(json!(["b", "id-a"])), Some(json!(["b"])))
        );
        // Six required vaults leave room for one choice: the old one goes at
        // once.
        assert_eq!(
            choices(std::slice::from_ref(&a), &["b"], 1),
            (Some(json!(["b"])), None)
        );
        // Only dropped: after the resources.
        assert_eq!(
            choices(&[a.clone(), b.clone()], &["a"], 7),
            (None, Some(json!(["a"])))
        );
        // A new universe that chooses nothing has nothing to put.
        let unchanged =
            staged_vault_list_steps("universe research", "research", &[], &[], 7, |vaults| {
                Work::PutUniverseVaults { vaults }
            });
        assert_eq!(
            unchanged.before.map(|step| step.action),
            Some(Action::Unchanged)
        );
        assert!(unchanged.after.is_none());
    }

    #[test]
    fn a_warning_is_no_change_and_becomes_a_conflict_when_strict() {
        let skipped = Step::new(
            "universe research",
            "universeVaults",
            "research",
            Action::Skipped,
        )
        .with_message("tracker is not offered to research; left out of `vaults`");
        assert!(!skipped.action.changes());
        assert_eq!(
            skipped.line(),
            "  skipped     universeVaults/research: tracker is not offered to research; left out of `vaults`"
        );
        assert_eq!(serde_json::to_value(&skipped).unwrap()["action"], "skipped");
        let mut plan = DocumentPlan {
            subject: "universe research".to_owned(),
            steps: vec![skipped],
            target: target(false),
            resources: Vec::new(),
        };
        assert!(!plan.has_changes() && !plan.has_conflicts());
        plan.treat_warnings_as_conflicts();
        assert!(plan.has_conflicts());
        assert_eq!(
            plan.steps[0].message.as_deref(),
            Some("tracker is not offered to research; left out of `vaults`")
        );
    }

    #[test]
    fn a_vault_document_declares_its_rules_for_the_run() {
        let document = vault_document(json!({
            "schemaVersion": 1, "kind": "vault", "handle": "research-shared",
            "appliesTo": [{ "scope": "organization", "organization": "research", "mode": "offered" }],
        }));
        let declared = declared_vault(&document);
        let rules = declared.rules.expect("the rules are declared");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].organization.as_deref(), Some("research"));
        // Left out, the vault's rules are not the document's.
        let kept = vault_document(json!({ "schemaVersion": 1, "kind": "vault", "handle": "kept" }));
        assert!(declared_vault(&kept).rules.is_none());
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
