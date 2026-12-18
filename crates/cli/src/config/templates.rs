//! Templates (`kind: template`) and a universe document's `templates`.
//!
//! A template is a document the Platform stores: universe resources it
//! installs in every universe the template applies to and keeps equal to
//! the template, removing what the template drops, or copies once where a
//! rule hands it out as a starter. Its sections are a universe document's
//! `credentials`, `modelDefaults`, `mcpServers`, `profiles` and
//! `workspaces`, checked as a universe document's are, plus the shared
//! `vaults` it attaches; the CLI sends them whole, with includes and files
//! inlined, and never with a secret. Where a template applies is stated by
//! its rules, as a shared vault's are.
//!
//! A universe document lists the offered templates its universe installs,
//! as it lists the shared vaults it chooses. It never manages a resource or
//! workspace a template owns: such an entry is a conflict.
//!
//! Through Platform a universe document's own credentials, model defaults,
//! MCP servers, workspaces and profiles are applied by the same engine, as
//! an install bound to that universe that always takes over: the CLI sends
//! them as a template's content and plans them by the Platform's dry run.
//! What the document manages this way is its own, never a conflict.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::{
    document::{
        Kind, SCHEMA_VERSION, TemplateDocument, TemplateRuleEntry, UniverseDocument, VaultRuleMode,
        VaultRuleScope, source_field,
    },
    export::{Ordered, minimize},
    plan::{Action, Step, Work, check_entries},
    platform::{Declared, PlatformWork, UniverseOrganization, call, lacks},
    resources::{Credentials, McpServers, ModelDefaults, Profiles, Resource, Target},
    workspaces::{WorkspaceSnapshot, snapshot_workspaces},
};
use crate::{
    api_client::HttpAgentApi,
    connection::{DeploymentAction, ResolvedConnection},
};

/// The most entries one template holds, each model default slot and each
/// workspace counting as one; vaults do not count.
const MAX_TEMPLATE_ENTRIES: usize = 200;
/// The largest template, as the JSON the Platform stores, files inlined.
const MAX_TEMPLATE_BYTES: usize = 2 * 1024 * 1024;

/// The sections of a template, in the order an apply writes them.
pub(crate) fn template_resources() -> Vec<Box<dyn Resource>> {
    vec![
        Box::new(Credentials),
        Box::new(ModelDefaults),
        Box::new(McpServers),
        Box::new(Profiles),
    ]
}

/// The kind the Platform's ownership record gives the resources of a
/// section, and the section of a kind.
const OWNED_KINDS: [(&str, &str); 5] = [
    ("credentials", "credential"),
    ("modelDefaults", "modelDefault"),
    ("mcpServers", "mcpServer"),
    ("profiles", "profile"),
    ("workspaces", "workspace"),
];

fn owned_kind(section: &str) -> Option<&'static str> {
    OWNED_KINDS
        .iter()
        .find(|(candidate, _)| *candidate == section)
        .map(|(_, kind)| *kind)
}

fn section_of(kind: &str) -> &str {
    OWNED_KINDS
        .iter()
        .find(|(_, candidate)| *candidate == kind)
        .map_or(kind, |(section, _)| *section)
}

/// The raw entries of a template's sections; model defaults become one
/// entry per slot, as in a universe document.
fn raw_sections(document: &TemplateDocument) -> BTreeMap<&'static str, Vec<Value>> {
    let mut sections = BTreeMap::new();
    for (section, entries) in [
        ("credentials", &document.credentials),
        ("mcpServers", &document.mcp_servers),
        ("profiles", &document.profiles),
    ] {
        if let Some(entries) = entries {
            sections.insert(section, entries.clone());
        }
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
    sections
}

/// A target that only says which defaults the server fills in, so an entry
/// is sent without them. Nothing is ever requested through it.
fn offline_target() -> Target {
    Target::new(
        HttpAgentApi::with_connection(ResolvedConnection::default()),
        None,
        false,
    )
}

fn is_empty(value: &Value) -> bool {
    value.is_null()
        || value.as_array().is_some_and(Vec::is_empty)
        || value.as_object().is_some_and(Map::is_empty)
}

/// The template's content as the Platform stores it: the envelope's
/// display name, description, tags and metadata, its vaults, and each
/// section's entries checked as a universe document's are, in document
/// order and without the defaults the runtime applies anyway. Workspace
/// files, read from `directory`, the document's own, are named by their
/// snapshot, returned to be uploaded to the template store. An entry that
/// names a secret source, or clears a model slot, is refused, and nothing is
/// sent.
pub(crate) fn template_content(
    subject: &str,
    document: &TemplateDocument,
    directory: &Path,
) -> Result<(Value, Vec<WorkspaceSnapshot>)> {
    let target = offline_target();
    let sections = raw_sections(document);
    let mut content = Map::new();
    if let Some(display_name) = &document.display_name {
        content.insert("displayName".to_owned(), json!(display_name));
    }
    if let Some(description) = &document.description {
        content.insert("description".to_owned(), json!(description));
    }
    if let Some(tags) = &document.tags {
        content.insert("tags".to_owned(), json!(tags));
    }
    if let Some(metadata) = &document.metadata {
        content.insert("metadata".to_owned(), json!(metadata));
    }
    if let Some(vaults) = &document.vaults {
        content.insert("vaults".to_owned(), json!(vaults));
    }
    let mut refused = Vec::new();
    let mut count = 0;
    for resource in template_resources() {
        let section = resource.section();
        let Some(raw) = sections.get(section) else {
            continue;
        };
        let entries = check_entries(resource.as_ref(), raw).with_context(|| subject.to_owned())?;
        count += entries.len();
        let mut written = Vec::new();
        let mut slots = Map::new();
        for entry in entries {
            if entry.secret.is_some() {
                refused.push(format!(
                    "{section}/{}: a template never carries a secret; leave `{}` out and set the value in each universe, or keep the credential in a shared vault",
                    entry.id,
                    source_field("secret")
                ));
            } else if section == "credentials"
                && entry
                    .body
                    .get("expiresAtMs")
                    .is_some_and(|expiry| !expiry.is_null())
            {
                refused.push(format!(
                    "credentials/{}: a template never sets `expiresAtMs`; the expiry belongs to the value each universe sets",
                    entry.id
                ));
            } else if section == "modelDefaults" {
                if resource.declares_absence(&entry.body) {
                    refused.push(format!(
                        "modelDefaults/{}: a template sets a model and never clears a slot",
                        entry.id
                    ));
                } else {
                    slots.insert(entry.id, entry.body["model"].clone());
                }
            } else {
                written.push(minimize(resource.as_ref(), &target, entry.body));
            }
        }
        if section == "modelDefaults" {
            content.insert(section.to_owned(), Value::Object(slots));
        } else {
            content.insert(section.to_owned(), Value::Array(written));
        }
    }
    if !refused.is_empty() {
        bail!(
            "{subject}: entries a template cannot hold, nothing was sent:\n  {}",
            refused.join("\n  ")
        );
    }
    let mut snapshots = Vec::new();
    if let Some(workspaces) = &document.workspaces {
        let stored;
        (stored, snapshots) = snapshot_workspaces(subject, workspaces, directory)?;
        count += workspaces.len();
        content.insert("workspaces".to_owned(), Value::Array(stored));
    }
    if count > MAX_TEMPLATE_ENTRIES {
        bail!(
            "{subject}: the template has {count} entries; a template has at most {MAX_TEMPLATE_ENTRIES}"
        );
    }
    content.retain(|_, value| !is_empty(value));
    let content = Value::Object(content);
    let size = serde_json::to_vec(&content)?.len();
    if size > MAX_TEMPLATE_BYTES {
        bail!(
            "{subject}: the template is {size} bytes; a template is at most {MAX_TEMPLATE_BYTES}"
        );
    }
    Ok((content, snapshots))
}

/// The sections of a universe document the Platform applies as the
/// universe's own install, through the engine that applies templates.
pub(crate) const DOCUMENT_SECTIONS: [&str; 5] = [
    "credentials",
    "modelDefaults",
    "mcpServers",
    "profiles",
    "workspaces",
];

