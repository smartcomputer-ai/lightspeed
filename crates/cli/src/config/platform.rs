//! The Platform's part of configuration documents: `kind: organization`
//! documents, and a universe document's `organization` and `access`. The
//! runtime has no organizations or people, so these need a Platform
//! connection.
//!
//! Like the rest of `apply`, nothing is deleted: a service user or grant a
//! document leaves out is kept. Organizations and service users are found by
//! handle and name, which are the same in every deployment, and resolved again
//! when a step runs, so one run can create an organization and the universes
//! and grants that need it.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use super::document::{
    FederatedCredential, OrganizationDocument, ServiceUserEntry, ServiceUserGrant, UniverseAccess,
    VaultRuleEntry, VaultRuleMode, VaultRuleScope,
};
use super::plan::{Action, Step, Work};
use super::resources::Target;
use crate::connection::{DeploymentAction, ResolvedConnection};

/// What the documents of one run declare, so a universe document may name an
/// organization, service user or shared vault another document of the run
/// creates, and a credential in such a vault.
#[derive(Debug, Default)]
pub(crate) struct Declared {
    pub organizations: BTreeSet<String>,
    pub personal: PersonalOrganizations,
    /// Service user names, by organization handle.
    pub service_users: BTreeMap<String, BTreeSet<String>>,
    /// The entries of each vault document, by vault handle.
    pub vaults: BTreeMap<String, DeclaredVault>,
    /// The template documents of the run, by handle, with their rules when
    /// the document manages them.
    pub templates: BTreeMap<String, Option<Vec<super::document::TemplateRuleEntry>>>,
    /// The environment provider documents of the run, by provider id, with
    /// their rules when the document manages them.
    pub environment_providers: BTreeMap<String, Option<Vec<super::document::ProviderRuleEntry>>>,
}

/// The entries a vault document declares, by id, in normal form. An entry
/// the document gets wrong is left out here; planning that document reports
/// it.
#[derive(Clone, Debug, Default)]
pub(crate) struct DeclaredVault {
    pub credentials: BTreeMap<String, Value>,
    pub providers: BTreeMap<String, Value>,
    /// The vault's rules, when the document manages them.
    pub rules: Option<Vec<VaultRuleEntry>>,
}

impl DeclaredVault {
    pub(crate) fn section(&self, section: &str) -> Option<&BTreeMap<String, Value>> {
        match section {
            "credentials" => Some(&self.credentials),
            "providers" => Some(&self.providers),
            _ => None,
        }
    }
}

impl Declared {
    /// Resolve an organization in a distribution rule using the same ID
    /// as a universe document, including a personal declaration's alias.
    pub(super) fn rule_organization<'a>(
        &'a self,
        name: &str,
        known: &'a BTreeMap<String, String>,
    ) -> Option<&'a String> {
        match self.personal.get(name) {
            Some(org) => org.id.as_ref(),
            None => known.get(name),
        }
    }

    /// Declared rules are also evaluated locally, against the canonical
    /// handle and ID returned by the Platform for an existing organization.
    fn resolve_personal_rules(&mut self, alias: &str, id: &str) {
        let resolve = |reference: &mut Option<String>| {
            if reference.as_deref() == Some(alias) {
                *reference = Some(id.to_owned());
            }
        };
        for rule in self
            .vaults
            .values_mut()
            .flat_map(|v| v.rules.iter_mut().flatten())
        {
            resolve(&mut rule.organization);
        }
        for rule in self.templates.values_mut().flatten().flatten() {
            resolve(&mut rule.organization);
        }
    }

    pub(crate) fn of(documents: &[super::document::LoadedDocument]) -> Self {
        let mut declared = Self::default();
        for loaded in documents {
            if let super::document::Document::Vault(vault) = &loaded.document {
                declared
                    .vaults
                    .insert(vault.handle.clone(), super::plan::declared_vault(vault));
            }
            if let super::document::Document::Template(template) = &loaded.document {
                declared
                    .templates
                    .insert(template.handle.clone(), template.applies_to.clone());
            }
            if let super::document::Document::EnvironmentProvider(provider) = &loaded.document {
                declared
                    .environment_providers
                    .insert(provider.provider_id.clone(), provider.applies_to.clone());
            }
            if let super::document::Document::Organization(organization) = &loaded.document {
                declared.organizations.insert(organization.handle.clone());
                declared.service_users.insert(
                    organization.handle.clone(),
                    organization
                        .service_users
                        .iter()
                        .flatten()
                        .map(|service_user| service_user.name.clone())
                        .collect(),
                );
            }
        }
        declared
    }
}

/// A Platform write, carried out when `apply` reaches its step.
#[derive(Clone, Debug)]
pub(crate) enum PlatformWork {
    EnsurePersonal {
        handle: String,
        personal: Value,
    },
    PutOrganizationApp {
        organization: String,
        params: Value,
    },
    CreateOrganization {
        params: Value,
    },
    UpdateOrganization {
        handle: String,
        changes: Value,
    },
    CreateServiceUser {
        handle: String,
        name: String,
        role: String,
        enabled: Option<bool>,
    },
    UpdateServiceUser {
        handle: String,
        name: String,
        changes: Value,
    },
    PutAccessPolicy {
        policy: Value,
    },
    GrantServiceUser {
        name: String,
        role: String,
    },
    /// `credential` holds the key's name, secret, expiry and restrictions.
    PutServiceUserCredential {
        operation: &'static str,
        handle: String,
        service_user: String,
        credential: Value,
    },
    /// Replace every rule of the vault with this handle. Organizations are
    /// named as the document names them, so one the run creates resolves.
    PutVaultRules {
        handle: String,
        rules: Value,
    },
    /// Replace the offered vaults the universe chose, by handle or UUID.
    PutUniverseVaultChoices {
        vaults: Vec<String>,
    },
    /// Create or replace a template: its content, its rules, or both.
    /// Organizations are named as the document names them. The snapshots
    /// the content's workspaces name go up to the template store first.
    PutTemplate {
        handle: String,
        content: Option<Value>,
        rules: Option<Value>,
        snapshots: Vec<super::workspaces::WorkspaceSnapshot>,
    },
    /// Replace the offered templates the universe links.
    PutUniverseTemplates {
        templates: Value,
    },
    /// Replace every rule of the environment provider with this id.
    /// Organizations are named as the document names them.
    PutEnvironmentProviderRules {
        provider_id: String,
        rules: Value,
    },
    /// Replace the offered environment providers the universe chose.
    PutUniverseEnvironmentProviders {
        provider_ids: Vec<String>,
    },
}

pub(crate) fn require_platform(base: &ResolvedConnection, what: &str) -> Result<()> {
    anyhow::ensure!(
        base.is_platform(),
        "{what} is Platform configuration; connect through Platform to apply it"
    );
    Ok(())
}

pub(crate) async fn call(target: &Target, operation: &str, params: Value) -> Result<Value> {
    target
        .api
        .call_platform(operation, params)
        .await
        .map_err(|error| anyhow::anyhow!("{operation}: {error}"))
}

/// The organization with this handle, as the caller sees it.
pub(crate) async fn organization(target: &Target, handle: &str) -> Result<Option<Value>> {
    let listed = call(target, "platform/organizations/list", json!({})).await?;
    Ok(listed["organizations"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|organization| organization["handle"] == handle)
        .cloned())
}

pub(crate) async fn organization_id(target: &Target, handle: &str) -> Result<String> {
    organization(target, handle)
        .await?
        .and_then(|organization| organization["id"].as_str().map(str::to_owned))
        .with_context(|| {
            format!("organization {handle} does not exist or is not visible to this connection")
        })
}

async fn service_users(target: &Target, organization_id: &str) -> Result<Vec<Value>> {
    let listed = call(
        target,
        "platform/organizations/service-users/list",
        json!({ "organizationId": organization_id }),
    )
    .await?;
    Ok(listed["serviceUsers"]
        .as_array()
        .cloned()
        .unwrap_or_default())
}

