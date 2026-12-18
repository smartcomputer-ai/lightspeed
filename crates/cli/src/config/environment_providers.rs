//! Deployment environment providers in configuration documents.
//!
//! A `kind: environmentProvider` document registers a provider with the
//! runtime (through Platform, over the Platform's deployment proxy) and,
//! through Platform, states the rules that decide which universes reach it.
//! A universe document's `environmentProviders` names the offered providers
//! its universe chooses; a provider a rule requires is attached whatever the
//! universe chooses. Over a direct runtime connection there are no rules or
//! choices, and a universe document's list stays the universe's bindings.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::document::{
    EnvironmentProviderDocument, LoadedDocument, ProviderRuleEntry, VaultRuleMode, VaultRuleScope,
};
use super::plan::{Action, Step, Work};
use super::platform::{Declared, PlatformWork, call, lacks};
use super::resources::Target;
use crate::api_client::HttpAgentApi;
use crate::connection::{DeploymentAction, ResolvedConnection};

/// The section of a universe document's provider choices through Platform.
pub(crate) const UNIVERSE_SECTION: &str = "environmentProviders";

/// What the Platform refuses as a conflict rather than a failure: a rule or
/// choice it cannot keep.
fn refused(kind: &api::AgentApiErrorKind) -> bool {
    matches!(
        kind,
        api::AgentApiErrorKind::Conflict
            | api::AgentApiErrorKind::Rejected
            | api::AgentApiErrorKind::InvalidRequest
    )
}

/// The provider with this id as the runtime reports it, or `None`.
pub(crate) async fn read_provider(
    base: &ResolvedConnection,
    provider_id: &str,
) -> Result<Option<Value>> {
    match HttpAgentApi::with_connection(base.clone())
        .request::<Value, Value>(
            "deployment/environment-providers/read",
            json!({ "providerId": provider_id }),
        )
        .await
    {
        Ok(read) => Ok(Some(read["provider"].clone())),
        Err(error) if error.kind == api::AgentApiErrorKind::NotFound => Ok(None),
        Err(error) => bail!("read environment provider {provider_id}: {error}"),
    }
}

/// Phases 1 to 3 for an environment provider document: its steps, and the
/// deployment they address.
pub(crate) async fn plan_environment_provider(
    base: &ResolvedConnection,
    loaded: &LoadedDocument,
    document: &EnvironmentProviderDocument,
    declared: &Declared,
) -> Result<(Vec<Step>, Target)> {
    let subject = loaded.subject();
    let provider_id = document.provider_id.as_str();
    if document.applies_to.is_some() {
        anyhow::ensure!(
            base.is_platform(),
            "{subject}: `appliesTo` needs a Platform connection; a runtime has no rules"
        );
    }
    let target = Target::new(HttpAgentApi::with_connection(base.clone()), None, true);
    if base.is_platform() && !base.holds(DeploymentAction::Deployment) {
        let step = Step::new(
            &subject,
            "environmentProvider",
            provider_id,
            Action::Conflict,
        )
        .with_message(lacks(
            base,
            DeploymentAction::Deployment,
            "an environment provider",
        ));
        return Ok((vec![step], target));
    }
    // The credential is read before anything is, so a missing one fails
    // the document at once.
    let credential = document
        .credential_from
        .as_ref()
        .map(|source| {
            source
                .resolve(loaded.directory())
                .with_context(|| format!("{subject}: credentialFrom ({})", source.describe()))
        })
        .transpose()?;
    let current = read_provider(base, provider_id).await?;
    let mut steps = Vec::new();
    if document.registers() {
        steps.push(plan_registration(
            &subject,
            document,
            current.as_ref(),
            credential,
        )?);
    } else if current.is_none() {
        steps.push(
            Step::new(&subject, "environmentProvider", provider_id, Action::Conflict).with_message(
                format!(
                    "environment provider {provider_id} is not registered; give its controllerEndpoint to register it"
                ),
            ),
        );
        return Ok((steps, target));
    }
    if let Some(rules) = &document.applies_to {
        steps.extend(
            plan_rules(
                &target,
                &subject,
                provider_id,
                current.is_some(),
                rules,
                declared,
            )
            .await
            .with_context(|| format!("{subject}: read appliesTo"))?,
        );
    }
    Ok((steps, target))
}