/// Whether the Platform applies a universe document's section.
pub(crate) fn is_document_section(section: &str) -> bool {
    DOCUMENT_SECTIONS.contains(&section)
}

/// The sections of a universe document the Platform manages, as it stores
/// them: credentials without a secret source or an expiry, which belong to
/// the value the CLI sets, model defaults by slot, MCP servers and profiles
/// checked as a template's are, and workspaces with their files, read from
/// `directory`, named by their snapshot, returned to be uploaded to the
/// universe. A section the document has is present even when it is
/// empty, since an empty list removes what the document managed there. A
/// model slot the document clears is left out: the CLI clears it. Within the
/// limits of a template.
pub(crate) fn document_content(
    subject: &str,
    document: &UniverseDocument,
    directory: &Path,
) -> Result<(Value, Vec<WorkspaceSnapshot>)> {
    let target = offline_target();
    let mut content = Map::new();
    let mut refused = Vec::new();
    let mut count = 0;
    for resource in template_resources() {
        let section = resource.section();
        let raw: Option<Vec<Value>> = match section {
            "credentials" => document.credentials.clone(),
            "mcpServers" => document.mcp_servers.clone(),
            "profiles" => document.profiles.clone(),
            "modelDefaults" => document.model_defaults.as_ref().map(|defaults| {
                defaults
                    .iter()
                    .map(|(slot, model)| json!({ "slot": slot, "model": model }))
                    .collect()
            }),
            _ => None,
        };
        let Some(raw) = raw else {
            continue;
        };
        let entries = check_entries(resource.as_ref(), &raw).with_context(|| subject.to_owned())?;
        let mut written = Vec::new();
        let mut slots = Map::new();
        for entry in entries {
            if section == "modelDefaults" {
                if !resource.declares_absence(&entry.body) {
                    count += 1;
                    slots.insert(entry.id, entry.body["model"].clone());
                }
                continue;
            }
            count += 1;
            let mut body = entry.body;
            if section == "credentials"
                && let Some(fields) = body.as_object_mut()
                && fields
                    .remove("expiresAtMs")
                    .is_some_and(|expiry| !expiry.is_null())
                && entry.secret.is_none()
            {
                refused.push(format!(
                    "credentials/{}: `expiresAtMs` belongs to the secret; name the secret with `{}`, or leave the expiry out",
                    entry.id,
                    source_field("secret")
                ));
            }
            written.push(minimize(resource.as_ref(), &target, body));
        }
        if section == "modelDefaults" {
            content.insert(section.to_owned(), Value::Object(slots));
        } else {
            content.insert(section.to_owned(), Value::Array(written));
        }
    }
    if !refused.is_empty() {
        bail!(
            "{subject}: entries the Platform cannot manage, nothing was sent:\n  {}",
            refused.join("\n  ")
        );
    }
    let mut snapshots = Vec::new();
    if let Some(workspaces) = &document.workspaces {
        let stored;
        (stored, snapshots) = snapshot_workspaces(subject, workspaces, directory)?;
        count += workspaces.len();
        content.insert("workspaces".to_owned(), Value::Array(stored));
    }
    if count > MAX_TEMPLATE_ENTRIES {
        bail!(
            "{subject}: the document has {count} entries in its credentials, model defaults, MCP servers, profiles and workspaces; a universe document has at most {MAX_TEMPLATE_ENTRIES} there"
        );
    }
    let content = Value::Object(content);
    let size = serde_json::to_vec(&content)?.len();
    if size > MAX_TEMPLATE_BYTES {
        bail!(
            "{subject}: the document's credentials, model defaults, MCP servers, profiles and workspaces are {size} bytes; they are at most {MAX_TEMPLATE_BYTES}"
        );
    }
    Ok((content, snapshots))
}

/// Whether stored content differs from the wanted content, in full normal
/// form. A section present only in one of them differs, even when empty:
/// for a universe document an empty section manages, and an absent one
/// does not.
pub(crate) fn document_differs(current: &Value, wanted: &Value) -> bool {
    let keys = |content: &Value| -> BTreeSet<String> {
        content
            .as_object()
            .into_iter()
            .flat_map(|fields| fields.keys().cloned())
            .collect()
    };
    keys(current) != keys(wanted) || !changed_fields(current, wanted).is_empty()
}

/// Every check of a template document that needs no connection. Files are
/// read relative to the working directory.
#[cfg(test)]
pub(crate) fn check_template(document: &TemplateDocument) -> Result<()> {
    super::document::check_template(document)?;
    template_content(
        &format!("template {}", document.handle),
        document,
        Path::new("."),
    )
    .map(drop)
}

/// Content in full normal form, for comparison: each entry with every
/// default stated, so one written with its defaults and one without compare
/// equal, and empty parts left out.
fn normal_content(content: &Value) -> Map<String, Value> {
    let resources = template_resources();
    let mut normal = Map::new();
    for (field, value) in content.as_object().into_iter().flatten() {
        if is_empty(value) {
            continue;
        }
        let resource = resources
            .iter()
            .find(|resource| resource.section() == field && field != "modelDefaults");
        let value = match (resource, value.as_array()) {
            (Some(resource), Some(entries)) => Value::Array(
                entries
                    .iter()
                    .map(|entry| {
                        resource
                            .normalize(entry.clone())
                            .unwrap_or_else(|_| entry.clone())
                    })
                    .collect(),
            ),
            _ => value.clone(),
        };
        normal.insert(field.clone(), value);
    }
    normal
}

/// The parts of the content that differ, by field.
fn changed_fields(current: &Value, wanted: &Value) -> Vec<String> {
    let (current, wanted) = (normal_content(current), normal_content(wanted));
    let fields: BTreeSet<&String> = current.keys().chain(wanted.keys()).collect();
    fields
        .into_iter()
        .filter(|field| current.get(*field) != wanted.get(*field))
        .cloned()
        .collect()
}

/// What reading a template found.
enum TemplateRead {
    Found(Value),
    NotFound,
    /// The connection may not read it.
    Forbidden,
}

async fn read_template(target: &Target, template: &str) -> Result<TemplateRead> {
    match target
        .api
        .call_platform("platform/templates/read", json!({ "template": template }))
        .await
    {
        Ok(read) => Ok(TemplateRead::Found(read)),
        Err(error) if error.kind == api::AgentApiErrorKind::NotFound => Ok(TemplateRead::NotFound),
        Err(error) if error.kind == api::AgentApiErrorKind::Forbidden => {
            Ok(TemplateRead::Forbidden)
        }
        Err(error) => bail!("platform/templates/read: {error}"),
    }
}

/// One rule as the Platform stores it, for comparison: the organization by
/// id, takeover and starter stated.
type RuleKey = (VaultRuleScope, Option<String>, VaultRuleMode, bool, bool);

fn stored_rule_key(view: &Value) -> Option<RuleKey> {
    Some((
        serde_json::from_value(view["scope"].clone()).ok()?,
        view["organizationId"].as_str().map(str::to_owned),
        serde_json::from_value(view["mode"].clone()).ok()?,
        view["takeOver"] == true,
        view["starter"] == true,
    ))
}

/// A template's rules as a document states them: an organization by handle
/// where it has one, takeover and starter only where they are set, ordered
/// by scope and organization.
pub(crate) fn template_rule_entries(views: &Value) -> Result<Vec<TemplateRuleEntry>> {
    let mut rules = views
        .as_array()
        .into_iter()
        .flatten()
        .map(|view| {
            Ok(TemplateRuleEntry {
                scope: serde_json::from_value(view["scope"].clone())?,
                organization: view["organizationHandle"]
                    .as_str()
                    .or(view["organizationId"].as_str())
                    .map(str::to_owned),
                mode: serde_json::from_value(view["mode"].clone())?,
                take_over: (view["takeOver"] == true).then_some(true),
                starter: (view["starter"] == true).then_some(true),
            })
        })
        .collect::<Result<Vec<_>>>()
        .context("the Platform returned a rule this CLI does not read")?;
    rules.sort_by(|a, b| (a.scope, &a.organization).cmp(&(b.scope, &b.organization)));
    Ok(rules)
}