fn federated_credentials(user: &Value) -> Result<Vec<FederatedCredential>> {
    let mut declarations: Vec<FederatedCredential> = user
        .get("federatedCredentials")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();
    for binding in &mut declarations {
        if binding.restrictions.as_ref() == Some(&json!({})) {
            binding.restrictions = None;
        }
    }
    Ok(declarations)
}

/// A policy with its empty parts left out, so that `{}` and
/// `{ members: [] }` compare equal.
fn normalized_policy(policy: &Value) -> Value {
    let mut parts = Map::new();
    for (key, value) in policy.as_object().into_iter().flatten() {
        if value.as_array().is_some_and(|items| !items.is_empty()) {
            parts.insert(key.clone(), value.clone());
        }
    }
    Value::Object(parts)
}

pub(super) fn platform_admin(base: &ResolvedConnection) -> bool {
    base.principal
        .as_ref()
        .is_some_and(|principal| principal.platform_admin)
}

/// Why `what` is refused to a connection without `action`. A deployment
/// workload is told the permission it lacks, which only the Platform's
/// federation file gives; anyone else that a Platform Admin manages it.
pub(super) fn lacks(base: &ResolvedConnection, action: DeploymentAction, what: &str) -> String {
    if base.is_deployment_workload() {
        format!(
            "{what} needs the {action} deployment permission, which this deployment workload does not hold; give it {action} in the Platform's federation file, or leave this document out"
        )
    } else {
        format!("{what} is managed by a Platform Admin; have an administrator apply this document")
    }
}

/// What a deployment workload is told of an organization or universe
/// document: it has no organization or universe access, so its run applies
/// only vault and template documents.
pub(super) const WORKLOAD_HAS_NO_ORGANIZATION: &str = "a deployment workload has no organization or universe access and applies only vault and template documents; apply this document with a credential of the organization, or leave it out";

pub(super) const WORKLOAD_NO_SHARED_ORGANIZATION: &str = "a deployment workload cannot configure shared organizations; declare a personal owner or leave this document out";

/// The document's handle is local to the run when the person's organization
/// already has another handle. Carry the ID from preview or creation through
/// to every dependent write, even if first sign-in races the apply.
pub(super) type PersonalOrganizations = BTreeMap<String, UniverseOrganization>;

// Different kinds of reference (such as user ID and email) can identify
// the same person. Check again at creation when preview had no ID yet.
fn check_personal_id(organizations: &PersonalOrganizations, handle: &str, id: &str) -> Result<()> {
    if let Some((other, _)) = organizations
        .iter()
        .find(|(_, org)| org.id.as_deref() == Some(id))
    {
        bail!("the same personal organization is declared as both {other} and {handle}");
    }
    Ok(())
}

const ENSURE_PERSONAL: &str = "platform/organizations/ensure-personal";

async fn plan_personal(
    base: &ResolvedConnection,
    target: &Target,
    subject: &str,
    handle: &str,
    personal: &super::document::PersonalOwner,
    declared: &mut Declared,
) -> Result<Step> {
    let conflict = |message: String| {
        Step::new(subject, "organization", handle, Action::Conflict).with_message(message)
    };
    if !base.holds(DeploymentAction::PersonalUniverses) {
        return Ok(conflict(lacks(
            base,
            DeploymentAction::PersonalUniverses,
            "a personal organization",
        )));
    }
    let preview = match target
        .api
        .call_platform(
            ENSURE_PERSONAL,
            json!({ "handle": handle, "personal": personal, "dryRun": true }),
        )
        .await
    {
        Ok(preview) => preview,
        Err(error)
            if matches!(
                error.kind,
                api::AgentApiErrorKind::Conflict
                    | api::AgentApiErrorKind::Rejected
                    | api::AgentApiErrorKind::InvalidRequest
                    | api::AgentApiErrorKind::NotFound
                    | api::AgentApiErrorKind::Forbidden
            ) =>
        {
            return Ok(conflict(error.message));
        }
        Err(error) => bail!("{ENSURE_PERSONAL}: {error}"),
    };
    let actual = preview["handle"]
        .as_str()
        .context("missing personal organization handle")?;
    let id = preview["organizationId"].as_str().map(str::to_owned);
    let action = match (preview["created"].as_bool(), &id) {
        (Some(true), None) if preview.get("organizationId") == Some(&Value::Null) => Action::Create,
        (Some(false), Some(_)) => Action::Unchanged,
        _ => bail!("invalid personal organization preview"),
    };
    let mut step = Step::new(subject, "organization", handle, action);
    if action == Action::Create {
        step.work = Some(Work::Platform(PlatformWork::EnsurePersonal {
            handle: handle.to_owned(),
            personal: serde_json::to_value(personal)?,
        }));
    }
    if let Some(id) = &id {
        check_personal_id(&declared.personal, handle, id)?;
        if actual != handle {
            declared.resolve_personal_rules(handle, id);
        }
    }
    declared.personal.insert(
        handle.to_owned(),
        UniverseOrganization {
            id,
            handle: Some(actual.to_owned()),
            personal: true,
        },
    );
    Ok(step)
}