/// The step of a provider's registration. A field the document leaves out
/// keeps its stored value. The credential is never read back: it is sent
/// when the provider is registered, has none yet, or its other settings
/// change.
fn plan_registration(
    subject: &str,
    document: &EnvironmentProviderDocument,
    current: Option<&Value>,
    credential: Option<String>,
) -> Result<Step> {
    let provider_id = document.provider_id.as_str();
    let Some(current) = current else {
        let Some(controller_endpoint) = &document.controller_endpoint else {
            return Ok(
                Step::new(subject, "environmentProvider", provider_id, Action::Conflict)
                    .with_message(format!(
                        "environment provider {provider_id} is not registered; give its controllerEndpoint to register it"
                    )),
            );
        };
        let mut params = json!({
            "providerId": provider_id,
            "controllerEndpoint": controller_endpoint,
        });
        if let Some(display_name) = &document.display_name {
            params["displayName"] = json!(display_name);
        }
        if let Some(base) = &document.data_route_base {
            params["dataRouteBase"] = json!(base);
        }
        let mut step = Step::new(subject, "environmentProvider", provider_id, Action::Create);
        if let Some(credential) = credential {
            params["credential"] = json!(credential);
            step.secret_replaced = true;
        }
        step.work = Some(Work::PutEnvironmentProvider { params });
        return Ok(step);
    };
    let mut fields = Vec::new();
    let mut params = json!({ "providerId": provider_id });
    for (field, wanted) in [
        ("displayName", &document.display_name),
        ("controllerEndpoint", &document.controller_endpoint),
        ("dataRouteBase", &document.data_route_base),
    ] {
        let stored = current.get(field).filter(|value| !value.is_null());
        let value = match wanted {
            Some(wanted) => {
                if stored.and_then(Value::as_str) != Some(wanted.as_str()) {
                    fields.push(field.to_owned());
                }
                Some(json!(wanted))
            }
            None => stored.cloned(),
        };
        if let Some(value) = value {
            params[field] = value;
        }
    }
    let sends_credential =
        credential.is_some() && (!fields.is_empty() || current["hasCredential"] != json!(true));
    let mut step = Step::new(
        subject,
        "environmentProvider",
        provider_id,
        if fields.is_empty() && !sends_credential {
            Action::Unchanged
        } else {
            Action::Update
        },
    );
    if step.action == Action::Unchanged {
        return Ok(step);
    }
    if sends_credential && let Some(credential) = credential {
        params["credential"] = json!(credential);
        step.secret_replaced = true;
    }
    anyhow::ensure!(
        params.get("controllerEndpoint").is_some(),
        "{subject}: the runtime reported no controllerEndpoint"
    );
    step.fields = fields;
    step.work = Some(Work::PutEnvironmentProvider { params });
    Ok(step)
}

/// One rule as the Platform stores it, for comparison: the organization by
/// id.
type RuleKey = (VaultRuleScope, Option<String>, VaultRuleMode);

fn stored_rule_key(view: &Value) -> Option<RuleKey> {
    Some((
        serde_json::from_value(view["scope"].clone()).ok()?,
        view["organizationId"].as_str().map(str::to_owned),
        serde_json::from_value(view["mode"].clone()).ok()?,
    ))
}