/// The rules a document states, each with its organization's id once that
/// exists. A rule naming an organization that neither exists nor is
/// declared by the run is left out with a warning. `None` when the rules
/// cannot be put; the conflict is among the steps.
async fn resolve_rules<'a>(
    target: &Target,
    subject: &str,
    handle: &str,
    wanted: &'a [TemplateRuleEntry],
    current: &[Value],
    declared: &Declared,
    steps: &mut Vec<Step>,
) -> Result<Option<Vec<(&'a TemplateRuleEntry, Option<String>)>>> {
    let mut organization_ids: BTreeMap<String, String> = BTreeMap::new();
    let mut learn = |id: Option<&str>, handle: Option<&str>| {
        if let Some(id) = id {
            organization_ids.insert(id.to_owned(), id.to_owned());
            if let Some(handle) = handle {
                organization_ids.insert(handle.to_owned(), id.to_owned());
            }
        }
    };
    for rule in current {
        learn(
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
            let (id, handle) = (organization["id"].as_str(), organization["handle"].as_str());
            if let Some(id) = id {
                organization_ids.insert(id.to_owned(), id.to_owned());
                if let Some(handle) = handle {
                    organization_ids.insert(handle.to_owned(), id.to_owned());
                }
            }
        }
    }
    let mut kept: Vec<(&TemplateRuleEntry, Option<String>)> = Vec::new();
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
        if let Some(id) = &id
            && let Some((earlier, _)) = kept.iter().find(|(other, other_id)| {
                other.scope == rule.scope && other_id.as_ref() == Some(id)
            })
        {
            steps.push(
                Step::new(subject, "appliesTo", handle, Action::Conflict).with_message(format!(
                    "organizations {} and {} are the same organization; a template has one rule per organization",
                    earlier.organization.as_deref().unwrap_or_default(),
                    rule.organization.as_deref().unwrap_or_default(),
                )),
            );
            return Ok(None);
        }
        kept.push((rule, id));
    }
    Ok(Some(kept))
}

/// The steps of a template document. Templates exist only in the Platform,
/// and only a connection holding `manageTemplates` writes one: a Platform
/// Admin, or a deployment workload given it. The content is compared with
/// the stored template; where it or the rules differ, a dry run of the put
/// shows which universes gain or lose the template and what each entry
/// would do there.
pub(crate) async fn plan_template(
    base: &ResolvedConnection,
    target: &Target,
    subject: &str,
    document: &TemplateDocument,
    directory: &Path,
    declared: &Declared,
) -> Result<Vec<Step>> {
    // Every entry is checked, and a secret refused, before anything is sent.
    let (content, snapshots) = template_content(subject, document, directory)?;
    anyhow::ensure!(
        base.is_platform(),
        "{subject}: templates exist only in the Platform; connect through Platform to apply a template document"
    );
    let handle = document.handle.as_str();
    let refused = || {
        vec![
            Step::new(subject, "template", handle, Action::Conflict).with_message(lacks(
                base,
                DeploymentAction::Templates,
                "a template",
            )),
        ]
    };
    if !base.holds(DeploymentAction::Templates) {
        return Ok(refused());
    }
    let current = match read_template(target, handle)
        .await
        .with_context(|| subject.to_owned())?
    {
        TemplateRead::Found(read) => Some(read["template"].clone()),
        TemplateRead::NotFound => None,
        TemplateRead::Forbidden => return Ok(refused()),
    };
    let current_rules: Vec<Value> = current
        .as_ref()
        .and_then(|template| template["rules"].as_array().cloned())
        .unwrap_or_default();
    let mut steps = Vec::new();
    let kept = match &document.applies_to {
        Some(wanted) => {
            match resolve_rules(
                target,
                subject,
                handle,
                wanted,
                &current_rules,
                declared,
                &mut steps,
            )
            .await
            .with_context(|| format!("{subject}: read appliesTo"))?
            {
                Some(kept) => Some(kept),
                None => return Ok(steps),
            }
        }
        None => None,
    };
    let rules_changed = kept.as_ref().is_some_and(|kept| {
        let created_organization = kept
            .iter()
            .any(|(rule, id)| rule.organization.is_some() && id.is_none());
        let wanted: BTreeSet<RuleKey> = kept
            .iter()
            .map(|(rule, id)| {
                (
                    rule.scope,
                    id.clone(),
                    rule.mode,
                    rule.take_over == Some(true),
                    rule.starter == Some(true),
                )
            })
            .collect();
        let stored: Option<BTreeSet<RuleKey>> = current_rules.iter().map(stored_rule_key).collect();
        created_organization || stored.as_ref() != Some(&wanted)
    });
    let mut fields = match &current {
        Some(current) => changed_fields(&current["content"], &content),
        None => Vec::new(),
    };
    let content_changed = current.is_none() || !fields.is_empty();
    if !content_changed && !rules_changed {
        steps.push(Step::new(subject, "template", handle, Action::Unchanged));
        return Ok(steps);
    }
    if rules_changed && current.is_some() {
        fields.push("appliesTo".to_owned());
    }
    let mut step = Step::new(
        subject,
        "template",
        handle,
        if current.is_some() {
            Action::Update
        } else {
            Action::Create
        },
    );
    step.fields = fields;
    let content = content_changed.then_some(content);
    let mut params = json!({ "template": handle, "dryRun": true });
    if let Some(content) = &content {
        params["content"] = content.clone();
    }
    if let Some(kept) = &kept {
        // An organization the run creates has no universes yet, so its
        // rule reaches none.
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
        params["rules"] = json!(existing);
    }
    match target
        .api
        .call_platform("platform/templates/put", params)
        .await
    {
        Ok(outcome) => step.details = describe_changes(&outcome),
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
        Err(error) => bail!("platform/templates/put: {error}"),
    }
    let rules = kept
        .map(|kept| serde_json::to_value(kept.iter().map(|(rule, _)| *rule).collect::<Vec<_>>()))
        .transpose()?;
    // The files go up only with the content that names them.
    let snapshots = if content.is_some() {
        snapshots
    } else {
        Vec::new()
    };
    step.work = Some(Work::Platform(PlatformWork::PutTemplate {
        handle: handle.to_owned(),
        content,
        rules,
        snapshots,
    }));
    steps.push(step);
    Ok(steps)
}

/// The most universes a plan names one by one.
const SHOWN_UNIVERSES: usize = 20;

/// What a dry run reports, a line per universe it changes:
/// `research: installed, create mcpServers/warehouse, skip mcpServers/tracker
/// (held by a resource no template owns)`. A universe whose link stays and
/// whose entries stay as they are is left out.
pub(crate) fn describe_changes(outcome: &Value) -> Vec<String> {
    let changes = outcome["changes"].as_array().cloned().unwrap_or_default();
    let mut lines: Vec<String> = changes.iter().filter_map(describe_plan).collect();
    let more = lines.len().saturating_sub(SHOWN_UNIVERSES);
    lines.truncate(SHOWN_UNIVERSES);
    if more > 0 {
        lines.push(format!("and {more} more universes"));
    }
    if outcome["truncated"] == true {
        lines.push(format!(
            "the Platform described {} of the {} universes the change reaches",
            changes.len(),
            outcome["universeCount"]
        ));
    }
    lines
}

/// How a plan names what an entry or a dependent is: `mcpServers/tracker`,
/// `vaults/analyst-keys`, `workspaces/acme-skills`.
fn entry_name(entry: &Value) -> String {
    let kind = entry["kind"].as_str().unwrap_or_default();
    let id = entry["resourceId"].as_str().unwrap_or_default();
    match kind {
        "vault" => format!("vaults/{id}"),
        _ => format!("{}/{id}", section_of(kind)),
    }
}