/// The steps of an organization document.
pub(crate) async fn plan_organization(
    base: &ResolvedConnection,
    target: &Target,
    subject: &str,
    document: &OrganizationDocument,
    directory: &std::path::Path,
    declared: &mut Declared,
) -> Result<Vec<Step>> {
    require_platform(base, subject)?;
    if let Some(personal) = &document.personal {
        return Ok(vec![
            plan_personal(base, target, subject, &document.handle, personal, declared).await?,
        ]);
    }
    // Every key's secret is read before anything is, so a missing one fails
    // the document at once.
    let mut credentials: BTreeMap<(String, String), Value> = BTreeMap::new();
    let mut missing = Vec::new();
    for service_user in document.service_users.iter().flatten() {
        for key in service_user.keys.iter().flatten() {
            match key.secret_from.resolve(directory) {
                Ok(secret) => {
                    let mut credential = json!({ "name": key.name, "secret": secret });
                    if let Some(expires_at) = &key.expires_at {
                        credential["expiresAt"] = expires_at.clone();
                    }
                    if let Some(restrictions) = &key.restrictions {
                        credential["restrictions"] = restrictions.clone();
                    }
                    credentials.insert((service_user.name.clone(), key.name.clone()), credential);
                }
                Err(error) => missing.push(format!(
                    "serviceUsers/{}/keys/{}: {error:#}",
                    service_user.name, key.name
                )),
            }
        }
    }
    if !missing.is_empty() {
        bail!(
            "{subject}: secrets are missing, nothing was read or written:\n  {}",
            missing.join("\n  ")
        );
    }
    let handle = document.handle.as_str();
    let mut steps = Vec::new();
    let live = organization(target, handle).await?;

    let wanted = |live: Option<&Value>| {
        let mut changes = Map::new();
        let mut differs = |field: &str, value: Value, current: Option<&Value>| {
            if current != Some(&value) {
                changes.insert(field.to_owned(), value);
            }
        };
        if let Some(name) = &document.display_name {
            differs("name", json!(name), live.map(|live| &live["name"]));
        }
        if let Some(role) = &document.base_universe_role {
            differs(
                "baseUniverseRole",
                role.clone(),
                live.map(|live| &live["baseUniverseRole"]),
            );
        }
        if let Some(value) = document.default_protected {
            differs(
                "defaultProtected",
                json!(value),
                live.map(|live| &live["defaultProtected"]),
            );
        }
        if let Some(value) = document.require_protected {
            differs(
                "requireProtected",
                json!(value),
                live.map(|live| &live["requireProtected"]),
            );
        }
        if let Some(quota) = &document.universe_quota {
            // The view holds the limit in effect and whether it is the
            // organization's own; `null` asks for the deployment's.
            let matches = live.is_some_and(|live| {
                if quota.is_null() {
                    live["universeQuotaSource"] == "deployment"
                } else {
                    live["universeQuotaSource"] == "organization" && &live["universeQuota"] == quota
                }
            });
            if !matches {
                changes.insert("universeQuota".to_owned(), quota.clone());
            }
        }
        changes
    };

    match &live {
        None => {
            let Some(name) = &document.display_name else {
                steps.push(
                    Step::new(subject, "organization", handle, Action::Conflict)
                        .with_message("a new organization needs a displayName"),
                );
                return Ok(steps);
            };
            let mut params = wanted(None);
            params.insert("name".to_owned(), json!(name));
            params.insert("handle".to_owned(), json!(handle));
            let mut step = Step::new(subject, "organization", handle, Action::Create);
            if params.contains_key("universeQuota") && !platform_admin(base) {
                step.action = Action::Conflict;
                step.message = Some(
                    "only a Platform Admin sets a universe limit; leave universeQuota out"
                        .to_owned(),
                );
            } else {
                step.work = Some(Work::Platform(PlatformWork::CreateOrganization {
                    params: Value::Object(params),
                }));
            }
            steps.push(step);
            if let Some(policy) = &document.membership_policy {
                let mut step = Step::new(subject, "membershipPolicy", handle, Action::Create);
                step.work = Some(Work::Platform(PlatformWork::UpdateOrganization {
                    handle: handle.to_owned(),
                    changes: json!({ "membershipPolicy": policy }),
                }));
                steps.push(step);
            }
        }
        Some(live) => {
            if live["personal"] == true {
                steps.push(
                    Step::new(subject, "organization", handle, Action::Conflict).with_message(
                        "personal organizations require a personal owner declaration",
                    ),
                );
                return Ok(steps);
            }
            let changes = wanted(Some(live));
            let mut step = Step::new(
                subject,
                "organization",
                handle,
                if changes.is_empty() {
                    Action::Unchanged
                } else {
                    Action::Update
                },
            );
            step.fields = changes.keys().cloned().collect();
            if changes.contains_key("universeQuota") && !platform_admin(base) {
                step.action = Action::Conflict;
                step.message = Some("only a Platform Admin changes the universe limit".to_owned());
            } else if !changes.is_empty() {
                step.work = Some(Work::Platform(PlatformWork::UpdateOrganization {
                    handle: handle.to_owned(),
                    changes: Value::Object(changes),
                }));
            }
            steps.push(step);
            if let Some(policy) = &document.membership_policy {
                // Only those who manage the policy are shown it.
                let current = live.get("membershipPolicy");
                let mut step = Step::new(subject, "membershipPolicy", handle, Action::Unchanged);
                match current {
                    None => {
                        step.action = Action::Conflict;
                        step.message = Some(
                            "changing the membership policy needs an Organization Admin".to_owned(),
                        );
                    }
                    Some(current) if normalized_policy(current) != normalized_policy(policy) => {
                        step.action = Action::Update;
                        step.work = Some(Work::Platform(PlatformWork::UpdateOrganization {
                            handle: handle.to_owned(),
                            changes: json!({ "membershipPolicy": policy }),
                        }));
                    }
                    Some(_) => {}
                }
                steps.push(step);
            }
        }
    }

    if let Some(entries) = &document.service_users {
        let existing = match live.as_ref().and_then(|live| live["id"].as_str()) {
            Some(id) => service_users(target, id).await?,
            None => Vec::new(),
        };
        for entry in entries {
            let current = existing
                .iter()
                .find(|candidate| candidate["name"] == entry.name.as_str());
            let step = match current {
                None => {
                    let mut step = Step::new(subject, "serviceUsers", &entry.name, Action::Create);
                    step.work = Some(Work::Platform(PlatformWork::CreateServiceUser {
                        handle: handle.to_owned(),
                        name: entry.name.clone(),
                        role: entry.role.clone(),
                        enabled: entry.enabled,
                    }));
                    step
                }
                Some(current) => {
                    let mut changes = Map::new();
                    if current["role"] != entry.role.as_str() {
                        changes.insert("role".to_owned(), json!(entry.role));
                    }
                    if let Some(enabled) = entry.enabled
                        && current["enabled"] != enabled
                    {
                        changes.insert("enabled".to_owned(), json!(enabled));
                    }
                    let mut step = Step::new(
                        subject,
                        "serviceUsers",
                        &entry.name,
                        if changes.is_empty() {
                            Action::Unchanged
                        } else {
                            Action::Update
                        },
                    );
                    step.fields = changes.keys().cloned().collect();
                    if !changes.is_empty() {
                        step.work = Some(Work::Platform(PlatformWork::UpdateServiceUser {
                            handle: handle.to_owned(),
                            name: entry.name.clone(),
                            changes: Value::Object(changes),
                        }));
                    }
                    step
                }
            };
            steps.push(step);
            let organization_id = live.as_ref().and_then(|live| live["id"].as_str());
            if let Some(wanted) = &entry.federated_credentials {
                let bindings = current
                    .map(federated_credentials)
                    .transpose()?
                    .unwrap_or_default();
                for binding in wanted {
                    let prior = bindings
                        .iter()
                        .find(|b| b.issuer == binding.issuer && b.subject == binding.subject);
                    let mut canonical = binding.clone();
                    if canonical.restrictions.as_ref() == Some(&json!({})) {
                        canonical.restrictions = None;
                    }
                    let action = match prior {
                        None => Action::Create,
                        Some(b) if b == &canonical => Action::Unchanged,
                        _ => Action::Update,
                    };
                    let mut step = Step::new(
                        subject,
                        "federatedCredentials",
                        format!("{}/{}/{}", entry.name, binding.issuer, binding.subject),
                        action,
                    );
                    if action != Action::Unchanged {
                        step.work = Some(Work::Platform(PlatformWork::PutServiceUserCredential {
                            operation: "platform/service-users/federated-credentials/put",
                            handle: handle.into(),
                            service_user: entry.name.clone(),
                            credential: serde_json::to_value(binding)?,
                        }));
                    }
                    steps.push(step);
                }
            }
            for key in entry.keys.iter().flatten() {
                let credential = credentials[&(entry.name.clone(), key.name.clone())].clone();
                let id = format!("{}/{}", entry.name, key.name);
                // The server compares the secret, so a dry run says whether it would change.
                let outcome = match (
                    organization_id,
                    current.and_then(|current| current["id"].as_str()),
                ) {
                    (Some(organization_id), Some(service_user_id)) => {
                        let mut params = credential.clone();
                        params["organizationId"] = json!(organization_id);
                        params["serviceUserId"] = json!(service_user_id);
                        params["dryRun"] = json!(true);
                        match target
                            .api
                            .call_platform("platform/service-users/credentials/put", params)
                            .await
                        {
                            Ok(outcome) => Some(outcome),
                            // Report it before anything is written, with the way out.
                            Err(error) if error.kind == api::AgentApiErrorKind::Forbidden => {
                                steps.push(Step::new(subject, "keys", id, Action::Conflict).with_message(format!(
                                    "this connection may not declare keys ({error}); apply from `lightspeed connect login`, or with a key created with `--allow-service-user-keys` by an Organization Admin"
                                )));
                                continue;
                            }
                            Err(error) => bail!("platform/service-users/credentials/put: {error}"),
                        }
                    }
                    _ => None,
                };
                let mut step = match &outcome {
                    None => Step::new(subject, "keys", id, Action::Create),
                    Some(outcome) if outcome["created"] == true => {
                        Step::new(subject, "keys", id, Action::Create)
                    }
                    Some(outcome) => {
                        let fields: Vec<String> = outcome["updated"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|field| field.as_str().map(str::to_owned))
                            .collect();
                        let replaced = outcome["secretReplaced"] == true;
                        let mut step = Step::new(
                            subject,
                            "keys",
                            id,
                            if replaced || !fields.is_empty() {
                                Action::Update
                            } else {
                                Action::Unchanged
                            },
                        );
                        step.fields = fields;
                        step.secret_replaced = replaced;
                        step
                    }
                };
                if step.action != Action::Unchanged {
                    step.work = Some(Work::Platform(PlatformWork::PutServiceUserCredential {
                        operation: "platform/service-users/credentials/put",
                        handle: handle.to_owned(),
                        service_user: entry.name.clone(),
                        credential,
                    }));
                }
                steps.push(step);
            }
        }
    }
    for app in document.apps.iter().flatten() {
        let mut params = serde_json::to_value(app)?;
        params
            .as_object_mut()
            .expect("app entry")
            .remove("secretFrom");
        params["clientSecret"] = json!(app.secret_from.resolve(directory)?);
        let mut step = Step::new(subject, "apps", &app.handle, Action::Create);
        if let Some(id) = live.as_ref().and_then(|org| org["id"].as_str()) {
            let mut preview = params.clone();
            preview["organizationId"] = json!(id);
            preview["dryRun"] = json!(true);
            let outcome = call(target, "platform/organizations/apps/put", preview).await?;
            step.action = match outcome["action"].as_str() {
                Some("unchanged") => Action::Unchanged,
                Some("update") => Action::Update,
                Some("create") => Action::Create,
                _ => bail!("invalid app provisioning response"),
            };
            step.fields = serde_json::from_value(outcome["updated"].clone())
                .context("invalid updated fields in app provisioning response")?;
            step.secret_replaced = outcome["secretReplaced"] == true;
        }
        if step.action != Action::Unchanged {
            step.work = Some(Work::Platform(PlatformWork::PutOrganizationApp {
                organization: handle.into(),
                params,
            }));
        }
        steps.push(step);
    }
    Ok(steps)
}