/// The step of a provider document's `appliesTo`, which replaces every rule
/// of the provider. A rule naming an organization that neither exists nor
/// is declared by the run is left out with a warning. Where the provider
/// exists, a dry run shows which universes gain or lose it, and a change the
/// Platform refuses is a conflict before anything is written.
async fn plan_rules(
    target: &Target,
    subject: &str,
    provider_id: &str,
    exists: bool,
    wanted: &[ProviderRuleEntry],
    declared: &Declared,
) -> Result<Vec<Step>> {
    let current: Vec<Value> = if exists {
        call(
            target,
            "platform/environment-providers/rules/read",
            json!({ "providerId": provider_id }),
        )
        .await?["rules"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut organization_ids: BTreeMap<String, String> = BTreeMap::new();
    let mut learn = |id: Option<&str>, handle: Option<&str>| {
        if let Some(id) = id {
            organization_ids.insert(id.to_owned(), id.to_owned());
            if let Some(handle) = handle {
                organization_ids.insert(handle.to_owned(), id.to_owned());
            }
        }
    };
    for rule in &current {
        learn(
            rule["organizationId"].as_str(),
            rule["organizationHandle"].as_str(),
        );
    }
    if wanted.iter().any(|rule| rule.organization.is_some()) {
        let listed = call(target, "platform/organizations/list", json!({})).await?;
        for organization in listed["organizations"].as_array().into_iter().flatten() {
            learn(organization["id"].as_str(), organization["handle"].as_str());
        }
    }
    let mut steps = Vec::new();
    let mut kept: Vec<(&ProviderRuleEntry, Option<String>)> = Vec::new();
    for rule in wanted {
        let id = match &rule.organization {
            None => None,
            Some(name) => match declared.rule_organization(name, &organization_ids) {
                Some(id) => Some(id.clone()),
                None if declared.organizations.contains(name) => None,
                None => {
                    steps.push(
                        Step::new(subject, "appliesTo", provider_id, Action::Skipped).with_message(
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
                Step::new(subject, "appliesTo", provider_id, Action::Conflict).with_message(
                    format!(
                        "organizations {} and {} are the same organization; a provider has one rule per organization",
                        earlier.organization.as_deref().unwrap_or_default(),
                        rule.organization.as_deref().unwrap_or_default(),
                    ),
                ),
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
        .map(|(rule, id)| (rule.scope, id.clone(), rule.mode))
        .collect();
    let current_keys: Option<BTreeSet<RuleKey>> = current.iter().map(stored_rule_key).collect();
    if !created_organization && current_keys.as_ref() == Some(&wanted_keys) {
        steps.push(Step::new(
            subject,
            "appliesTo",
            provider_id,
            Action::Unchanged,
        ));
        return Ok(steps);
    }
    let mut step = Step::new(
        subject,
        "appliesTo",
        provider_id,
        if current.is_empty() {
            Action::Create
        } else {
            Action::Update
        },
    );
    if exists {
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
                "platform/environment-providers/rules/put",
                json!({ "providerId": provider_id, "rules": existing, "dryRun": true }),
            )
            .await
        {
            Ok(outcome) => {
                step.message = Some(describe_changes(provider_id, &outcome["changes"]));
            }
            Err(error) if refused(&error.kind) => {
                step.action = Action::Conflict;
                step.message = Some(error.message);
                steps.push(step);
                return Ok(steps);
            }
            Err(error) => bail!("platform/environment-providers/rules/put: {error}"),
        }
    }
    let rules: Vec<&ProviderRuleEntry> = kept.iter().map(|(rule, _)| *rule).collect();
    step.work = Some(Work::Platform(PlatformWork::PutEnvironmentProviderRules {
        provider_id: provider_id.to_owned(),
        rules: serde_json::to_value(rules)?,
    }));
    steps.push(step);
    Ok(steps)
}

/// An incomplete inventory must not look like a known zero in a revocation preview.
fn impact(changes: &Value) -> String {
    let total: Option<u64> = changes
        .as_array()
        .into_iter()
        .flatten()
        .filter(|change| {
            let after = change["after"].as_array();
            change["before"].as_array().is_some_and(|ids| {
                ids.iter()
                    .any(|id| !after.is_some_and(|next| next.contains(id)))
            })
        })
        .map(|change| change["affectedEnvironments"].as_u64())
        .sum();
    match total {
        None => " (affected environment count unavailable)".into(),
        Some(0) => String::new(),
        Some(1) => " (1 environment affected)".into(),
        Some(count) => format!(" ({count} environments affected)"),
    }
}

/// What a change of rules or choices does to the universes a dry run
/// reports: `attaches to a, b; detaches from c`, with how many environments
/// a detach leaves without their provider where the Platform knows.
fn describe_changes(provider_id: &str, changes: &Value) -> String {
    let (mut attaches, mut detaches) = (Vec::new(), Vec::new());
    for change in changes.as_array().into_iter().flatten() {
        let holds = |side: &str| {
            change[side]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|id| id == provider_id))
        };
        let name = change["handle"]
            .as_str()
            .or(change["universeId"].as_str())
            .unwrap_or_default()
            .to_owned();
        match (holds("before"), holds("after")) {
            (false, true) => attaches.push(name),
            (true, false) => {
                detaches.push(name);
            }
            _ => {}
        }
    }
    let mut parts = Vec::new();
    if !attaches.is_empty() {
        parts.push(format!("attaches to {}", some_names(&attaches)));
    }
    if !detaches.is_empty() {
        let mut part = format!("detaches from {}", some_names(&detaches));
        part.push_str(&impact(changes));
        parts.push(part);
    }
    if parts.is_empty() {
        "changes no universe's providers".to_owned()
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

/// The `environmentProviders` of a universe document through Platform: the
/// offered providers the universe chooses. A provider a rule requires is
/// attached anyway and left out with a warning. A provider that is not
/// offered to the universe is a conflict, so a mistyped id never drops the
/// choice it was meant to keep — unless a provider document of the run
/// states rules, which the Platform judges when the choice is put.
pub(crate) async fn plan_universe_choices(
    target: &Target,
    subject: &str,
    handle: &str,
    wanted: &[String],
    declared: &Declared,
) -> Result<Vec<Step>> {
    let mut steps = Vec::new();
    let entries: Vec<Value> = match target.universe_id.as_deref() {
        Some(universe) => call(
            target,
            "platform/universes/environment-providers/read",
            json!({ "universe": universe }),
        )
        .await?["providers"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let entry = |id: &str| entries.iter().find(|entry| entry["providerId"] == id);
    let ruled_by_run = |id: &str| matches!(declared.environment_providers.get(id), Some(Some(_)));
    let mut chosen: Vec<String> = Vec::new();
    let mut unoffered = Vec::new();
    for id in wanted {
        match entry(id).map(|entry| entry["mode"].as_str()) {
            Some(Some("required")) => steps.push(
                Step::new(subject, UNIVERSE_SECTION, id, Action::Skipped).with_message(format!(
                    "{id} is required for {handle} and always attached; left out of `environmentProviders`"
                )),
            ),
            Some(_) => chosen.push(id.clone()),
            // A universe that does not exist yet, or a provider whose rules
            // the run changes: the Platform judges the choice when it is put.
            None if target.universe_id.is_none() || ruled_by_run(id) => chosen.push(id.clone()),
            None => unoffered.push(id.clone()),
        }
    }
    if !unoffered.is_empty() {
        steps.push(
            Step::new(subject, UNIVERSE_SECTION, handle, Action::Conflict).with_message(format!(
                "{} {} not offered to {handle}; check the provider ids, or have a Platform Admin offer them",
                unoffered.join(", "),
                if unoffered.len() == 1 { "is" } else { "are" },
            )),
        );
        return Ok(steps);
    }
    let current: BTreeSet<&str> = entries
        .iter()
        .filter(|entry| entry["chosen"] == json!(true) && entry["mode"] == json!("offered"))
        .filter_map(|entry| entry["providerId"].as_str())
        .collect();
    let next: BTreeSet<&str> = chosen.iter().map(String::as_str).collect();
    if current == next {
        steps.push(Step::new(
            subject,
            UNIVERSE_SECTION,
            handle,
            Action::Unchanged,
        ));
        return Ok(steps);
    }
    let mut step = Step::new(
        subject,
        UNIVERSE_SECTION,
        handle,
        if target.universe_id.is_none() {
            Action::Create
        } else {
            Action::Update
        },
    );
    let added: Vec<String> = next
        .difference(&current)
        .map(|id| (*id).to_owned())
        .collect();
    let removed: Vec<String> = current
        .difference(&next)
        .map(|id| (*id).to_owned())
        .collect();
    let mut parts = Vec::new();
    if !added.is_empty() {
        parts.push(format!("chooses {}", added.join(", ")));
    }
    if !removed.is_empty() {
        parts.push(format!("stops using {}", removed.join(", ")));
    }
    step.message = Some(parts.join("; "));
    if let Some(universe) = target.universe_id.as_deref()
        && !chosen.iter().any(|id| entry(id).is_none())
    {
        match target
            .api
            .call_platform(
                "platform/universes/environment-providers/put",
                json!({ "universe": universe, "providerIds": chosen, "dryRun": true }),
            )
            .await
        {
            Ok(outcome) => {
                if let Some(message) = &mut step.message {
                    message.push_str(&impact(&outcome["changes"]));
                }
            }
            Err(error) if refused(&error.kind) => {
                step.action = Action::Conflict;
                step.message = Some(error.message);
                steps.push(step);
                return Ok(steps);
            }
            Err(error) => bail!("platform/universes/environment-providers/put: {error}"),
        }
    }
    step.work = Some(Work::Platform(
        PlatformWork::PutUniverseEnvironmentProviders {
            provider_ids: chosen,
        },
    ));
    steps.push(step);
    Ok(steps)
}

/// The provider ids a universe document's `environmentProviders` names.
pub(crate) fn wanted_ids(entries: &[Value]) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for entry in entries {
        let id = entry["providerId"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .context("environmentProviders: every entry names a providerId")?;
        anyhow::ensure!(
            !ids.iter().any(|seen| seen == id),
            "environmentProviders lists {id} twice"
        );
        ids.push(id.to_owned());
    }
    Ok(ids)
}

/// Export the provider with this id as a document: its registration, a
/// placeholder source where it has a credential, and through Platform its
/// rules.
pub(crate) async fn export(
    base: &ResolvedConnection,
    provider_id: &str,
) -> Result<EnvironmentProviderDocument> {
    let view = read_provider(base, provider_id)
        .await?
        .with_context(|| format!("environment provider {provider_id} does not exist"))?;
    let text = |field: &str| view[field].as_str().map(str::to_owned);
    let mut document = EnvironmentProviderDocument {
        schema_version: super::document::SCHEMA_VERSION,
        kind: super::document::Kind::EnvironmentProvider,
        provider_id: provider_id.to_owned(),
        display_name: text("displayName"),
        controller_endpoint: text("controllerEndpoint"),
        data_route_base: text("dataRouteBase"),
        credential_from: (view["hasCredential"] == json!(true))
            .then(|| super::document::placeholder_source(&format!("{provider_id}-credential"))),
        applies_to: None,
    };
    if base.is_platform() {
        let target = Target::new(HttpAgentApi::with_connection(base.clone()), None, true);
        let read = call(
            &target,
            "platform/environment-providers/rules/read",
            json!({ "providerId": provider_id }),
        )
        .await
        .context("read appliesTo")?;
        let rules: Vec<ProviderRuleEntry> = rule_entries(&read["rules"])
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<_, _>>()?;
        document.applies_to = (!rules.is_empty()).then_some(rules);
    }
    Ok(document)
}

/// The offered providers a Platform universe chose, as a universe document
/// lists them. Its required providers follow the providers' rules.
pub(crate) async fn chosen(target: &Target, universe_id: &str) -> Result<Vec<String>> {
    let read = call(
        target,
        "platform/universes/environment-providers/read",
        json!({ "universe": universe_id }),
    )
    .await?;
    Ok(read["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["chosen"] == json!(true) && entry["mode"] == json!("offered"))
        .filter_map(|entry| entry["providerId"].as_str().map(str::to_owned))
        .collect())
}

/// Carry out a Platform step of this module.
pub(crate) async fn run(target: &Target, work: PlatformWork) -> Result<()> {
    match work {
        PlatformWork::PutEnvironmentProviderRules { provider_id, rules } => {
            call(
                target,
                "platform/environment-providers/rules/put",
                json!({ "providerId": provider_id, "rules": rules }),
            )
            .await?;
        }
        PlatformWork::PutUniverseEnvironmentProviders { provider_ids } => {
            let universe = target
                .universe_id
                .as_deref()
                .context("the universe does not exist")?;
            call(
                target,
                "platform/universes/environment-providers/put",
                json!({ "universe": universe, "providerIds": provider_ids }),
            )
            .await?;
        }
        _ => unreachable!("not an environment provider step"),
    }
    Ok(())
}

/// A provider's rules as a document states them: an organization by handle
/// where the Platform names one.
pub(crate) fn rule_entries(rules: &Value) -> Vec<Value> {
    rules
        .as_array()
        .into_iter()
        .flatten()
        .map(|rule| {
            let mut entry = json!({ "scope": rule["scope"], "mode": rule["mode"] });
            if let Some(organization) = rule["organizationHandle"]
                .as_str()
                .or(rule["organizationId"].as_str())
            {
                entry["organization"] = json!(organization);
            }
            entry
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_inventory_never_understates_revocation_impact() {
        let changes = json!([{"before":["gpu"],"after":[],"affectedEnvironments": 3}, {"before":["gpu"],"after":[],"affectedEnvironments": null}]);
        assert_eq!(
            impact(&changes),
            " (affected environment count unavailable)"
        );
    }

    #[test]
    fn describes_attaches_and_detaches_with_affected_environments() {
        let changes = json!([
            { "universeId": "u1", "handle": "alpha", "before": [], "after": ["gpu"], "affectedEnvironments": null },
            { "universeId": "u2", "handle": "beta", "before": ["gpu"], "after": [], "affectedEnvironments": 3 },
            { "universeId": "u3", "handle": "gamma", "before": ["cpu"], "after": ["cpu"], "affectedEnvironments": 0 },
        ]);
        assert_eq!(
            describe_changes("gpu", &changes),
            "attaches to alpha; detaches from beta (3 environments affected)"
        );
        assert_eq!(
            describe_changes("gpu", &json!([])),
            "changes no universe's providers"
        );
    }

    #[test]
    fn rule_entries_name_organizations_by_handle() {
        let rules = json!([
            { "providerId": "gpu", "scope": "deployment", "organizationId": null, "organizationHandle": null, "mode": "offered" },
            { "providerId": "gpu", "scope": "organization", "organizationId": "o1", "organizationHandle": "acme", "mode": "required" },
        ]);
        assert_eq!(
            rule_entries(&rules),
            vec![
                json!({ "scope": "deployment", "mode": "offered" }),
                json!({ "scope": "organization", "organization": "acme", "mode": "required" }),
            ]
        );
    }

    #[test]
    fn wanted_ids_refuse_duplicates_and_missing_ids() {
        assert_eq!(
            wanted_ids(&[json!({ "providerId": "a" }), json!({ "providerId": "b" })]).unwrap(),
            vec!["a", "b"]
        );
        assert!(wanted_ids(&[json!({ "providerId": "a" }), json!({ "providerId": "a" })]).is_err());
        assert!(wanted_ids(&[json!({})]).is_err());
    }
}