fn describe_plan(plan: &Value) -> Option<String> {
    let mut parts = Vec::new();
    let entries = plan["entries"].as_array().map_or(&[][..], Vec::as_slice);
    match plan["link"].as_str() {
        Some("added") => parts.push("installed".to_owned()),
        Some("removed") => parts.push("uninstalled, what it manages is removed".to_owned()),
        Some("unlinked") => {
            parts.push("unlinked, what it added stays as the universe's own".to_owned())
        }
        // A copy made earlier is the universe's own and is left out.
        Some("copied") if !entries.is_empty() => {
            parts.push("copied, the copies are the universe's own".to_owned())
        }
        _ => {}
    }
    for entry in entries {
        let name = entry_name(entry);
        parts.push(match entry["action"].as_str().unwrap_or_default() {
            "unchanged" => continue,
            "skip" if entry["kind"] == "vault" => {
                format!("skip {name} (not offered to this universe by the vault's rules)")
            }
            "skip" => match entry["heldByTemplate"].as_str() {
                Some(DOCUMENT_OWNER) => format!("skip {name} (held by {DOCUMENT_OWNER})"),
                Some(template) => format!("skip {name} (held by template {template})"),
                None => format!("skip {name} (held by a resource no template owns)"),
            },
            "takeOver" => format!("take over {name}"),
            "present" => format!("leave {name}, which is present"),
            "release" => format!("release {name}, which stays as the universe's own"),
            action => format!("{action} {name}"),
        });
    }
    // The removal goes ahead; what depends on a removed resource stops
    // working with it.
    for dependent in plan["dependents"].as_array().into_iter().flatten() {
        parts.push(format!(
            "{} uses {}, which is removed",
            entry_name(dependent),
            entry_name(&dependent["dependsOn"])
        ));
    }
    let missing: Vec<&str> = plan["missingVaults"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !missing.is_empty() {
        parts.push(format!("lacks shared vaults {}", missing.join(", ")));
    }
    if let Some(error) = plan["error"].as_str() {
        parts.push(format!("not read: {error}"));
    }
    if parts.is_empty() {
        return None;
    }
    let name = plan["handle"]
        .as_str()
        .or(plan["universeId"].as_str())
        .unwrap_or_default();
    Some(format!("{name}: {}", parts.join(", ")))
}

/// What `platform/universes/templates/read` returns for a universe: the
/// templates required or offered to it, and the resources templates own.
#[derive(Clone, Debug, Default)]
pub(crate) struct UniverseTemplates {
    pub entries: Vec<Value>,
    pub resources: Vec<Value>,
}

impl UniverseTemplates {
    fn entry(&self, name: &str) -> Option<&Value> {
        self.entries
            .iter()
            .find(|entry| entry["handle"] == name || entry["templateId"] == name)
    }

    /// The offered templates the universe links: installed, or added as a
    /// starter copy, which stays linked while the choice lasts.
    fn chosen(&self) -> impl Iterator<Item = &Value> {
        self.entries
            .iter()
            .filter(|entry| entry["mode"] == "offered" && entry["linked"] == true)
    }

    /// The offered templates the universe links, by handle, ordered.
    pub(crate) fn chosen_handles(&self) -> Vec<String> {
        let mut handles: Vec<String> = self
            .chosen()
            .filter_map(|entry| {
                entry["handle"]
                    .as_str()
                    .or(entry["templateId"].as_str())
                    .map(str::to_owned)
            })
            .collect();
        handles.sort();
        handles
    }

    /// The template that owns the resource a section's entry writes. What
    /// the universe document manages is the document's own, not a
    /// template's.
    pub(crate) fn owner(&self, section: &str, id: &str) -> Option<&str> {
        self.owned(section, id)
            .find(|resource| resource["owner"] != "document")
            .map(|resource| {
                resource["templateHandle"]
                    .as_str()
                    .or(resource["templateId"].as_str())
                    .unwrap_or_default()
            })
    }

    /// Whether the universe document manages the resource a section's
    /// entry writes.
    pub(crate) fn document_owns(&self, section: &str, id: &str) -> bool {
        self.owned(section, id)
            .any(|resource| resource["owner"] == "document")
    }

    fn owned(&self, section: &str, id: &str) -> impl Iterator<Item = &Value> {
        let kind = owned_kind(section);
        self.resources.iter().filter(move |resource| {
            kind.is_some_and(|kind| resource["kind"] == kind && resource["resourceId"] == id)
        })
    }
}

/// How a plan and a refusal name the owner of what the universe document
/// manages.
pub(crate) const DOCUMENT_OWNER: &str = "the universe document";

/// The section and step id of an entry of a plan or an apply report. A
/// vault has none: a universe document lists no vaults.
pub(crate) fn entry_key(entry: &Value) -> Option<(&'static str, String)> {
    let kind = entry["kind"].as_str()?;
    let section = OWNED_KINDS
        .iter()
        .find(|(_, candidate)| *candidate == kind)
        .map(|(section, _)| *section)?;
    let resource_id = entry["resourceId"].as_str().unwrap_or_default();
    Some((section, resource_id.to_owned()))
}

/// The steps a dry run of a universe document's put describes: one per
/// entry it would write, leave or remove, in the planner's terms. What a
/// template manages is a conflict, as it is for the CLI's own entries; what
/// depends on a removed resource is noted under the removal.
pub(crate) fn document_steps(subject: &str, plan: &Value) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    for entry in plan["entries"].as_array().into_iter().flatten() {
        let Some((section, id)) = entry_key(entry) else {
            continue;
        };
        let message = entry["message"].as_str().map(str::to_owned);
        let (action, message) = match entry["action"].as_str().unwrap_or_default() {
            "create" => (Action::Create, message),
            "update" => (Action::Update, message),
            "takeOver" => (
                Action::Update,
                Some(message.unwrap_or_else(|| {
                    "the document takes over the universe's own resource".to_owned()
                })),
            ),
            "remove" => (Action::Remove, message),
            "release" => (
                Action::Release,
                Some(message.unwrap_or_else(|| {
                    "the workspace stays, with what was written into it, as the universe's own"
                        .to_owned()
                })),
            ),
            "present" => (
                Action::Unchanged,
                Some("present; a starter document leaves it as it is".to_owned()),
            ),
            "skip" => (
                Action::Conflict,
                Some(match entry["heldByTemplate"].as_str() {
                    Some(template) => format!(
                        "template {template} manages it in this universe; leave it out of the document, or have the template drop it"
                    ),
                    None => message.unwrap_or_else(|| {
                        "held by a resource the document cannot take over".to_owned()
                    }),
                }),
            ),
            _ => (Action::Unchanged, None),
        };
        let mut step = Step::new(subject, section, id, action);
        step.message = message;
        step.document = true;
        steps.push(step);
    }
    for dependent in plan["dependents"].as_array().into_iter().flatten() {
        let removed = entry_name(&dependent["dependsOn"]);
        if let Some(step) = steps
            .iter_mut()
            .find(|step| format!("{}/{}", step.section, step.id) == removed)
        {
            step.details.push(format!(
                "{} uses it and stops working",
                entry_name(dependent)
            ));
        }
    }
    steps
}

/// The templates of a Platform universe. A universe the Platform does not
/// manage has none.
pub(crate) async fn read_universe_templates(
    target: &Target,
    universe: &str,
) -> Result<UniverseTemplates> {
    match target
        .api
        .call_platform(
            "platform/universes/templates/read",
            json!({ "universe": universe }),
        )
        .await
    {
        Ok(read) => {
            let list = |field: &str| read[field].as_array().cloned().unwrap_or_default();
            Ok(UniverseTemplates {
                entries: list("templates"),
                resources: list("resources"),
            })
        }
        Err(error) if error.kind == api::AgentApiErrorKind::NotFound => {
            Ok(UniverseTemplates::default())
        }
        Err(error) => bail!("platform/universes/templates/read: {error}"),
    }
}

/// Whether a template may own what a step of this section writes.
pub(crate) fn may_be_owned(section: &str) -> bool {
    owned_kind(section).is_some()
}