/// Where a universe document's universe is, or will be created.
#[derive(Clone, Debug)]
pub(crate) enum Home {
    /// The user's organization, resolved by a personal declaration.
    Personal(UniverseOrganization),
    /// The universe exists, in this organization.
    Existing(String),
    /// It will be created in the organization with this handle, which exists
    /// or another document of the run creates.
    Handle(String),
    /// It will be created in the selected organization, by ID.
    Selected(String),
}

/// Check a universe document's `organization` against where its universe
/// is. A universe never moves between organizations.
pub(crate) async fn check_home(
    target: &Target,
    subject: &str,
    handle: Option<&str>,
    declared: &Declared,
) -> Result<(Option<Home>, Option<Step>)> {
    let personal = handle.and_then(|handle| declared.personal.get(handle));
    if let Some(universe) = target.universe_id.as_deref() {
        let read = call(
            target,
            "platform/universes/read",
            json!({ "universe": universe }),
        )
        .await?;
        let organization_id = read["universe"]["organizationId"]
            .as_str()
            .context("server did not return the universe's organization")?
            .to_owned();
        if let Some(handle) = handle {
            let matches = if let Some(personal) = personal {
                personal.id.as_ref() == Some(&organization_id)
            } else {
                organization(target, handle)
                    .await?
                    .is_some_and(|org| org["id"] == organization_id)
            };
            if !matches {
                let step = Step::new(subject, "universe", handle, Action::Conflict).with_message(format!(
                    "the universe is in another organization than {handle}; universes do not move between organizations"
                ));
                return Ok((Some(Home::Existing(organization_id)), Some(step)));
            }
        }
        let home = match personal {
            Some(org) => Home::Personal(org.clone()),
            None => Home::Existing(organization_id),
        };
        return Ok((Some(home), None));
    }
    if let Some(personal) = personal {
        return Ok((Some(Home::Personal(personal.clone())), None));
    }
    match handle {
        Some(handle) => {
            if organization(target, handle).await?.is_none()
                && !declared.organizations.contains(handle)
            {
                bail!(
                    "{subject}: organization {handle} does not exist and no document of this run declares it"
                );
            }
            Ok((Some(Home::Handle(handle.to_owned())), None))
        }
        None => Ok((
            target
                .api
                .connection()
                .selected_organization()
                .map(|id| Home::Selected(id.to_owned())),
            None,
        )),
    }
}