/// A document and a template never manage the same resource: an entry
/// whose id a template owns in the universe is a conflict. Returns how many
/// steps it marked.
pub(crate) fn mark_owned(steps: &mut [Step], templates: &UniverseTemplates) -> usize {
    let mut marked = 0;
    for step in steps {
        if let Some(template) = templates.owner(step.section, &step.id) {
            step.action = Action::Conflict;
            step.work = None;
            step.message = Some(format!(
                "template {template} manages it in this universe; leave it out of the document, or have the template drop it"
            ));
            marked += 1;
        }
    }
    marked
}

/// The `templates` of a universe document: the offered templates the
/// universe links, by handle or id. Its required templates are linked
/// anyway. A template that is required, or not offered, is left out with a
/// warning. What a template of the run offers is judged by its rules;
/// otherwise by what the Platform reports for the universe, and for a
/// universe that does not exist yet by the template's rules, which only a
/// connection holding `manageTemplates` reads; for anyone else the Platform
/// judges the link when it is put.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn plan_universe_templates(
    base: &ResolvedConnection,
    target: &Target,
    subject: &str,
    handle: &str,
    wanted: &[String],
    read: Option<&UniverseTemplates>,
    organization: Option<&UniverseOrganization>,
    declared: &Declared,
) -> Result<Vec<Step>> {
    let judge = |rules: &[TemplateRuleEntry]| match organization {
        Some(organization) => organization.mode_of(
            &rules
                .iter()
                .map(TemplateRuleEntry::reach)
                .collect::<Vec<_>>(),
        ),
        None => Some(VaultRuleMode::Offered),
    };
    let mut steps = Vec::new();
    let mut chosen = Vec::new();
    for name in wanted {
        let mode = match (declared.templates.get(name), read) {
            (Some(Some(rules)), _) => judge(rules),
            (_, Some(read)) => read
                .entry(name)
                .and_then(|entry| serde_json::from_value(entry["mode"].clone()).ok()),
            (_, None) if base.holds(DeploymentAction::Templates) => {
                match read_template(target, name)
                    .await
                    .with_context(|| format!("{subject}: read template {name}"))?
                {
                    TemplateRead::Found(read) => {
                        judge(&template_rule_entries(&read["template"]["rules"])?)
                    }
                    TemplateRead::NotFound => None,
                    TemplateRead::Forbidden => Some(VaultRuleMode::Offered),
                }
            }
            (_, None) => Some(VaultRuleMode::Offered),
        };
        let warning = match mode {
            Some(VaultRuleMode::Offered) => {
                chosen.push(name.clone());
                continue;
            }
            Some(VaultRuleMode::Required) => format!(
                "{name} is required for {handle} and always installed; left out of `templates`"
            ),
            None => format!("{name} is not offered to {handle}; left out of `templates`"),
        };
        steps.push(
            Step::new(subject, "universeTemplates", handle, Action::Skipped).with_message(warning),
        );
    }
    let same = |entry: &Value, name: &str| entry["handle"] == name || entry["templateId"] == name;
    let current: Vec<&Value> = read.map(|read| read.chosen().collect()).unwrap_or_default();
    let added: Vec<&String> = chosen
        .iter()
        .filter(|name| !current.iter().any(|entry| same(entry, name)))
        .collect();
    let removed: Vec<String> = current
        .iter()
        .filter(|entry| !chosen.iter().any(|name| same(entry, name)))
        .filter_map(|entry| {
            entry["handle"]
                .as_str()
                .or(entry["templateId"].as_str())
                .map(str::to_owned)
        })
        .collect();
    if added.is_empty() && removed.is_empty() {
        if read.is_some() {
            steps.push(Step::new(
                subject,
                "universeTemplates",
                handle,
                Action::Unchanged,
            ));
        }
        return Ok(steps);
    }
    // A takeover an Owner chose when linking stays with the link.
    let templates: Vec<Value> = chosen
        .iter()
        .map(|name| {
            let mut template = json!({ "template": name });
            if current
                .iter()
                .any(|entry| same(entry, name) && entry["takeOver"] == true)
            {
                template["takeOver"] = json!(true);
            }
            template
        })
        .collect();
    // A starter is copied rather than installed, and a dropped copy leaves
    // what it copied with the universe.
    let added: Vec<(&str, bool)> = added
        .into_iter()
        .map(|name| {
            let starter = read
                .and_then(|read| read.entry(name))
                .is_some_and(|entry| entry["starter"] == true);
            (name.as_str(), starter)
        })
        .collect();
    let removed: Vec<(&str, bool)> = removed
        .iter()
        .map(|name| {
            let copied = current
                .iter()
                .find(|entry| same(entry, name))
                .is_some_and(|entry| match entry["link"]["status"].as_str() {
                    Some(status) => status == "copied",
                    None => entry["starter"] == true,
                });
            (name.as_str(), copied)
        })
        .collect();
    let mut step = Step::new(
        subject,
        "universeTemplates",
        handle,
        if read.is_some() {
            Action::Update
        } else {
            Action::Create
        },
    )
    .with_message(link_message(&added, &removed));
    // Where the universe and every template it links exist, a dry run
    // shows what each link would write. The Platform answers it from the
    // templates as stored, so it is left out where a template document of
    // the run changes a listed template: its rules may offer what the
    // Platform still requires, and its content is not what the link writes.
    if let (Some(universe), Some(read)) = (target.universe_id.as_deref(), read)
        && added.iter().all(|(name, _)| read.entry(name).is_some())
        && !chosen
            .iter()
            .any(|name| declared.templates.contains_key(name))
    {
        match target
            .api
            .call_platform(
                "platform/universes/templates/put",
                json!({ "universe": universe, "templates": templates, "dryRun": true }),
            )
            .await
        {
            Ok(outcome) => step.details = describe_changes(&outcome),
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
                steps.push(step);
                return Ok(steps);
            }
            Err(error) => bail!("platform/universes/templates/put: {error}"),
        }
    }
    step.work = Some(Work::Platform(PlatformWork::PutUniverseTemplates {
        templates: json!(templates),
    }));
    steps.push(step);
    Ok(steps)
}

/// What a change of a universe's `templates` does, for its plan step: each
/// template added or dropped, and whether it is a starter copy, which
/// leaves what it copied with the universe.
fn link_message(added: &[(&str, bool)], removed: &[(&str, bool)]) -> String {
    let names = |list: &[(&str, bool)], starter: bool| {
        list.iter()
            .filter(|(_, copy)| *copy == starter)
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut message = Vec::new();
    for (list, starter, text) in [
        (added, false, "installs {}"),
        (added, true, "adds a copy of {}"),
        (removed, false, "uninstalls {}: what it manages is removed"),
        (
            removed,
            true,
            "drops {}: what it copied stays as the universe's own",
        ),
    ] {
        let names = names(list, starter);
        if !names.is_empty() {
            message.push(text.replace("{}", &names));
        }
    }
    message.join("; ")
}

/// A template written back as a document.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExportedTemplate {
    schema_version: u32,
    kind: Kind,
    handle: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<Value>,
    /// Left out when the template has no rules.
    #[serde(skip_serializing_if = "Option::is_none")]
    applies_to: Option<Vec<TemplateRuleEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vaults: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    credentials: Vec<Ordered>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_defaults: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    mcp_servers: Vec<Ordered>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    profiles: Vec<Ordered>,
    /// With their files inline as older templates stored them, or named
    /// with `from` once written to disk.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    workspaces: Vec<Ordered>,
}

/// The template with this handle or id as a document: its content as
/// stored, entries in the order they are applied, files kept in the
/// template store written under `files` and named with `from`, and its
/// rules naming organizations by handle. Applying it changes nothing.
pub(crate) async fn export_template(
    target: &Target,
    template: &str,
    files: super::export::FilesExport<'_>,
) -> Result<ExportedTemplate> {
    let view = match read_template(target, template).await? {
        TemplateRead::Found(read) => read["template"].clone(),
        TemplateRead::NotFound => bail!("template {template} does not exist"),
        TemplateRead::Forbidden => {
            bail!(
                "template {template}: exporting a template needs the manageTemplates deployment permission, which a Platform Admin holds"
            )
        }
    };
    let mut exported = exported_template(&view)?;
    super::export::export_workspace_files(
        &super::workspaces::template_store_api(&target.api),
        &mut exported.workspaces,
        files,
    )
    .await?;
    Ok(exported)
}

fn exported_template(view: &Value) -> Result<ExportedTemplate> {
    let content = &view["content"];
    let present = |field: &str| content.get(field).filter(|value| !is_empty(value)).cloned();
    let text = |field: &str| content[field].as_str().map(str::to_owned);
    let entries = |section: &str, first: &'static str| -> Vec<Ordered> {
        content[section]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| Ordered::new(first, entry.clone()))
            .collect()
    };
    let rules = template_rule_entries(&view["rules"])?;
    Ok(ExportedTemplate {
        schema_version: SCHEMA_VERSION,
        kind: Kind::Template,
        handle: view["handle"]
            .as_str()
            .context("the template has no handle")?
            .to_owned(),
        display_name: text("displayName"),
        description: text("description"),
        tags: present("tags"),
        metadata: present("metadata"),
        applies_to: (!rules.is_empty()).then_some(rules),
        vaults: present("vaults"),
        credentials: entries("credentials", "credentialId"),
        model_defaults: present("modelDefaults"),
        mcp_servers: entries("mcpServers", "serverId"),
        profiles: entries("profiles", "profileId"),
        workspaces: entries("workspaces", "workspaceId"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::document::{Document, load};

    fn template(text: &str) -> TemplateDocument {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("template.yaml");
        std::fs::write(&path, text).unwrap();
        match load(&[path]).unwrap().remove(0).document {
            Document::Template(template) => *template,
            _ => panic!("a template document"),
        }
    }

    const ANALYST: &str = "schemaVersion: 1
kind: template
handle: analyst-tools
displayName: Analyst tools
tags: [mcp, data]
metadata: { vendor: internal }
appliesTo:
  - { scope: personalOrganizations, mode: required }
  - { scope: organization, organization: data-team, mode: required, takeOver: true }
  - { scope: organization, organization: research-team, mode: offered }
credentials:
  - credentialId: tracker-token
    displayName: Issue tracker (your own token)
    audience: https://tracker.example.com
modelDefaults:
  agentRun: { providerId: anthropic, apiKind: \"anthropic:messages\", model: claude-sonnet-5-5 }
mcpServers:
  - serverId: tracker
    serverUrl: https://tracker.example.com/mcp
    defaultServerLabel: tracker
    headers:
      X-Api-Key: { type: credential, credentialId: warehouse-key, vault: analyst-keys }
profiles:
  - profileId: analyst
    displayName: Analyst
";

    #[test]
    fn a_template_is_sent_whole_in_document_order_without_defaults() {
        let document = template(ANALYST);
        let content = template_content("template analyst-tools", &document, Path::new("."))
            .unwrap()
            .0;
        assert_eq!(content["displayName"], "Analyst tools");
        assert_eq!(content["tags"], json!(["mcp", "data"]));
        assert_eq!(content["metadata"], json!({ "vendor": "internal" }));
        assert!(content.get("appliesTo").is_none(), "rules are sent apart");
        assert_eq!(
            content["modelDefaults"],
            json!({ "agentRun": { "providerId": "anthropic", "apiKind": "anthropic:messages", "model": "claude-sonnet-5-5" } })
        );
        // Checked as a universe document's entry is: header names are
        // lowercased, and what the runtime applies anyway is left out.
        let server = &content["mcpServers"][0];
        assert!(server["headers"].get("x-api-key").is_some(), "{server}");
        assert!(server.get("status").is_none(), "{server}");
        assert!(server.get("allowPrivateNetwork").is_none(), "{server}");
        assert_eq!(
            content["credentials"][0],
            json!({ "credentialId": "tracker-token", "displayName": "Issue tracker (your own token)", "audience": "https://tracker.example.com" })
        );
        // Written with or without its defaults, an entry compares equal.
        let mut stated = content.clone();
        stated["mcpServers"][0]["status"] = json!("active");
        assert!(changed_fields(&stated, &content).is_empty());
        stated["mcpServers"][0]["serverUrl"] = json!("https://other.example.com/mcp");
        stated["description"] = json!("Now described");
        assert_eq!(
            changed_fields(&stated, &content),
            ["description", "mcpServers"]
        );
        // An empty section is no section.
        let mut emptied = content.clone();
        emptied["profiles"] = json!([]);
        assert_eq!(changed_fields(&emptied, &content), ["profiles"]);
        assert!(changed_fields(&json!({ "profiles": [] }), &json!({})).is_empty());
    }

    fn universe(text: &str) -> UniverseDocument {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("universe.yaml");
        std::fs::write(&path, text).unwrap();
        match load(&[path]).unwrap().remove(0).document {
            Document::Universe(universe) => *universe,
            _ => panic!("a universe document"),
        }
    }

    #[test]
    fn a_universe_document_sends_its_managed_sections_without_secrets_and_keeps_empty_ones() {
        let document = universe(
            "schemaVersion: 1\nkind: universe\nhandle: u\nstarter: false\nproviders: []\ncredentials:\n  - { credentialId: token, secretFrom: { env: TOKEN }, expiresAtMs: 5 }\nmodelDefaults: { agentRun: null }\nmcpServers: []\n",
        );
        let content = document_content("universe u", &document, Path::new("."))
            .unwrap()
            .0;
        // A secret source and its expiry stay with the CLI; a cleared slot is
        // the CLI's to clear; an empty section manages, so it is sent.
        assert_eq!(
            content,
            json!({ "credentials": [{ "credentialId": "token" }], "modelDefaults": {}, "mcpServers": [] })
        );
        assert!(!document_differs(&content, &content));
        assert!(document_differs(&json!({}), &json!({ "mcpServers": [] })));
        let expiring = universe(
            "schemaVersion: 1\nkind: universe\nhandle: u\ncredentials:\n  - { credentialId: token, expiresAtMs: 5 }\n",
        );
        let error = format!(
            "{:#}",
            document_content("universe u", &expiring, Path::new(".")).unwrap_err()
        );
        assert!(
            error.contains("`expiresAtMs` belongs to the secret"),
            "{error}"
        );
    }

    #[test]
    fn a_document_plan_reads_as_steps_and_what_the_document_owns_is_its_own() {
        let plan = json!({
            "entries": [
                { "kind": "credential", "resourceId": "token", "action": "create" },
                { "kind": "mcpServer", "resourceId": "tracker", "action": "takeOver" },
                { "kind": "mcpServer", "resourceId": "warehouse", "action": "skip", "heldByTemplate": "base" },
                { "kind": "profile", "resourceId": "old", "action": "remove" },
                { "kind": "workspace", "resourceId": "docs", "action": "unchanged" },
                { "kind": "workspace", "resourceId": "notes", "action": "release" },
            ],
            "dependents": [
                { "kind": "profile", "resourceId": "mine", "dependsOn": { "kind": "profile", "resourceId": "old" } },
            ],
        });
        let steps = document_steps("universe u", &plan);
        let lines: Vec<String> = steps.iter().map(Step::line).collect();
        assert_eq!(
            lines,
            [
                "  create      credentials/token",
                "  update      mcpServers/tracker: the document takes over the universe's own resource",
                "  conflict    mcpServers/warehouse: template base manages it in this universe; leave it out of the document, or have the template drop it",
                "  remove      profiles/old",
                "  unchanged   workspaces/docs",
                "  release     workspaces/notes: the workspace stays, with what was written into it, as the universe's own",
            ]
        );
        assert_eq!(
            steps[3].details,
            ["profiles/mine uses it and stops working"]
        );
        assert!(steps[5].action.changes());
        let templates = UniverseTemplates {
            entries: Vec::new(),
            resources: vec![
                json!({ "kind": "mcpServer", "resourceId": "tracker", "path": "", "owner": "document", "templateId": "d", "templateHandle": DOCUMENT_OWNER }),
                json!({ "kind": "mcpServer", "resourceId": "warehouse", "path": "", "owner": "template", "templateId": "t", "templateHandle": "base" }),
            ],
        };
        assert_eq!(templates.owner("mcpServers", "tracker"), None);
        assert!(templates.document_owns("mcpServers", "tracker"));
        assert_eq!(templates.owner("mcpServers", "warehouse"), Some("base"));
        assert!(!templates.document_owns("mcpServers", "warehouse"));
    }

    #[test]
    fn a_template_never_carries_a_secret_and_never_clears_a_slot() {
        let secret = template(
            "schemaVersion: 1\nkind: template\nhandle: t\ncredentials:\n  - credentialId: token\n    secretFrom: { env: TOKEN }\n",
        );
        let error = format!(
            "{:#}",
            template_content("template t", &secret, Path::new(".")).unwrap_err()
        );
        assert!(
            error.contains("credentials/token: a template never carries a secret"),
            "{error}"
        );
        assert!(error.contains("nothing was sent"), "{error}");
        let expiring = template(
            "schemaVersion: 1\nkind: template\nhandle: t\ncredentials:\n  - { credentialId: token, expiresAtMs: 5 }\n",
        );
        let error = format!(
            "{:#}",
            template_content("template t", &expiring, Path::new(".")).unwrap_err()
        );
        assert!(
            error.contains("credentials/token: a template never sets `expiresAtMs`"),
            "{error}"
        );
        let cleared = template(
            "schemaVersion: 1\nkind: template\nhandle: t\nmodelDefaults: { agentRun: null }\n",
        );
        let error = format!(
            "{:#}",
            template_content("template t", &cleared, Path::new(".")).unwrap_err()
        );
        assert!(error.contains("never clears a slot"), "{error}");
        // Entries are checked as a universe document's are.
        let unknown = template(
            "schemaVersion: 1\nkind: template\nhandle: t\nmcpServers:\n  - { serverId: a, serverUrl: \"https://a.example.com\", defaultServerLabel: a, serverURL: typo }\n",
        );
        let error = format!(
            "{:#}",
            template_content("template t", &unknown, Path::new(".")).unwrap_err()
        );
        assert!(error.contains("unknown field `serverURL`"), "{error}");
    }

    #[test]
    fn a_template_is_bounded() {
        let many: String = (0..201)
            .map(|index| format!("  - {{ credentialId: c{index} }}\n"))
            .collect();
        let document = template(&format!(
            "schemaVersion: 1\nkind: template\nhandle: t\ncredentials:\n{many}"
        ));
        let error = format!(
            "{:#}",
            template_content("template t", &document, Path::new(".")).unwrap_err()
        );
        assert!(error.contains("at most 200"), "{error}");
    }

    #[test]
    fn exported_rules_name_organizations_by_handle_and_state_takeover_only_when_set() {
        let views = json!([
            { "scope": "organization", "organizationId": "org-r", "organizationHandle": "research", "mode": "offered", "takeOver": false, "starter": true },
            { "scope": "personalOrganizations", "organizationId": null, "organizationHandle": null, "mode": "required", "takeOver": false, "starter": false },
            { "scope": "organization", "organizationId": "org-d", "organizationHandle": "data-team", "mode": "required", "takeOver": true, "starter": false },
        ]);
        let rules = template_rule_entries(&views).unwrap();
        assert_eq!(
            serde_json::to_value(&rules).unwrap(),
            json!([
                { "scope": "organization", "organization": "data-team", "mode": "required", "takeOver": true },
                { "scope": "organization", "organization": "research", "mode": "offered", "starter": true },
                { "scope": "personalOrganizations", "mode": "required" },
            ])
        );
        // A rule switched to or from starter is a change of the rules.
        assert_ne!(
            stored_rule_key(&views[0]),
            stored_rule_key(
                &json!({ "scope": "organization", "organizationId": "org-r", "mode": "offered", "takeOver": false, "starter": false })
            )
        );
    }

    #[test]
    fn a_template_sends_its_vaults_and_names_its_workspace_files_by_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join("skills/review")).unwrap();
        std::fs::write(
            directory.path().join("skills/review/SKILL.md"),
            "# Review\n",
        )
        .unwrap();
        let path = directory.path().join("template.yaml");
        std::fs::write(
            &path,
            "schemaVersion: 1\nkind: template\nhandle: acme\nvaults: [analyst-keys]\nworkspaces:\n  - workspaceId: acme-skills\n    contents: managed\n    files:\n      - { path: .agents/skills/review, from: skills/review }\n      - { path: .agents/prompts/style.md, content: Plain English. }\n  - workspaceId: team-docs\n",
        )
        .unwrap();
        let loaded = load(&[path]).unwrap().remove(0);
        let Document::Template(document) = &loaded.document else {
            panic!("a template document");
        };
        let (content, snapshots) =
            template_content("template acme", document, loaded.directory()).unwrap();
        assert_eq!(content["vaults"], json!(["analyst-keys"]));
        let [snapshot] = snapshots.as_slice() else {
            panic!("one workspace has files");
        };
        assert_eq!(snapshot.manifest.totals.files, 2);
        assert_eq!(
            content["workspaces"],
            json!([
                { "workspaceId": "acme-skills", "contents": "managed", "snapshotRef": snapshot.snapshot_ref },
                { "workspaceId": "team-docs" },
            ])
        );
        // A changed file is a changed template.
        std::fs::write(
            directory.path().join("skills/review/SKILL.md"),
            "# Review v2\n",
        )
        .unwrap();
        let (changed, _) = template_content("template acme", document, loaded.directory()).unwrap();
        assert_eq!(changed_fields(&content, &changed), ["workspaces"]);
        // Each workspace counts as an entry, whatever files it has.
        let many: String = (0..200)
            .map(|index| {
                format!("  - {{ workspaceId: w{index}, files: [{{ path: a, content: a }}, {{ path: b, content: b }}] }}\n")
            })
            .collect();
        let bounded = template(&format!(
            "schemaVersion: 1\nkind: template\nhandle: t\nworkspaces:\n{many}  - {{ workspaceId: last }}\n"
        ));
        let error = format!(
            "{:#}",
            template_content("template t", &bounded, Path::new(".")).unwrap_err()
        );
        assert!(error.contains("201 entries"), "{error}");
    }

    #[test]
    fn an_exported_template_keeps_its_vaults_workspaces_and_starter_rules() {
        let view = json!({
            "handle": "acme",
            "content": {
                "vaults": ["analyst-keys"],
                "workspaces": [
                    { "workspaceId": "acme-skills", "contents": "managed", "files": [
                        { "path": "logo.bin", "contentBase64": "/wAB" },
                    ]},
                    { "workspaceId": "notes", "files": [{ "path": "README.md", "content": "seed" }] },
                ],
            },
            "rules": [{ "scope": "deployment", "organizationId": null, "organizationHandle": null, "mode": "offered", "takeOver": false, "starter": true }],
        });
        let exported = exported_template(&view).unwrap();
        let text = super::super::document::Format::Yaml
            .render(&exported)
            .unwrap();
        let reloaded = template(&text);
        assert_eq!(reloaded.applies_to.as_ref().unwrap()[0].starter, Some(true));
        // Files an older template stored inline are exported inline, and go
        // up as snapshots when the document is applied again.
        let (mut content, snapshots) =
            template_content("template acme", &reloaded, Path::new(".")).unwrap();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(
            content["workspaces"],
            json!([
                { "workspaceId": "acme-skills", "contents": "managed", "snapshotRef": snapshots[0].snapshot_ref },
                { "workspaceId": "notes", "snapshotRef": snapshots[1].snapshot_ref },
            ])
        );
        content["workspaces"] = view["content"]["workspaces"].clone();
        assert_eq!(content, view["content"]);
    }

    #[test]
    fn a_workspace_a_template_owns_is_a_conflict_by_its_id() {
        let templates = UniverseTemplates {
            entries: Vec::new(),
            resources: vec![json!({
                "kind": "workspace", "resourceId": "acme-skills", "contents": "managed",
                "owner": "template", "templateId": "t-1", "templateHandle": "acme",
            })],
        };
        assert_eq!(templates.owner("workspaces", "acme-skills"), Some("acme"));
        assert_eq!(templates.owner("workspaces", "other"), None);
        assert_eq!(templates.owner("profiles", "acme-skills"), None);
        assert_eq!(
            entry_key(&json!({ "kind": "workspace", "resourceId": "acme-skills" })),
            Some(("workspaces", "acme-skills".to_owned()))
        );
    }

    #[test]
    fn an_exported_template_loads_as_the_document_it_came_from() {
        let document = template(ANALYST);
        let content = template_content("template analyst-tools", &document, Path::new("."))
            .unwrap()
            .0;
        let view = json!({
            "id": "t-1", "handle": "analyst-tools", "content": content,
            "rules": [{ "scope": "personalOrganizations", "organizationId": null, "organizationHandle": null, "mode": "required", "takeOver": false }],
        });
        let exported = exported_template(&view).unwrap();
        let text = super::super::document::Format::Yaml
            .render(&exported)
            .unwrap();
        assert!(text.contains("- serverId: tracker\n"), "{text}");
        let reloaded = template(&text);
        assert_eq!(
            template_content("template analyst-tools", &reloaded, Path::new("."))
                .unwrap()
                .0,
            content
        );
        assert_eq!(reloaded.applies_to.map(|rules| rules.len()), Some(1));
        // A template without rules is exported without `appliesTo`.
        let bare =
            exported_template(&json!({ "handle": "bare", "content": {}, "rules": [] })).unwrap();
        let bare = serde_json::to_value(&bare).unwrap();
        assert_eq!(
            bare,
            json!({ "schemaVersion": 1, "kind": "template", "handle": "bare" })
        );
    }

    #[test]
    fn a_starter_added_or_dropped_reads_as_a_copy_not_an_install() {
        assert_eq!(
            link_message(&[("runbooks", false)], &[("old-tools", false)]),
            "installs runbooks; uninstalls old-tools: what it manages is removed"
        );
        assert_eq!(
            link_message(
                &[("starter-kit", true), ("runbooks", false)],
                &[("welcome", true), ("old-tools", false)]
            ),
            "installs runbooks; adds a copy of starter-kit; uninstalls old-tools: what it manages is removed; drops welcome: what it copied stays as the universe's own"
        );
        assert_eq!(
            link_message(&[], &[("a", true), ("b", true)]),
            "drops a, b: what it copied stays as the universe's own"
        );
    }

    #[test]
    fn a_plan_reads_as_a_line_per_universe_it_changes() {
        let outcome = json!({
            "changes": [
                { "universeId": "u1", "handle": "research", "link": "added", "missingVaults": ["analyst-keys"], "entries": [
                    { "kind": "mcpServer", "resourceId": "warehouse", "action": "create" },
                    { "kind": "mcpServer", "resourceId": "tracker", "action": "skip", "heldByTemplate": null },
                    { "kind": "profile", "resourceId": "analyst", "action": "skip", "heldByTemplate": "other-tools" },
                    { "kind": "credential", "resourceId": "token", "action": "unchanged" },
                ]},
                { "universeId": "u2", "handle": "quiet", "link": "kept", "missingVaults": [], "entries": [
                    { "kind": "modelDefault", "resourceId": "agentRun", "action": "unchanged" },
                ]},
                { "universeId": "u3", "handle": "gone", "link": "removed", "missingVaults": [], "entries": [] },
                { "universeId": "u4", "handle": "data", "link": "kept", "missingVaults": [], "entries": [
                    { "kind": "modelDefault", "resourceId": "agentRun", "action": "takeOver" },
                    { "kind": "profile", "resourceId": "old", "action": "remove" },
                    { "kind": "vault", "resourceId": "analyst-keys", "action": "attach" },
                    { "kind": "vault", "resourceId": "elsewhere", "action": "skip" },
                    { "kind": "workspace", "resourceId": "acme-skills", "action": "update" },
                    { "kind": "workspace", "resourceId": "notes", "action": "release" },
                ], "dependents": [
                    { "kind": "profile", "resourceId": "mine", "dependsOn": { "kind": "profile", "resourceId": "old" } },
                ]},
                { "universeId": "u5", "handle": "personal", "link": "copied", "missingVaults": [], "entries": [
                    { "kind": "profile", "resourceId": "analyst", "action": "create" },
                    { "kind": "modelDefault", "resourceId": "agentRun", "action": "present" },
                ]},
                { "universeId": "u6", "handle": "copied-earlier", "link": "copied", "missingVaults": [], "entries": [] },
                { "universeId": "u7", "handle": "kept-copies", "link": "unlinked", "missingVaults": [], "entries": [] },
            ],
            "truncated": true,
            "universeCount": 9,
        });
        assert_eq!(
            describe_changes(&outcome),
            [
                "research: installed, create mcpServers/warehouse, skip mcpServers/tracker (held by a resource no template owns), skip profiles/analyst (held by template other-tools), lacks shared vaults analyst-keys",
                "gone: uninstalled, what it manages is removed",
                "data: take over modelDefaults/agentRun, remove profiles/old, attach vaults/analyst-keys, skip vaults/elsewhere (not offered to this universe by the vault's rules), update workspaces/acme-skills, release workspaces/notes, which stays as the universe's own, profiles/mine uses profiles/old, which is removed",
                "personal: copied, the copies are the universe's own, create profiles/analyst, leave modelDefaults/agentRun, which is present",
                "kept-copies: unlinked, what it added stays as the universe's own",
                "the Platform described 7 of the 9 universes the change reaches",
            ]
        );
        let many: Vec<Value> = (0..23)
            .map(|index| json!({ "handle": format!("u{index}"), "link": "added", "entries": [] }))
            .collect();
        let lines = describe_changes(&json!({ "changes": many }));
        assert_eq!(lines.len(), 21);
        assert_eq!(lines[20], "and 3 more universes");
    }

    #[test]
    fn an_entry_a_template_owns_is_a_conflict_whatever_the_document_says() {
        let templates = UniverseTemplates {
            entries: vec![
                json!({ "templateId": "t-1", "handle": "analyst-tools", "mode": "offered", "linked": true, "takeOver": false }),
                json!({ "templateId": "t-2", "handle": "runbooks", "mode": "offered", "linked": false, "takeOver": false }),
                json!({ "templateId": "t-3", "handle": "base", "mode": "required", "linked": true, "takeOver": false }),
            ],
            resources: vec![
                json!({ "kind": "mcpServer", "resourceId": "warehouse", "path": "", "templateId": "t-1", "templateHandle": "analyst-tools" }),
                json!({ "kind": "modelDefault", "resourceId": "agentRun", "path": "", "templateId": "t-3", "templateHandle": "base" }),
            ],
        };
        assert_eq!(templates.chosen_handles(), ["analyst-tools"]);
        let mut steps = vec![
            Step::new("universe u", "mcpServers", "warehouse", Action::Unchanged),
            Step::new("universe u", "mcpServers", "other", Action::Create),
            Step::new("universe u", "modelDefaults", "agentRun", Action::Update),
            Step::new("universe u", "profiles", "warehouse", Action::Update),
        ];
        assert_eq!(mark_owned(&mut steps, &templates), 2);
        let actions: Vec<Action> = steps.iter().map(|step| step.action).collect();
        assert_eq!(
            actions,
            [
                Action::Conflict,
                Action::Create,
                Action::Conflict,
                Action::Update
            ]
        );
        assert!(
            steps[2]
                .message
                .as_deref()
                .unwrap()
                .starts_with("template base manages it")
        );
    }
}