/// The steps of a universe document's `access`.
pub(crate) async fn plan_access(
    target: &Target,
    subject: &str,
    universe_handle: &str,
    access: &UniverseAccess,
    home: Option<&Home>,
    declared: &Declared,
) -> Result<Vec<Step>> {
    let mut steps = Vec::new();
    let exists = target.universe_id.is_some();
    if access.members.is_some() || access.directory_group_mappings.is_some() {
        let current = match target.universe_id.as_deref() {
            Some(universe) => call(
                target,
                "platform/universes/access-policy/read",
                json!({ "universe": universe }),
            )
            .await?["policy"]
                .clone(),
            None => json!({}),
        };
        let mut policy = current.as_object().cloned().unwrap_or_default();
        if let Some(members) = &access.members {
            policy.insert("members".to_owned(), json!(members));
        }
        if let Some(mappings) = &access.directory_group_mappings {
            policy.insert("directoryGroupMappings".to_owned(), json!(mappings));
        }
        let policy = normalized_policy(&Value::Object(policy));
        let changed = normalized_policy(&current) != policy;
        let mut step = Step::new(
            subject,
            "access",
            "policy",
            match (exists, changed) {
                (_, false) => Action::Unchanged,
                (false, true) => Action::Create,
                (true, true) => Action::Update,
            },
        );
        if changed {
            step.work = Some(Work::Platform(PlatformWork::PutAccessPolicy { policy }));
        }
        steps.push(step);
    }
    let Some(grants) = &access.service_users else {
        return Ok(steps);
    };
    // The service users of the universe's organization, if it exists yet.
    let (organization_id, organization_handle) = match home {
        Some(Home::Personal(org)) => (org.id.clone(), org.handle.clone()),
        Some(Home::Existing(id)) | Some(Home::Selected(id)) => (Some(id.clone()), None),
        Some(Home::Handle(handle)) => (
            organization(target, handle)
                .await?
                .and_then(|organization| organization["id"].as_str().map(str::to_owned)),
            Some(handle.clone()),
        ),
        None => (None, None),
    };
    let existing = match &organization_id {
        Some(id) => service_users(target, id).await?,
        None => Vec::new(),
    };
    let live_grants = match target.universe_id.as_deref() {
        Some(universe) => call(
            target,
            "platform/universes/grants/list",
            json!({ "universe": universe }),
        )
        .await?["grants"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
        None => Vec::new(),
    };
    for grant in grants {
        let id = format!("serviceUsers/{}", grant.name);
        let service_user = existing
            .iter()
            .find(|candidate| candidate["name"] == grant.name.as_str());
        let declared_here = organization_handle
            .as_ref()
            .and_then(|handle| declared.service_users.get(handle))
            .is_some_and(|names| names.contains(&grant.name));
        let current_role = service_user.and_then(|service_user| {
            live_grants
                .iter()
                .find(|live| {
                    live["principal"]["kind"] == "serviceUser"
                        && live["principal"]["id"] == service_user["id"]
                })
                .map(|live| live["role"].clone())
        });
        let mut step = match (service_user, current_role) {
            (None, _) if !declared_here => Step::new(subject, "access", id, Action::Conflict).with_message(format!(
                "no service user named {} in the organization of {universe_handle}; declare it in the organization's document",
                grant.name
            )),
            (Some(_), Some(role)) if role == grant.role.as_str() => Step::new(subject, "access", id, Action::Unchanged),
            (Some(_), Some(_)) => {
                let mut step = Step::new(subject, "access", id, Action::Update);
                step.fields = vec!["role".to_owned()];
                step
            }
            _ => Step::new(subject, "access", id, Action::Create),
        };
        if matches!(step.action, Action::Create | Action::Update) {
            step.work = Some(Work::Platform(PlatformWork::GrantServiceUser {
                name: grant.name.clone(),
                role: grant.role.clone(),
            }));
        }
        steps.push(step);
    }
    Ok(steps)
}

/// The organization a universe is in, or will be created in, as far as it
/// is known. One that a document of the run creates has no id yet.
#[derive(Clone, Debug, Default)]
pub(crate) struct UniverseOrganization {
    pub id: Option<String>,
    pub handle: Option<String>,
    pub personal: bool,
}

impl UniverseOrganization {
    /// The vault's mode for a universe of this organization under `rules`:
    /// required when a rule that reaches it requires the vault, otherwise
    /// offered when one offers it, and `None` when none reaches it.
    pub(crate) fn mode_of(&self, rules: &[VaultRuleEntry]) -> Option<VaultRuleMode> {
        rules
            .iter()
            .filter(|rule| {
                rule.reaches(
                    self.id.as_deref().unwrap_or_default(),
                    self.handle.as_deref(),
                    self.personal,
                )
            })
            .map(|rule| rule.mode)
            .min_by_key(|mode| *mode != VaultRuleMode::Required)
    }

    /// Where a vault that `rules` require goes among the universe's
    /// required vaults: by the most specific rule that requires it
    /// (organization, then personal organizations, then deployment), then
    /// by that rule's position. `None` when no rule requires it here.
    pub(crate) fn required_place(&self, rules: &[VaultRuleEntry]) -> Option<(u8, u32)> {
        rules
            .iter()
            .filter(|rule| {
                rule.mode == VaultRuleMode::Required
                    && rule.reaches(
                        self.id.as_deref().unwrap_or_default(),
                        self.handle.as_deref(),
                        self.personal,
                    )
            })
            .map(|rule| {
                let scope = match rule.scope {
                    VaultRuleScope::Organization => 0,
                    VaultRuleScope::PersonalOrganizations => 1,
                    VaultRuleScope::Deployment => 2,
                };
                (scope, rule.position.unwrap_or(0))
            })
            .min()
    }
}

/// The organization of a universe document's universe, from where it is.
pub(crate) async fn universe_organization(
    target: &Target,
    home: Option<&Home>,
) -> Result<Option<UniverseOrganization>> {
    let Some(home) = home else {
        return Ok(None);
    };
    let (named, reference) = match home {
        Home::Personal(org) => return Ok(Some(org.clone())),
        Home::Existing(id) | Home::Selected(id) => (None, id),
        Home::Handle(handle) => (Some(handle.clone()), handle),
    };
    let listed = call(target, "platform/organizations/list", json!({})).await?;
    let organizations = listed["organizations"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let found = organizations.iter().find(|organization| {
        organization["id"] == reference.as_str() || organization["handle"] == reference.as_str()
    });
    Ok(Some(match found {
        Some(organization) => UniverseOrganization {
            id: organization["id"].as_str().map(str::to_owned),
            handle: organization["handle"].as_str().map(str::to_owned),
            personal: organization["personal"] == true,
        },
        // Not visible to this connection, or created by the run.
        None => UniverseOrganization {
            id: named.is_none().then(|| reference.clone()),
            handle: named,
            personal: false,
        },
    }))
}

/// The shared vaults offered or required to a universe, with whether each
/// is chosen and attached, as `platform/universes/vaults/read` returns them.
pub(crate) async fn universe_vault_entries(target: &Target, universe: &str) -> Result<Vec<Value>> {
    let read = call(
        target,
        "platform/universes/vaults/read",
        json!({ "universe": universe }),
    )
    .await?;
    Ok(read["vaults"].as_array().cloned().unwrap_or_default())
}

/// The offered vaults a universe chose, by handle, in lookup order.
pub(crate) fn chosen_vaults(entries: &[Value]) -> Vec<String> {
    let mut chosen: Vec<(i64, String)> = entries
        .iter()
        .filter(|entry| entry["chosen"] == true && entry["mode"] == "offered")
        .filter_map(|entry| {
            let name = entry["handle"].as_str().or(entry["vaultId"].as_str())?;
            Some((
                entry["position"].as_i64().unwrap_or(i64::MAX),
                name.to_owned(),
            ))
        })
        .collect();
    chosen.sort_by_key(|(position, _)| *position);
    chosen.into_iter().map(|(_, name)| name).collect()
}

/// One rule as the Platform stores it, for comparison: the organization by
/// id, the position with its default filled in.
type RuleKey = (VaultRuleScope, Option<String>, VaultRuleMode, u64);

fn stored_rule_key(view: &Value) -> Option<RuleKey> {
    Some((
        serde_json::from_value(view["scope"].clone()).ok()?,
        view["organizationId"].as_str().map(str::to_owned),
        serde_json::from_value(view["mode"].clone()).ok()?,
        view["position"].as_u64()?,
    ))
}

/// The step of a vault document's `appliesTo`. Put after the vault's
/// contents, it replaces every rule of the vault. A rule naming an
/// organization that neither exists nor is declared by the run is left out
/// with a warning. Where the vault exists, a dry run of the put shows which
/// universes gain or lose the vault, and a change the Platform refuses
/// (a universe that would hold too many vaults, or still uses one it would
/// lose) is a conflict before anything is written.
pub(crate) async fn plan_vault_rules(
    target: &Target,
    subject: &str,
    handle: &str,
    wanted: &[VaultRuleEntry],
    declared: &Declared,
) -> Result<Vec<Step>> {
    let vault_id = target.vault_id.as_deref();
    let current: Vec<Value> = match vault_id {
        Some(vault) => call(
            target,
            "platform/vaults/rules/read",
            json!({ "vault": vault }),
        )
        .await?["rules"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
        None => Vec::new(),
    };
    // Organization ids by id and by handle: those the rules name, and the
    // visible organizations when a wanted rule names another.
    fn learn(ids: &mut BTreeMap<String, String>, id: Option<&str>, handle: Option<&str>) {
        if let Some(id) = id {
            ids.insert(id.to_owned(), id.to_owned());
            if let Some(handle) = handle {
                ids.insert(handle.to_owned(), id.to_owned());
            }
        }
    }
    let mut organization_ids: BTreeMap<String, String> = BTreeMap::new();
    for rule in &current {
        learn(
            &mut organization_ids,
            rule["organizationId"].as_str(),
            rule["organizationHandle"].as_str(),
        );
    }
    if wanted.iter().any(|rule| {
        rule.organization
            .as_ref()
            .is_some_and(|name| !organization_ids.contains_key(name))
    }) {
        let listed = call(target, "platform/organizations/list", json!({})).await?;
        for organization in listed["organizations"].as_array().into_iter().flatten() {
            learn(
                &mut organization_ids,
                organization["id"].as_str(),
                organization["handle"].as_str(),
            );
        }
    }
    let mut steps = Vec::new();
    // Each rule kept, with its organization's id once that exists.
    let mut kept: Vec<(&VaultRuleEntry, Option<String>)> = Vec::new();
    for rule in wanted {
        let id = match &rule.organization {
            None => None,
            Some(name) => match declared.rule_organization(name, &organization_ids) {
                Some(id) => Some(id.clone()),
                None if declared.organizations.contains(name) => None,
                None => {
                    steps.push(
                        Step::new(subject, "appliesTo", handle, Action::Skipped).with_message(
                            format!("organization {name} does not exist; rule skipped"),
                        ),
                    );
                    continue;
                }
            },
        };
        // One organization named once by handle and once by id is one
        // rule twice, which the Platform refuses.
        if let Some(id) = &id
            && let Some((earlier, _)) = kept.iter().find(|(other, other_id)| {
                other.scope == rule.scope && other_id.as_ref() == Some(id)
            })
        {
            steps.push(
                Step::new(subject, "appliesTo", handle, Action::Conflict).with_message(format!(
                    "organizations {} and {} are the same organization; a vault has one rule per organization",
                    earlier.organization.as_deref().unwrap_or_default(),
                    rule.organization.as_deref().unwrap_or_default(),
                )),
            );
            return Ok(steps);
        }
        kept.push((rule, id));
    }
    let created_organization = kept
        .iter()
        .any(|(rule, id)| rule.organization.is_some() && id.is_none());
    let wanted_keys: BTreeSet<RuleKey> = kept
        .iter()
        .map(|(rule, id)| {
            (
                rule.scope,
                id.clone(),
                rule.mode,
                u64::from(rule.position.unwrap_or(0)),
            )
        })
        .collect();
    let current_keys: Option<BTreeSet<RuleKey>> = current.iter().map(stored_rule_key).collect();
    if !created_organization && current_keys.as_ref() == Some(&wanted_keys) {
        steps.push(Step::new(subject, "appliesTo", handle, Action::Unchanged));
        return Ok(steps);
    }
    let mut step = Step::new(
        subject,
        "appliesTo",
        handle,
        if current.is_empty() {
            Action::Create
        } else {
            Action::Update
        },
    );
    if let Some(vault) = vault_id {
        // An organization the run creates has no universes yet, so its
        // rule changes none.
        let existing: Vec<Value> = kept
            .iter()
            .filter(|(rule, id)| rule.organization.is_none() || id.is_some())
            .map(|(rule, id)| {
                let mut rule = serde_json::to_value(rule)?;
                if let Some(id) = id {
                    rule["organization"] = json!(id);
                }
                Ok(rule)
            })
            .collect::<Result<_>>()?;
        match target
            .api
            .call_platform(
                "platform/vaults/rules/put",
                json!({ "vault": vault, "rules": existing, "dryRun": true }),
            )
            .await
        {
            Ok(outcome) => step.message = Some(describe_rule_changes(vault, &outcome["changes"])),
            // The Platform refuses rules it cannot keep as invalid, and a
            // change its universes cannot take as a conflict.
            Err(error)
                if matches!(
                    error.kind,
                    api::AgentApiErrorKind::Conflict
                        | api::AgentApiErrorKind::Rejected
                        | api::AgentApiErrorKind::InvalidRequest
                ) =>
            {
                step.action = Action::Conflict;
                step.message = Some(error.message);
                steps.push(step);
                return Ok(steps);
            }
            Err(error) => bail!("platform/vaults/rules/put: {error}"),
        }
    }
    let rules: Vec<&VaultRuleEntry> = kept.iter().map(|(rule, _)| *rule).collect();
    step.work = Some(Work::Platform(PlatformWork::PutVaultRules {
        handle: handle.to_owned(),
        rules: serde_json::to_value(rules)?,
    }));
    steps.push(step);
    Ok(steps)
}

/// What a rule change does to the universes a dry run reports:
/// `attaches to a, b; detaches from c`.
fn describe_rule_changes(vault_id: &str, changes: &Value) -> String {
    let (mut attaches, mut detaches, mut reorders) = (Vec::new(), Vec::new(), Vec::new());
    for change in changes.as_array().into_iter().flatten() {
        let holds = |side: &str| {
            change[side]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|id| id == vault_id))
        };
        let name = change["handle"]
            .as_str()
            .or(change["universeId"].as_str())
            .unwrap_or_default()
            .to_owned();
        match (holds("before"), holds("after")) {
            (false, true) => attaches.push(name),
            (true, false) => detaches.push(name),
            (true, true) => reorders.push(name),
            (false, false) => {}
        }
    }
    let mut parts = Vec::new();
    if !attaches.is_empty() {
        parts.push(format!("attaches to {}", some_names(&attaches)));
    }
    if !detaches.is_empty() {
        parts.push(format!("detaches from {}", some_names(&detaches)));
    }
    if !reorders.is_empty() {
        parts.push(format!("reorders the vaults of {}", some_names(&reorders)));
    }
    if parts.is_empty() {
        "changes no universe's vaults".to_owned()
    } else {
        parts.join("; ")
    }
}

/// At most five names, then how many more there are.
fn some_names(names: &[String]) -> String {
    const SHOWN: usize = 5;
    if names.len() <= SHOWN {
        names.join(", ")
    } else {
        format!(
            "{} and {} more",
            names[..SHOWN].join(", "),
            names.len() - SHOWN
        )
    }
}

/// A vault's rules as a document states them: an organization by handle
/// where it has one, a position left out where it is 0, ordered by scope and
/// organization.
pub(crate) fn rule_entries(views: &Value) -> Result<Vec<VaultRuleEntry>> {
    let mut rules = views
        .as_array()
        .into_iter()
        .flatten()
        .map(|view| {
            Ok(VaultRuleEntry {
                scope: serde_json::from_value(view["scope"].clone())?,
                organization: view["organizationHandle"]
                    .as_str()
                    .or(view["organizationId"].as_str())
                    .map(str::to_owned),
                mode: serde_json::from_value(view["mode"].clone())?,
                position: view["position"]
                    .as_u64()
                    .filter(|position| *position != 0)
                    .map(u32::try_from)
                    .transpose()?,
            })
        })
        .collect::<Result<Vec<_>>>()
        .context("the Platform returned a rule this CLI does not read")?;
    rules.sort_by(|a, b| (a.scope, &a.organization).cmp(&(b.scope, &b.organization)));
    Ok(rules)
}

/// What reading a shared vault's rules found.
pub(crate) enum VaultRulesRead {
    Found(Vec<VaultRuleEntry>),
    /// No shared vault has this handle or id.
    NoVault,
    /// The connection may not read rules: only a Platform Admin with an
    /// unrestricted credential does.
    Forbidden,
}

/// The rules of the shared vault with this handle or id.
pub(crate) async fn vault_rules(target: &Target, vault: &str) -> Result<VaultRulesRead> {
    match target
        .api
        .call_platform("platform/vaults/rules/read", json!({ "vault": vault }))
        .await
    {
        Ok(read) => rule_entries(&read["rules"]).map(VaultRulesRead::Found),
        Err(error) if error.kind == api::AgentApiErrorKind::NotFound => Ok(VaultRulesRead::NoVault),
        Err(error) if error.kind == api::AgentApiErrorKind::Forbidden => {
            Ok(VaultRulesRead::Forbidden)
        }
        Err(error) => bail!("platform/vaults/rules/read: {error}"),
    }
}

/// The rules of every shared vault that has any, by vault UUID, or `None`
/// when the connection may not read them.
pub(crate) async fn all_vault_rules(
    target: &Target,
) -> Result<Option<BTreeMap<String, Vec<VaultRuleEntry>>>> {
    let read = match target
        .api
        .call_platform("platform/vaults/rules/list", json!({}))
        .await
    {
        Ok(read) => read,
        Err(error) if error.kind == api::AgentApiErrorKind::Forbidden => return Ok(None),
        Err(error) => bail!("platform/vaults/rules/list: {error}"),
    };
    let mut views: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for view in read["rules"].as_array().into_iter().flatten() {
        if let Some(vault) = view["vaultId"].as_str() {
            views
                .entry(vault.to_owned())
                .or_default()
                .push(view.clone());
        }
    }
    views
        .into_iter()
        .map(|(vault, views)| Ok((vault, rule_entries(&Value::Array(views))?)))
        .collect::<Result<_>>()
        .map(Some)
}

/// The rules of the shared vault with this id, as a document states them.
pub(crate) async fn export_vault_rules(
    target: &Target,
    vault_id: &str,
) -> Result<Vec<VaultRuleEntry>> {
    let read = call(
        target,
        "platform/vaults/rules/read",
        json!({ "vault": vault_id }),
    )
    .await?;
    rule_entries(&read["rules"])
}

/// Carry out one Platform step.
pub(crate) async fn run(
    target: &Target,
    mut work: PlatformWork,
    personal: &mut PersonalOrganizations,
) -> Result<()> {
    if let PlatformWork::PutVaultRules { rules, .. }
    | PlatformWork::PutTemplate {
        rules: Some(rules), ..
    }
    | PlatformWork::PutEnvironmentProviderRules { rules, .. } = &mut work
    {
        for rule in rules
            .as_array_mut()
            .context("expected distribution rules")?
        {
            if let Some(org) = rule["organization"]
                .as_str()
                .and_then(|name| personal.get(name))
            {
                rule["organization"] = json!(
                    org.id
                        .as_ref()
                        .context("personal organization has not been created")?
                );
            }
        }
    }
    match work {
        PlatformWork::EnsurePersonal {
            handle,
            personal: owner,
        } => {
            let result = call(
                target,
                ENSURE_PERSONAL,
                json!({"handle": handle, "personal": owner}),
            )
            .await?;
            let id = result["organizationId"]
                .as_str()
                .context("missing personal organization ID")?;
            check_personal_id(personal, &handle, id)?;
            personal
                .get_mut(&handle)
                .context("missing personal organization preview")?
                .id = Some(id.to_owned());
        }
        work @ (PlatformWork::PutEnvironmentProviderRules { .. }
        | PlatformWork::PutUniverseEnvironmentProviders { .. }) => {
            super::environment_providers::run(target, work).await?;
        }
        PlatformWork::PutVaultRules { handle, rules } => {
            call(
                target,
                "platform/vaults/rules/put",
                json!({ "vault": handle, "rules": rules }),
            )
            .await?;
        }
        PlatformWork::PutUniverseVaultChoices { vaults } => {
            let universe = target
                .universe_id
                .as_deref()
                .context("the universe does not exist")?;
            call(
                target,
                "platform/universes/vaults/put",
                json!({ "universe": universe, "vaults": vaults }),
            )
            .await?;
        }
        PlatformWork::PutTemplate {
            handle,
            content,
            rules,
            snapshots,
        } => {
            if !snapshots.is_empty() {
                let store = super::workspaces::template_store_api(&target.api);
                for snapshot in &snapshots {
                    super::workspaces::upload_snapshot(&store, snapshot)
                        .await
                        .with_context(|| format!("template {handle}: the template store"))?;
                }
            }
            let mut params = json!({ "template": handle });
            if let Some(content) = content {
                params["content"] = content;
            }
            if let Some(rules) = rules {
                params["rules"] = rules;
            }
            call(target, "platform/templates/put", params).await?;
        }
        PlatformWork::PutUniverseTemplates { templates } => {
            let universe = target
                .universe_id
                .as_deref()
                .context("the universe does not exist")?;
            call(
                target,
                "platform/universes/templates/put",
                json!({ "universe": universe, "templates": templates }),
            )
            .await?;
        }
        PlatformWork::PutOrganizationApp {
            organization,
            mut params,
        } => {
            params["organizationId"] = json!(organization_id(target, &organization).await?);
            call(target, "platform/organizations/apps/put", params).await?;
        }
        PlatformWork::CreateOrganization { params } => {
            call(target, "platform/organizations/create", params).await?;
        }
        PlatformWork::UpdateOrganization {
            handle,
            mut changes,
        } => {
            changes["organizationId"] = json!(organization_id(target, &handle).await?);
            call(target, "platform/organizations/update", changes).await?;
        }
        PlatformWork::CreateServiceUser {
            handle,
            name,
            role,
            enabled,
        } => {
            let organization_id = organization_id(target, &handle).await?;
            let created = call(
                target,
                "platform/organizations/service-users/create",
                json!({ "organizationId": organization_id, "name": name, "role": role }),
            )
            .await?;
            if enabled == Some(false) {
                call(
                    target,
                    "platform/organizations/service-users/update",
                    json!({ "organizationId": organization_id, "serviceUserId": created["serviceUser"]["id"], "enabled": false }),
                )
                .await?;
            }
        }
        PlatformWork::UpdateServiceUser {
            handle,
            name,
            mut changes,
        } => {
            let organization_id = organization_id(target, &handle).await?;
            let service_user = service_users(target, &organization_id)
                .await?
                .into_iter()
                .find(|candidate| candidate["name"] == name.as_str())
                .with_context(|| format!("service user {name} is gone"))?;
            changes["organizationId"] = json!(organization_id);
            changes["serviceUserId"] = service_user["id"].clone();
            call(
                target,
                "platform/organizations/service-users/update",
                changes,
            )
            .await?;
        }
        PlatformWork::PutServiceUserCredential {
            operation,
            handle,
            service_user,
            mut credential,
        } => {
            let organization_id = organization_id(target, &handle).await?;
            let found = service_users(target, &organization_id)
                .await?
                .into_iter()
                .find(|candidate| candidate["name"] == service_user.as_str())
                .with_context(|| format!("service user {service_user} is gone"))?;
            credential["organizationId"] = json!(organization_id);
            credential["serviceUserId"] = found["id"].clone();
            call(target, operation, credential).await?;
        }
        PlatformWork::PutAccessPolicy { policy } => {
            let universe = target
                .universe_id
                .as_deref()
                .context("the universe does not exist")?;
            call(
                target,
                "platform/universes/access-policy/put",
                json!({ "universe": universe, "policy": policy }),
            )
            .await?;
        }
        PlatformWork::GrantServiceUser { name, role } => {
            let universe = target
                .universe_id
                .as_deref()
                .context("the universe does not exist")?;
            let read = call(
                target,
                "platform/universes/read",
                json!({ "universe": universe }),
            )
            .await?;
            let organization_id = read["universe"]["organizationId"]
                .as_str()
                .context("server did not return the universe's organization")?;
            let service_user = service_users(target, organization_id)
                .await?
                .into_iter()
                .find(|candidate| candidate["name"] == name.as_str())
                .with_context(|| {
                    format!("no service user named {name} in the universe's organization")
                })?;
            call(
                target,
                "platform/universes/grants/put",
                json!({ "universe": universe, "principal": { "kind": "serviceUser", "id": service_user["id"] }, "role": role }),
            )
            .await?;
        }
    }
    Ok(())
}

/// A universe's organization handle and its access, in normal form: the
/// policy's non-empty parts and its service users' grants by name. Access
/// is left out when the caller may not read it.
pub(crate) async fn export_universe(
    target: &Target,
) -> Result<(Option<String>, Option<UniverseAccess>)> {
    let universe = target
        .universe_id
        .as_deref()
        .context("the universe does not exist")?;
    let read = call(
        target,
        "platform/universes/read",
        json!({ "universe": universe }),
    )
    .await?;
    let organization_id = read["universe"]["organizationId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let listed = call(target, "platform/organizations/list", json!({})).await?;
    let handle = listed["organizations"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|organization| organization["id"] == organization_id.as_str())
        .and_then(|organization| organization["handle"].as_str().map(str::to_owned));
    let Ok(policy) = call(
        target,
        "platform/universes/access-policy/read",
        json!({ "universe": universe }),
    )
    .await
    else {
        return Ok((handle, None));
    };
    let policy = normalized_policy(&policy["policy"]);
    let names: BTreeMap<String, String> = service_users(target, &organization_id)
        .await?
        .into_iter()
        .filter_map(|service_user| {
            Some((
                service_user["id"].as_str()?.to_owned(),
                service_user["name"].as_str()?.to_owned(),
            ))
        })
        .collect();
    let mut grants: Vec<ServiceUserGrant> = call(
        target,
        "platform/universes/grants/list",
        json!({ "universe": universe }),
    )
    .await?["grants"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|grant| grant["principal"]["kind"] == "serviceUser")
        .filter_map(|grant| {
            Some(ServiceUserGrant {
                name: names.get(grant["principal"]["id"].as_str()?)?.clone(),
                role: grant["role"].as_str()?.to_owned(),
            })
        })
        .collect();
    grants.sort_by(|a, b| a.name.cmp(&b.name));
    let list = |part: &str| policy.get(part).and_then(Value::as_array).cloned();
    let access = UniverseAccess {
        members: list("members"),
        directory_group_mappings: list("directoryGroupMappings"),
        service_users: (!grants.is_empty()).then_some(grants),
    };
    let empty = access.members.is_none()
        && access.directory_group_mappings.is_none()
        && access.service_users.is_none();
    Ok((handle, (!empty).then_some(access)))
}

/// An organization as a document, in normal form: a field left out when it
/// holds its default, service users ordered by name.
pub(crate) async fn export_organization(
    target: &Target,
    organization_id: &str,
) -> Result<OrganizationDocument> {
    let listed = call(target, "platform/organizations/list", json!({})).await?;
    let live = listed["organizations"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|organization| {
            organization["id"] == organization_id || organization["handle"] == organization_id
        })
        .cloned()
        .with_context(|| {
            format!(
                "organization {organization_id} does not exist or is not visible to this connection"
            )
        })?;
    anyhow::ensure!(
        live["personal"] != true,
        "export of personal organization declarations is not supported"
    );
    let policy = live
        .get("membershipPolicy")
        .map(normalized_policy)
        .filter(|policy| policy.as_object().is_some_and(|parts| !parts.is_empty()));
    let org_id = live["id"].as_str().context("missing organization ID")?;
    let mut service_users = Vec::new();
    for user in self::service_users(target, org_id).await? {
        let bindings = federated_credentials(&user)?;
        service_users.push(ServiceUserEntry {
            name: user["name"]
                .as_str()
                .context("missing service user name")?
                .into(),
            role: user["role"]
                .as_str()
                .context("missing service user role")?
                .into(),
            enabled: (user["enabled"] == false).then_some(false),
            keys: None,
            federated_credentials: (!bindings.is_empty()).then_some(bindings),
        });
    }
    service_users.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(OrganizationDocument {
        schema_version: super::document::SCHEMA_VERSION,
        kind: super::document::Kind::Organization,
        personal: None,
        handle: live["handle"].as_str().unwrap_or_default().to_owned(),
        display_name: live["name"].as_str().map(str::to_owned),
        base_universe_role: Some(live["baseUniverseRole"].clone()),
        default_protected: live["defaultProtected"].as_bool(),
        require_protected: live["requireProtected"].as_bool(),
        universe_quota: (live["universeQuotaSource"] == "organization")
            .then(|| live["universeQuota"].clone()),
        membership_policy: policy,
        apps: None,
        service_users: (!service_users.is_empty()).then_some(service_users),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_policy_parts_compare_equal_to_absent_ones() {
        assert_eq!(
            normalized_policy(&json!({ "members": [] })),
            normalized_policy(&json!({}))
        );
        assert_eq!(normalized_policy(&Value::Null), json!({}));
        assert_ne!(
            normalized_policy(
                &json!({ "directoryGroupMappings": [{ "issuer": "https://id.example", "group": "a", "role": "viewer" }] })
            ),
            normalized_policy(&json!({})),
        );
    }

    fn rule(
        scope: VaultRuleScope,
        organization: Option<&str>,
        mode: VaultRuleMode,
    ) -> VaultRuleEntry {
        VaultRuleEntry {
            scope,
            organization: organization.map(str::to_owned),
            mode,
            position: None,
        }
    }

    #[test]
    fn a_vault_is_required_where_any_rule_requires_it_and_offered_where_one_offers_it() {
        let research = UniverseOrganization {
            id: Some("org-research".to_owned()),
            handle: Some("research".to_owned()),
            personal: false,
        };
        let personal = UniverseOrganization {
            id: Some("org-ada".to_owned()),
            handle: Some("ada".to_owned()),
            personal: true,
        };
        let declared_here = UniverseOrganization {
            id: None,
            handle: Some("new-team".to_owned()),
            personal: false,
        };
        let offered_everywhere = rule(VaultRuleScope::Deployment, None, VaultRuleMode::Offered);
        let required_for_research = rule(
            VaultRuleScope::Organization,
            Some("research"),
            VaultRuleMode::Required,
        );
        let required_for_personal = rule(
            VaultRuleScope::PersonalOrganizations,
            None,
            VaultRuleMode::Required,
        );
        let rules = [
            offered_everywhere.clone(),
            required_for_research.clone(),
            required_for_personal,
        ];
        assert_eq!(research.mode_of(&rules), Some(VaultRuleMode::Required));
        assert_eq!(personal.mode_of(&rules), Some(VaultRuleMode::Required));
        assert_eq!(declared_here.mode_of(&rules), Some(VaultRuleMode::Offered));
        // An organization rule names its organization by handle or by id.
        let by_id = rule(
            VaultRuleScope::Organization,
            Some("org-research"),
            VaultRuleMode::Offered,
        );
        assert_eq!(
            research.mode_of(std::slice::from_ref(&by_id)),
            Some(VaultRuleMode::Offered)
        );
        assert_eq!(personal.mode_of(&[by_id, required_for_research]), None);
        assert_eq!(research.mode_of(&[]), None);
    }

    #[test]
    fn a_universe_declares_only_the_offered_vaults_it_chose_in_order() {
        let entries = vec![
            json!({ "vaultId": "id-b", "handle": "b", "mode": "offered", "chosen": true, "attached": true, "position": 2 }),
            json!({ "vaultId": "id-a", "handle": "a", "mode": "offered", "chosen": true, "attached": true, "position": 1 }),
            json!({ "vaultId": "id-r", "handle": "r", "mode": "required", "chosen": false, "attached": true, "position": 3 }),
            json!({ "vaultId": "id-c", "handle": "c", "mode": "offered", "chosen": false, "attached": false, "position": null }),
            // Attached because an installed template lists it: the
            // template's to declare, not the universe's.
            json!({ "vaultId": "id-t", "handle": "t", "mode": "offered", "chosen": false, "attached": true, "position": 4, "templates": [{ "templateId": "tpl-1", "handle": "analyst-tools", "displayName": null }] }),
        ];
        assert_eq!(chosen_vaults(&entries), ["a", "b"]);
    }

    #[test]
    fn exported_rules_name_organizations_by_handle_in_a_stable_order() {
        let views = json!([
            { "vaultId": "v", "scope": "personalOrganizations", "organizationId": null, "organizationHandle": null, "mode": "required", "position": 0 },
            { "vaultId": "v", "scope": "organization", "organizationId": "org-b", "organizationHandle": "beta", "mode": "offered", "position": 0 },
            { "vaultId": "v", "scope": "organization", "organizationId": "org-a", "organizationHandle": "alpha", "mode": "required", "position": 4 },
            { "vaultId": "v", "scope": "deployment", "organizationId": null, "organizationHandle": null, "mode": "offered", "position": 0 },
        ]);
        let rules = rule_entries(&views).unwrap();
        assert_eq!(
            serde_json::to_value(&rules).unwrap(),
            json!([
                { "scope": "deployment", "mode": "offered" },
                { "scope": "organization", "organization": "alpha", "mode": "required", "position": 4 },
                { "scope": "organization", "organization": "beta", "mode": "offered" },
                { "scope": "personalOrganizations", "mode": "required" },
            ])
        );
        // What export writes, the document checks accept.
        assert!(crate::config::document::check_rules(&rules).is_ok());
    }

    #[test]
    fn a_dry_run_reads_as_the_universes_that_gain_and_lose_the_vault() {
        let change = |handle: &str, before: &[&str], after: &[&str]| json!({ "universeId": format!("id-{handle}"), "handle": handle, "organizationId": "o", "before": before, "after": after });
        let changes = json!([
            change("a", &[], &["v"]),
            change("b", &["x"], &["x", "v"]),
            change("c", &["v"], &[]),
            change("d", &["v", "x"], &["x", "v"]),
        ]);
        assert_eq!(
            describe_rule_changes("v", &changes),
            "attaches to a, b; detaches from c; reorders the vaults of d"
        );
        assert_eq!(
            describe_rule_changes("v", &json!([])),
            "changes no universe's vaults"
        );
        let many: Vec<Value> = (0..7)
            .map(|index| change(&format!("u{index}"), &[], &["v"]))
            .collect();
        assert_eq!(
            describe_rule_changes("v", &json!(many)),
            "attaches to u0, u1, u2, u3, u4 and 2 more"
        );
    }
}
