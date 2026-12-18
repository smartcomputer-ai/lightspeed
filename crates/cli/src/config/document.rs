//! Configuration documents: the files `config apply` and `config diff` read
//! and `config export` writes.
//!
//! A document is an envelope around the API's own inputs. The envelope says
//! which universe or shared vault the entries belong to and groups them
//! by resource; an entry is the payload of the method that writes the
//! resource, with a secret replaced by where it comes from.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The layout version this CLI reads and writes. It identifies the shape of
/// the file only; it takes no part in deciding what changed.
pub(crate) const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Kind {
    Universe,
    Vault,
    Organization,
    Template,
    EnvironmentProvider,
}

/// The most shared vaults a universe uses besides its own vault.
pub(crate) const MAX_SHARED_VAULTS: usize = 7;

/// The most offered templates a universe links.
pub(crate) const MAX_UNIVERSE_TEMPLATES: usize = 16;

/// Only an omitted field becomes `None`. Explicit `null` is preserved for
/// JSON values and rejected for types that do not accept it.
fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// The same four references identify a member or a personal owner.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    untagged,
    rename_all_fields = "camelCase",
    deny_unknown_fields,
    expecting = "expected email, issuer and subject, userId, or externalId"
)]
pub(crate) enum PersonReference {
    Email { email: String },
    User { user_id: String },
    Directory { external_id: String },
    Subject { issuer: String, subject: String },
}

/// A personal organization may also prepare a missing company account.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    untagged,
    rename_all_fields = "camelCase",
    deny_unknown_fields,
    expecting = "personal requires email, issuer and subject, userId, or externalId"
)]
pub(crate) enum PersonalOwner {
    Reference(PersonReference),
    Company {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        name: Option<String>,
        email: String,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        external_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        identity: Option<CompanyIdentity>,
    },
}

// An untagged struct variant requires a mapping. A plain Serde struct
// would also accept a positional list of two strings.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum CompanyIdentity {
    Exact { issuer: String, subject: String },
}

/// One Platform organization. Platform only: the runtime has no
/// organizations. Every field but `handle` is optional; a field left out is not
/// managed by the document.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct OrganizationDocument {
    pub schema_version: u32,
    pub kind: Kind,
    /// The organization's deployment-unique handle.
    pub handle: String,
    /// A personal organization declares only its owner and handle.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub personal: Option<PersonalOwner>,
    /// The name people see, as universe and vault documents spell it. `name`
    /// is the earlier spelling and is still read; export writes
    /// `displayName`.
    #[serde(default, alias = "name", skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The universe role every member person holds in every universe;
    /// `null` gives members only what they are granted.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub base_universe_role: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_protected: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_protected: Option<bool>,
    /// The organization's own universe limit; `null` follows the deployment
    /// default. Changing it needs a Platform Admin.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub universe_quota: Option<Value>,
    /// Members and directory groups declared to hold organization roles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub membership_policy: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_users: Option<Vec<ServiceUserEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apps: Option<Vec<OrganizationAppEntry>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct OrganizationAppEntry {
    pub handle: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
    pub universes: Value,
    pub secret_from: SecretSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint_auth_method: Option<String>,
}

/// A service user and its declared credentials, identified by name in the organization.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ServiceUserEntry {
    pub name: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Keys whose secret comes from outside, by name. A key left out is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<ServiceUserKey>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub federated_credentials: Option<Vec<FederatedCredential>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederatedCredential {
    pub issuer: String,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_account_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restrictions: Option<Value>,
}

/// A service user's key with a supplied secret, so the secret flows in from
/// a secret store and never out of Lightspeed. The document is the key's
/// desired state: restrictions left out mean none, and an expiry left out
/// means never.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ServiceUserKey {
    pub name: String,
    pub secret_from: SecretSource,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restrictions: Option<Value>,
}

/// Who may use a universe beyond its organization's default access.
/// Platform only. `members` and `directoryGroupMappings` are the universe's
/// declared access policy; each one present replaces its part. Service users
/// are granted their role by name; one left out keeps its grant.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UniverseAccess {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory_group_mappings: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_users: Option<Vec<ServiceUserGrant>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ServiceUserGrant {
    pub name: String,
    pub role: String,
}

/// One universe's configuration. Every section is optional; an absent
/// section is not managed by the document.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UniverseDocument {
    pub schema_version: u32,
    pub kind: Kind,
    /// The universe's deployment-unique name.
    pub handle: String,
    /// The handle of the Platform organization holding the universe. apply
    /// creates a missing universe there; an existing universe must already
    /// be there. Left out, creation uses the selected organization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected: Option<bool>,
    /// The shared vaults the universe uses, by handle or UUID, in lookup
    /// order after its own vault. Through Platform these are the offered
    /// vaults the universe chooses; its required vaults are attached
    /// anyway. Left out, the universe's list is not managed by the document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vaults: Option<Vec<String>>,
    /// Platform only. The offered templates the universe links, by handle or
    /// id. Its required templates are linked anyway. Left out, the
    /// universe's links are not managed by the document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub templates: Option<Vec<String>>,
    /// Platform only. Whether the document is a starter: what its
    /// credentials, model defaults, MCP servers, workspaces and profiles
    /// declare is created where it is missing, and nothing is managed
    /// afterwards. Left out, the document manages them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starter: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_defaults: Option<BTreeMap<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_providers: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_keys: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environments: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Vec<Value>>,
    /// Workspaces the universe has, created when missing, with their files:
    /// the whole content of a managed workspace, or the seed files of an
    /// open one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspaces: Option<Vec<WorkspaceEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<UniverseAccess>,
}

/// A workspace a universe document or a template declares, owned whole by
/// it: created when missing, with this name. `contents` says what `files`
/// are: the whole content (`managed`), or seed files written once when the
/// workspace is created (`open`, the default).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkspaceEntry {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contents: Option<WorkspaceContents>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<WorkspaceFileEntry>>,
}

impl WorkspaceEntry {
    /// Whether the files are the workspace's whole content.
    pub(crate) fn managed(&self) -> bool {
        self.contents == Some(WorkspaceContents::Managed)
    }
}

/// What a declared workspace's files are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum WorkspaceContents {
    /// The files are the whole workspace: replaced at every apply, and
    /// attached with `read` only.
    Managed,
    /// The files seed a missing workspace; what is written into it later
    /// belongs to the universe.
    Open,
}

/// One file or directory of a workspace entry, relative to the workspace
/// root: a file with its content written inline (`content`,
/// `contentBase64`), a file or directory read from disk (`from`, relative to
/// the document), or a directory listed inline (`directory`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkspaceFileEntry {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<Vec<WorkspaceDirectoryFile>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<bool>,
}

/// One file of a directory listed inline, its path relative to the
/// directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkspaceDirectoryFile {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<bool>,
}

/// One shared vault and the credentials and model providers in it. Every
/// section is optional; an absent section is not managed by the document.
/// Through Platform it needs a Platform Admin.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct VaultDocument {
    pub schema_version: u32,
    pub kind: Kind,
    /// The vault's deployment-unique handle.
    pub handle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<Value>>,
    /// Where the vault applies: every rule it has. Platform only. Left out,
    /// the vault's rules are kept; an empty list removes them all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<Vec<VaultRuleEntry>>,
}

/// The most rules one vault has.
pub(crate) const MAX_VAULT_RULES: usize = 50;

/// The highest position a rule takes.
const MAX_RULE_POSITION: u32 = 1000;

/// Which Platform universes a rule reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum VaultRuleScope {
    /// Every Platform universe.
    Deployment,
    /// The universes of one organization.
    Organization,
    /// The universes of every personal organization.
    PersonalOrganizations,
}

/// Whether a rule attaches the vault, or lets a universe's admin choose it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum VaultRuleMode {
    Required,
    Offered,
}

/// One rule of a vault, as the Platform's rule input states it. The
/// organization is named by handle or id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct VaultRuleEntry {
    pub scope: VaultRuleScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    pub mode: VaultRuleMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
}

impl VaultRuleEntry {
    /// Whether the rule reaches a universe of this organization, given by
    /// its id and handle and whether it is personal.
    pub(crate) fn reaches(
        &self,
        organization_id: &str,
        handle: Option<&str>,
        personal: bool,
    ) -> bool {
        match self.scope {
            VaultRuleScope::Deployment => true,
            VaultRuleScope::Organization => self
                .organization
                .as_deref()
                .is_some_and(|named| named == organization_id || Some(named) == handle),
            VaultRuleScope::PersonalOrganizations => personal,
        }
    }
}

/// A vault's rules: an organization named by, and only by, the organization
/// scope; each scope and organization once; at most fifty.
pub(crate) fn check_rules(rules: &[VaultRuleEntry]) -> Result<()> {
    check_rule_targets(
        "a vault",
        rules
            .iter()
            .map(|rule| (rule.scope, rule.organization.as_deref())),
    )?;
    if rules.iter().any(|rule| {
        rule.position
            .is_some_and(|position| position > MAX_RULE_POSITION)
    }) {
        bail!("appliesTo: a position is at most {MAX_RULE_POSITION}");
    }
    Ok(())
}

/// What the rules of a vault and of a template share: an organization named
/// by, and only by, the organization scope; each scope and organization
/// once; at most fifty.
fn check_rule_targets<'a>(
    what: &str,
    rules: impl ExactSizeIterator<Item = (VaultRuleScope, Option<&'a str>)>,
) -> Result<()> {
    if rules.len() > MAX_VAULT_RULES {
        bail!(
            "appliesTo lists {} rules; {what} has at most {MAX_VAULT_RULES}",
            rules.len()
        );
    }
    let mut seen = std::collections::BTreeSet::new();
    for (scope, organization) in rules {
        match (scope, organization) {
            (VaultRuleScope::Organization, None) => {
                bail!("appliesTo: the organization scope names an organization")
            }
            (VaultRuleScope::Organization, Some(organization))
                if organization.trim().is_empty() =>
            {
                bail!("appliesTo: an organization is empty")
            }
            (VaultRuleScope::Organization, Some(_)) => {}
            (_, Some(_)) => bail!("appliesTo: only the organization scope names an organization"),
            (_, None) => {}
        }
        if !seen.insert((scope, organization)) {
            bail!(
                "appliesTo lists {} twice",
                organization.map_or_else(
                    || format!("the {} scope", scope_name(scope)),
                    |organization| format!("organization {organization}")
                )
            );
        }
    }
    Ok(())
}

/// A scope as documents write it.
pub(crate) fn scope_name(scope: VaultRuleScope) -> &'static str {
    match scope {
        VaultRuleScope::Deployment => "deployment",
        VaultRuleScope::Organization => "organization",
        VaultRuleScope::PersonalOrganizations => "personalOrganizations",
    }
}

/// One deployment environment provider: its registration with the runtime
/// and, through Platform, the rules that decide which universes reach it.
/// Every field but `providerId` is optional; a field left out is not managed
/// by the document. Needs `configureDeployment`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct EnvironmentProviderDocument {
    pub schema_version: u32,
    pub kind: Kind,
    /// The provider's deployment-unique id.
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// `ws://`, `wss://` or `unix://` URL of the provider controller.
    /// Required to register a provider that does not exist yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_endpoint: Option<String>,
    /// `ws://` or `wss://` base of the provider's data routes. Left out of a
    /// new provider, it is derived from the controller endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_route_base: Option<String>,
    /// Where the bearer credential the provider expects comes from. It is
    /// sent when the provider is registered, has no credential yet, or its
    /// other settings change; left out, the stored credential is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_from: Option<SecretSource>,
    /// Where the provider applies: every rule it has. Platform only. Left
    /// out, the provider's rules are kept; an empty list removes them all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<Vec<ProviderRuleEntry>>,
}

impl EnvironmentProviderDocument {
    /// Whether the document manages the provider's registration.
    pub(crate) fn registers(&self) -> bool {
        self.display_name.is_some()
            || self.controller_endpoint.is_some()
            || self.data_route_base.is_some()
            || self.credential_from.is_some()
    }
}

/// One rule of an environment provider, as the Platform's rule input states
/// it. The organization is named by handle or id. A required rule makes
/// every universe it reaches use the provider; an offered one lets the
/// universe's Owner choose it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ProviderRuleEntry {
    pub scope: VaultRuleScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    pub mode: VaultRuleMode,
}

/// An environment provider document: a provider id, a rule list as a
/// vault's, and nothing empty.
pub(crate) fn check_environment_provider(document: &EnvironmentProviderDocument) -> Result<()> {
    if document.provider_id.trim().is_empty() {
        bail!("providerId is empty");
    }
    for (field, value) in [
        ("displayName", &document.display_name),
        ("controllerEndpoint", &document.controller_endpoint),
        ("dataRouteBase", &document.data_route_base),
    ] {
        if value
            .as_deref()
            .is_some_and(|value| value.trim().is_empty())
        {
            bail!("{field} is empty");
        }
    }
    if let Some(rules) = &document.applies_to {
        check_rule_targets(
            "an environment provider",
            rules
                .iter()
                .map(|rule| (rule.scope, rule.organization.as_deref())),
        )?;
    }
    Ok(())
}

/// One stored template: universe resources that the Platform writes into
/// every universe the template is installed in and keeps equal to the
/// template, or copies once where a rule hands it out as a starter.
/// Platform only. Its sections are those of a universe document, in the
/// same entry shapes, and never hold a secret; `vaults` are the shared
/// vaults it attaches while installed.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TemplateDocument {
    pub schema_version: u32,
    pub kind: Kind,
    /// The template's deployment-unique handle.
    pub handle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Free labels for grouping and filtering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, String>>,
    /// Where the template applies: every rule it has. Left out, the
    /// template's rules are kept; an empty list removes them all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<Vec<TemplateRuleEntry>>,
    /// Shared vaults, by handle or id, attached to a universe while the
    /// template is installed there, where the vault's rules offer or require
    /// it for the universe. A starter copy makes them the universe's own
    /// choices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vaults: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_defaults: Option<BTreeMap<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Vec<Value>>,
    /// Workspaces the template owns, with their files. `from` is read by the
    /// CLI and stored inline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspaces: Option<Vec<WorkspaceEntry>>,
}

/// The most tags a template has, and the longest tag.
pub(crate) const MAX_TEMPLATE_TAGS: usize = 16;
const MAX_TAG_CHARACTERS: usize = 32;
/// The longest description of a template.
const MAX_DESCRIPTION_CHARACTERS: usize = 2000;

/// One rule of a template. A template rule has no position: templates are
/// applied in a fixed order. `takeOver` lets a required template replace a
/// resource that already holds one of its ids; for an offered template the
/// universe's Owner chooses it when linking. `starter` hands the template
/// out as a copy instead of installing it: the free ids are created once
/// and nothing is managed afterwards. A starter never takes over.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TemplateRuleEntry {
    pub scope: VaultRuleScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    pub mode: VaultRuleMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub take_over: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starter: Option<bool>,
}

impl TemplateRuleEntry {
    /// The rule as a vault rule states where it reaches and how.
    pub(crate) fn reach(&self) -> VaultRuleEntry {
        VaultRuleEntry {
            scope: self.scope,
            organization: self.organization.clone(),
            mode: self.mode,
            position: None,
        }
    }
}

/// A template's envelope: its rules, as a vault's are checked, with
/// `takeOver` only on required rules and never with `starter`; its tags,
/// description, display name and metadata within the Platform's limits; its
/// vault list and workspace declarations. The entries of the other sections
/// are checked when the document is planned.
pub(crate) fn check_template(document: &TemplateDocument) -> Result<()> {
    if let Some(rules) = &document.applies_to {
        check_rule_targets(
            "a template",
            rules
                .iter()
                .map(|rule| (rule.scope, rule.organization.as_deref())),
        )?;
        if rules
            .iter()
            .any(|rule| rule.take_over.is_some() && rule.mode != VaultRuleMode::Required)
        {
            bail!(
                "appliesTo: only a required rule takes over; for an offered template the universe's Owner chooses takeover when linking it"
            );
        }
        if rules
            .iter()
            .any(|rule| rule.starter == Some(true) && rule.take_over == Some(true))
        {
            bail!(
                "appliesTo: a starter rule never takes over; a copy leaves an id that is taken alone"
            );
        }
    }
    if let Some(vaults) = &document.vaults {
        check_vault_list(vaults)?;
    }
    if let Some(workspaces) = &document.workspaces {
        super::workspaces::check_workspaces(workspaces)?;
        super::workspaces::check_edit_attachments(
            workspaces,
            document.profiles.as_deref().unwrap_or_default(),
        )?;
    }
    api::UniverseConfiguration {
        display_name: document.display_name.clone(),
        metadata: None,
        protected: None,
    }
    .validate()
    .map_err(anyhow::Error::msg)?;
    if let Some(description) = &document.description
        && (description.trim().is_empty()
            || description.chars().count() > MAX_DESCRIPTION_CHARACTERS)
    {
        bail!("description must be 1-{MAX_DESCRIPTION_CHARACTERS} characters");
    }
    if let Some(tags) = &document.tags {
        if tags.len() > MAX_TEMPLATE_TAGS {
            bail!(
                "tags lists {} tags; a template has at most {MAX_TEMPLATE_TAGS}",
                tags.len()
            );
        }
        let mut seen = std::collections::BTreeSet::new();
        for tag in tags {
            if tag.trim().is_empty()
                || tag.trim() != tag
                || tag.chars().count() > MAX_TAG_CHARACTERS
            {
                bail!(
                    "tag `{tag}` must be 1-{MAX_TAG_CHARACTERS} characters without surrounding whitespace"
                );
            }
            if !seen.insert(tag) {
                bail!("tags lists {tag} twice");
            }
        }
    }
    if let Some(metadata) = &document.metadata {
        check_metadata(metadata)?;
    }
    Ok(())
}

/// Metadata with the limits a universe's and a vault's have: at most 32
/// entries, keys of 1 to 64 bytes outside the reserved `lightspeed.` prefix,
/// values of 1 to 256 bytes, no control characters.
fn check_metadata(metadata: &BTreeMap<String, String>) -> Result<()> {
    if metadata.len() > 32 {
        bail!("metadata holds {} entries; at most 32", metadata.len());
    }
    for (key, value) in metadata {
        if !(1..=64).contains(&key.len()) || !(1..=256).contains(&value.len()) {
            bail!("metadata `{key}`: a key is 1 to 64 bytes and a value 1 to 256");
        }
        if key.chars().chain(value.chars()).any(char::is_control) {
            bail!("metadata `{key}` holds a control character");
        }
        if key.starts_with("lightspeed.") {
            bail!("metadata `{key}`: the `lightspeed.` prefix is reserved");
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) enum Document {
    Universe(Box<UniverseDocument>),
    Vault(Box<VaultDocument>),
    Organization(Box<OrganizationDocument>),
    Template(Box<TemplateDocument>),
    EnvironmentProvider(Box<EnvironmentProviderDocument>),
}

/// A document and the file it came from. Relative paths inside it (includes
/// and secret files) are resolved against that file's directory.
#[derive(Clone, Debug)]
pub(crate) struct LoadedDocument {
    pub path: PathBuf,
    pub document: Document,
}

impl LoadedDocument {
    pub(crate) fn directory(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("."))
    }

    /// What the document configures, for messages.
    pub(crate) fn subject(&self) -> String {
        match &self.document {
            Document::Universe(universe) => format!("universe {}", universe.handle),
            Document::Vault(vault) => format!("vault {}", vault.handle),
            Document::Organization(organization) => format!("organization {}", organization.handle),
            Document::Template(template) => format!("template {}", template.handle),
            Document::EnvironmentProvider(provider) => {
                format!("environment provider {}", provider.provider_id)
            }
        }
    }

    /// The files and directories the document's workspace files are read
    /// from (`from`), as paths from where the command runs.
    pub(crate) fn file_sources(&self) -> Vec<PathBuf> {
        let workspaces = match &self.document {
            Document::Universe(universe) => universe.workspaces.as_deref(),
            Document::Template(template) => template.workspaces.as_deref(),
            Document::Vault(_) | Document::Organization(_) | Document::EnvironmentProvider(_) => {
                None
            }
        };
        workspaces
            .into_iter()
            .flatten()
            .flat_map(|workspace| workspace.files.iter().flatten())
            .filter_map(|file| file.from.as_ref())
            .map(|from| self.directory().join(from))
            .collect()
    }
}

/// Whether `file` is `source` or lies inside it, compared as the paths the
/// file system resolves them to.
fn within(file: &Path, source: &Path) -> bool {
    let resolved = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    resolved(file).starts_with(resolved(source))
}

/// Load every document under the given files and directories. A directory is
/// read recursively; a file in it is a document when it is YAML or JSON and
/// has a `kind`, so included entry files can live beside the documents.
/// What a document's workspace files are read from (`from`) is content, not
/// configuration: files there are never loaded as documents, and one that
/// does not parse is no error.
pub(crate) fn load(paths: &[PathBuf]) -> Result<Vec<LoadedDocument>> {
    let mut documents = Vec::new();
    for path in paths {
        if path.is_dir() {
            let mut files = Vec::new();
            collect_files(path, &mut files)?;
            files.sort();
            let read: Vec<(PathBuf, Result<Option<LoadedDocument>>)> = files
                .into_iter()
                .map(|file| {
                    let parsed = read_value(&file).and_then(|value| {
                        // Entry files included from a document have no envelope.
                        if value.get("kind").is_some() {
                            parse(&file, value).map(Some)
                        } else {
                            Ok(None)
                        }
                    });
                    (file, parsed)
                })
                .collect();
            let sources: Vec<PathBuf> = read
                .iter()
                .filter_map(|(_, parsed)| parsed.as_ref().ok()?.as_ref())
                .flat_map(LoadedDocument::file_sources)
                .collect();
            for (file, parsed) in read {
                if sources.iter().any(|source| within(&file, source)) {
                    continue;
                }
                documents.extend(parsed?);
            }
        } else {
            documents.push(parse(path, read_value(path)?)?);
        }
    }
    if documents.is_empty() {
        bail!("no configuration document found");
    }
    // Two documents for one resource would fight over it. A personal
    // organization can also be named twice under different handles.
    let mut seen = BTreeMap::new();
    let mut owners = BTreeMap::new();
    for loaded in &documents {
        if let Some(previous) = seen.insert(loaded.subject(), &loaded.path) {
            bail!(
                "{} is configured by both {} and {}",
                loaded.subject(),
                previous.display(),
                loaded.path.display()
            );
        }
        if let Document::Organization(org) = &loaded.document
            && let Some(owner) = &org.personal
        {
            let mut check = |key| -> Result<()> {
                if let Some(previous) = owners.insert(key, loaded.path.as_path()) {
                    bail!(
                        "the same personal owner is declared by both {} and {}",
                        previous.display(),
                        loaded.path.display()
                    );
                }
                Ok(())
            };
            match owner {
                PersonalOwner::Reference(reference) => match reference {
                    PersonReference::Email { email } => check(("email", email.to_lowercase()))?,
                    PersonReference::User { user_id } => check(("user", user_id.clone()))?,
                    PersonReference::Directory { external_id } => {
                        check(("directory", external_id.clone()))?
                    }
                    PersonReference::Subject { issuer, subject } => {
                        check(("identity", format!("{issuer}\0{subject}")))?
                    }
                },
                PersonalOwner::Company {
                    email,
                    external_id,
                    identity,
                    ..
                } => {
                    check(("email", email.to_lowercase()))?;
                    if let Some(external_id) = external_id {
                        check(("directory", external_id.clone()))?;
                    }
                    if let Some(CompanyIdentity::Exact { issuer, subject }) = identity {
                        check(("identity", format!("{issuer}\0{subject}")))?;
                    }
                }
            }
        }
    }
    Ok(documents)
}

fn collect_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let entries = std::fs::read_dir(directory)
        .with_context(|| format!("read directory {}", directory.display()))?;
    for entry in entries {
        let entry = entry?;
        // Hidden entries are not configuration. A mounted Kubernetes
        // ConfigMap or Secret keeps its files in hidden directories
        // (`..data`, `..<timestamp>`) and links to them from the top level,
        // so following those would read every document more than once.
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, files)?;
        } else if is_document_file(&path) {
            files.push(path);
        }
    }
    Ok(())
}

fn is_document_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("yaml" | "yml" | "json")
    )
}

/// Read a YAML or JSON file as plain JSON data.
pub(crate) fn read_value(path: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let value = if path.extension().and_then(|extension| extension.to_str()) == Some("json") {
        serde_json::from_str(&text).map_err(anyhow::Error::from)
    } else {
        serde_yaml::from_str::<Value>(&text).map_err(anyhow::Error::from)
    };
    value.with_context(|| format!("parse {}", path.display()))
}

/// Reject ambiguous references before apply writes the parent organization
/// or universe. A member cannot carry a personal provisioning profile.
fn check_members(members: &Value) -> Result<()> {
    let entries = members.as_array().context("members must be a list")?;
    for (index, entry) in entries.iter().enumerate() {
        let mut fields = entry
            .as_object()
            .context("expected a member object")?
            .clone();
        anyhow::ensure!(
            fields.remove("role").is_some_and(|r| r.is_string()),
            "members[{index}] requires a role"
        );
        anyhow::ensure!(
            fields.values().all(|v| v
                .as_str()
                .is_some_and(|s| !s.is_empty() && !s.contains('\0'))),
            "members[{index}] requires non-empty identity fields"
        );
        serde_json::from_value::<PersonReference>(Value::Object(fields))
            .with_context(|| format!("members[{index}] must identify one person"))?;
    }
    Ok(())
}

fn parse(path: &Path, mut value: Value) -> Result<LoadedDocument> {
    let located = || format!("in {}", path.display());
    let version = value
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .with_context(|| format!("schemaVersion is missing {}", located()))?;
    if version != u64::from(SCHEMA_VERSION) {
        bail!(
            "schemaVersion {version} {} is not supported; this CLI reads version {SCHEMA_VERSION}",
            located()
        );
    }
    resolve_includes(path, &mut value)?;
    let kind: Kind = serde_json::from_value(value.get("kind").cloned().unwrap_or(Value::Null))
        .with_context(|| {
            format!(
                "kind must be universe, vault, organization, template or environmentProvider {}",
                located()
            )
        })?;
    let policy = match kind {
        Kind::Universe => value.get("access"),
        Kind::Organization => value.get("membershipPolicy"),
        _ => None,
    };
    if let Some(members) = policy.and_then(|p| p.get("members")) {
        check_members(members).with_context(located)?;
    }
    let document = match kind {
        Kind::Universe => {
            let document: UniverseDocument = serde_json::from_value(value).with_context(located)?;
            if document.handle.trim().is_empty() {
                bail!("handle is empty {}", located());
            }
            if let Some(vaults) = &document.vaults {
                check_vault_list(vaults).with_context(located)?;
            }
            if let Some(templates) = &document.templates {
                check_template_list(templates).with_context(located)?;
            }
            if let Some(workspaces) = &document.workspaces {
                super::workspaces::check_workspaces(workspaces).with_context(located)?;
                super::workspaces::check_edit_attachments(
                    workspaces,
                    document.profiles.as_deref().unwrap_or_default(),
                )
                .with_context(located)?;
            }
            Document::Universe(Box::new(document))
        }
        Kind::Template => {
            let document: TemplateDocument = serde_json::from_value(value).with_context(located)?;
            if document.handle.trim().is_empty() {
                bail!("handle is empty {}", located());
            }
            check_template(&document).with_context(located)?;
            Document::Template(Box::new(document))
        }
        Kind::EnvironmentProvider => {
            let document: EnvironmentProviderDocument =
                serde_json::from_value(value).with_context(located)?;
            check_environment_provider(&document).with_context(located)?;
            Document::EnvironmentProvider(Box::new(document))
        }
        Kind::Vault => {
            let document: VaultDocument = serde_json::from_value(value).with_context(located)?;
            if document.handle.trim().is_empty() {
                bail!("handle is empty {}", located());
            }
            if let Some(rules) = &document.applies_to {
                check_rules(rules).with_context(located)?;
            }
            Document::Vault(Box::new(document))
        }
        Kind::Organization => {
            if let Some(fields) = value.as_object()
                && fields.contains_key("personal")
                && let Some(field) = fields.keys().find(|field| {
                    !matches!(
                        field.as_str(),
                        "schemaVersion" | "kind" | "handle" | "personal"
                    )
                })
            {
                bail!(
                    "a personal organization cannot configure {field} {}",
                    located()
                );
            }
            let document: OrganizationDocument =
                serde_json::from_value(value).with_context(located)?;
            if document.handle.trim().is_empty() {
                bail!("handle is empty {}", located());
            }
            let mut app_handles = std::collections::BTreeSet::new();
            for app in document.apps.iter().flatten() {
                anyhow::ensure!(
                    app_handles.insert(&app.handle),
                    "duplicate app handle {} {}",
                    app.handle,
                    located()
                );
            }
            let mut identities = std::collections::BTreeSet::new();
            let mut names = std::collections::BTreeSet::new();
            for service_user in document.service_users.iter().flatten() {
                if !names.insert(service_user.name.as_str()) {
                    bail!(
                        "service user {} is listed twice {}",
                        service_user.name,
                        located()
                    );
                }
                for binding in service_user.federated_credentials.iter().flatten() {
                    anyhow::ensure!(
                        !binding.issuer.is_empty() && !binding.subject.is_empty(),
                        "federated credential requires issuer and subject {}",
                        located()
                    );
                    anyhow::ensure!(
                        identities.insert((&binding.issuer, &binding.subject)),
                        "duplicate federated credential {} {} {}",
                        binding.issuer,
                        binding.subject,
                        located()
                    );
                }
                let mut keys = std::collections::BTreeSet::new();
                for key in service_user.keys.iter().flatten() {
                    if !keys.insert(key.name.as_str()) {
                        bail!(
                            "key {} of service user {} is listed twice {}",
                            key.name,
                            service_user.name,
                            located()
                        );
                    }
                }
            }
            Document::Organization(Box::new(document))
        }
    };
    Ok(LoadedDocument {
        path: path.to_path_buf(),
        document,
    })
}

/// A universe's or a template's shared vaults: each named once, and at most
/// seven.
pub(crate) fn check_vault_list(vaults: &[String]) -> Result<()> {
    if vaults.len() > MAX_SHARED_VAULTS {
        bail!(
            "vaults lists {} vaults; a universe uses at most {MAX_SHARED_VAULTS} besides its own",
            vaults.len()
        );
    }
    let mut seen = std::collections::BTreeSet::new();
    for vault in vaults {
        if vault.trim().is_empty() {
            bail!("vaults has an empty entry");
        }
        if !seen.insert(vault) {
            bail!("vaults lists {vault} twice");
        }
    }
    Ok(())
}

/// A universe's offered templates: each named once, and at most sixteen.
pub(crate) fn check_template_list(templates: &[String]) -> Result<()> {
    if templates.len() > MAX_UNIVERSE_TEMPLATES {
        bail!(
            "templates lists {} templates; a universe links at most {MAX_UNIVERSE_TEMPLATES}",
            templates.len()
        );
    }
    let mut seen = std::collections::BTreeSet::new();
    for template in templates {
        if template.trim().is_empty() {
            bail!("templates has an empty entry");
        }
        if !seen.insert(template) {
            bail!("templates lists {template} twice");
        }
    }
    Ok(())
}

/// Replace every list entry of the form `{ file: PATH }` with the entry that
/// file holds. Paths are relative to the including file. A workspace entry
/// read so keeps the meaning of its files' `from`, which is relative to the
/// file that holds it: each is rewritten relative to the including file.
fn resolve_includes(path: &Path, document: &mut Value) -> Result<()> {
    let directory = path.parent().unwrap_or(Path::new("."));
    let Some(sections) = document.as_object_mut() else {
        return Ok(());
    };
    for (section, entries) in sections.iter_mut() {
        let Some(entries) = entries.as_array_mut() else {
            continue;
        };
        for entry in entries.iter_mut() {
            let Some(include) = include_path(entry) else {
                continue;
            };
            let include = PathBuf::from(include);
            let file = directory.join(&include);
            let mut included = read_value(&file)
                .with_context(|| format!("{section} entry included from {}", path.display()))?;
            if !included.is_object() {
                bail!("{} must hold one {section} entry", file.display());
            }
            if section == "workspaces" {
                let base = include.parent().unwrap_or(Path::new(""));
                for file in included
                    .get_mut("files")
                    .and_then(Value::as_array_mut)
                    .into_iter()
                    .flatten()
                {
                    if let Some(from) = file.get("from").and_then(Value::as_str) {
                        file["from"] =
                            Value::String(base.join(from).to_string_lossy().into_owned());
                    }
                }
            }
            *entry = included;
        }
    }
    Ok(())
}

fn include_path(entry: &Value) -> Option<&str> {
    let object = entry.as_object()?;
    if object.len() != 1 {
        return None;
    }
    object.get("file")?.as_str()
}

/// Where a secret comes from. A document never holds the value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum SecretSource {
    /// An environment variable of the process running the command.
    Env(String),
    /// A file, relative to the document. One trailing line break is dropped.
    File(PathBuf),
}

impl SecretSource {
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Env(name) => format!("environment variable {name}"),
            Self::File(path) => format!("file {}", path.display()),
        }
    }

    pub(crate) fn resolve(&self, directory: &Path) -> Result<String> {
        let value = match self {
            Self::Env(name) => std::env::var(name)
                .map_err(|_| anyhow::anyhow!("environment variable {name} is not set"))?,
            Self::File(path) => {
                let path = directory.join(path);
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("read secret file {}", path.display()))?;
                text.strip_suffix('\n')
                    .map(|text| text.strip_suffix('\r').unwrap_or(text))
                    .unwrap_or(&text)
                    .to_owned()
            }
        };
        if value.is_empty() {
            bail!("{} is empty", self.describe());
        }
        Ok(value)
    }
}

/// The document field that names the source of the wire field `secret`:
/// `secret` is declared as `secretFrom`.
pub(crate) fn source_field(secret: &str) -> String {
    format!("{secret}From")
}

/// A placeholder source for an exported secret, named after the resource:
/// `tracker-token` becomes the environment variable `TRACKER_TOKEN`.
pub(crate) fn placeholder_source(id: &str) -> SecretSource {
    let mut name: String = id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    if name
        .chars()
        .next()
        .is_none_or(|first| first.is_ascii_digit())
    {
        name.insert(0, '_');
    }
    SecretSource::Env(name)
}

/// The syntax `export` writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Format {
    Yaml,
    Json,
}

impl Format {
    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Yaml => "yaml",
            Self::Json => "json",
        }
    }

    pub(crate) fn render(self, value: &impl Serialize) -> Result<String> {
        Ok(match self {
            Self::Yaml => serde_yaml::to_string(value)?,
            Self::Json => format!("{}\n", serde_json::to_string_pretty(value)?),
        })
    }
}

impl UniverseDocument {
    pub(crate) fn configuration(&self) -> api::UniverseConfiguration {
        api::UniverseConfiguration {
            display_name: self.display_name.clone(),
            metadata: self.metadata.clone(),
            protected: self.protected,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(directory: &Path, name: &str, text: &str) -> PathBuf {
        let path = directory.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    /// A ConfigMap volume: the files live in a timestamped hidden directory,
    /// `..data` links to it, and each visible name links through `..data`.
    #[cfg(unix)]
    #[test]
    fn a_mounted_configmap_is_read_once_through_its_visible_names() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let mount = directory.path().join("config");
        let revision = mount.join("..2026_11_13_08_00_00.1234");
        std::fs::create_dir_all(&revision).unwrap();
        std::fs::write(
            revision.join("research.yaml"),
            "schemaVersion: 1\nkind: universe\nhandle: research\nprofiles:\n  - file: reviewer.json\n",
        )
        .unwrap();
        std::fs::write(
            revision.join("reviewer.json"),
            r#"{"profileId":"reviewer"}"#,
        )
        .unwrap();
        symlink("..2026_11_13_08_00_00.1234", mount.join("..data")).unwrap();
        symlink("..data/research.yaml", mount.join("research.yaml")).unwrap();
        symlink("..data/reviewer.json", mount.join("reviewer.json")).unwrap();

        let documents = load(std::slice::from_ref(&mount)).unwrap();
        assert_eq!(documents.len(), 1);
        assert_eq!(documents[0].path, mount.join("research.yaml"));
        let Document::Universe(universe) = &documents[0].document else {
            panic!("a universe document");
        };
        // An include next to the document resolves through the mount too.
        assert_eq!(
            universe.profiles.as_ref().unwrap()[0]["profileId"],
            "reviewer"
        );
    }

    #[test]
    fn a_document_with_an_unknown_field_version_or_duplicate_subject_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let misspelled = write(
            directory.path(),
            "a.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: a\nprofile: []\n",
        );
        let error = format!("{:#}", load(&[misspelled]).unwrap_err());
        assert!(error.contains("unknown field `profile`"), "{error}");

        let future = write(
            directory.path(),
            "b.yaml",
            "schemaVersion: 2\nkind: universe\nhandle: b\n",
        );
        let error = format!("{:#}", load(&[future]).unwrap_err());
        assert!(error.contains("schemaVersion 2"), "{error}");

        let first = write(
            directory.path(),
            "c.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: same\n",
        );
        let second = write(
            directory.path(),
            "d.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: same\n",
        );
        let error = format!("{:#}", load(&[first, second]).unwrap_err());
        assert!(error.contains("configured by both"), "{error}");
    }

    #[test]
    fn personal_declarations_cannot_share_an_owner_under_different_handles() {
        let directory = tempfile::tempdir().unwrap();
        let org = |handle, fields| {
            write(
                directory.path(),
                &format!("{handle}.yaml"),
                &format!(
                    "schemaVersion: 1\nkind: organization\nhandle: {handle}\npersonal: {{{fields}}}\n"
                ),
            )
        };
        for (a, b) in [
            (
                "email: ADA@example.test",
                "name: Bob, email: ada@example.test",
            ),
            ("userId: one", "userId: one"),
            (
                "externalId: employee",
                "name: Ada, email: ada@example.test, externalId: employee",
            ),
            (
                "issuer: https://example.test, subject: one",
                "name: Bob, email: bob@example.test, identity: {issuer: https://example.test, subject: one}",
            ),
        ] {
            let error = load(&[org("a", a), org("b", b)]).unwrap_err().to_string();
            assert!(error.contains("same personal owner"), "{error}");
            assert!(!error.contains("example.test"), "{error}");
        }
    }

    #[test]
    fn a_vault_and_a_universe_may_share_a_handle_and_a_universe_lists_its_vaults() {
        let directory = tempfile::tempdir().unwrap();
        let vault = write(
            directory.path(),
            "vault.yaml",
            "schemaVersion: 1\nkind: vault\nhandle: research\ndisplayName: Research shared\ncredentials:\n  - credentialId: tracker-token\n    audience: https://tracker.example.com\n",
        );
        let universe = write(
            directory.path(),
            "universe.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: research\nvaults: [research, other]\n",
        );
        let documents = load(&[vault, universe]).unwrap();
        let subjects: Vec<String> = documents.iter().map(LoadedDocument::subject).collect();
        assert_eq!(subjects, ["vault research", "universe research"]);
        let Document::Vault(vault) = &documents[0].document else {
            panic!("a vault document");
        };
        assert_eq!(vault.display_name.as_deref(), Some("Research shared"));
        assert_eq!(vault.credentials.as_ref().unwrap().len(), 1);
        assert!(vault.providers.is_none(), "absent sections stay absent");
        let Document::Universe(universe) = &documents[1].document else {
            panic!("a universe document");
        };
        assert_eq!(
            universe.vaults.as_deref(),
            Some(&["research".to_owned(), "other".to_owned()][..])
        );
    }

    #[test]
    fn an_organization_document_names_itself_with_display_name_and_still_reads_name() {
        let directory = tempfile::tempdir().unwrap();
        let organization = |name: &str, text: &str| {
            let path = write(directory.path(), name, text);
            load(&[path]).map(|documents| match &documents[0].document {
                Document::Organization(organization) => organization.clone(),
                _ => panic!("an organization document"),
            })
        };
        let current = organization(
            "a.yaml",
            "schemaVersion: 1\nkind: organization\nhandle: research\ndisplayName: Research\n",
        )
        .unwrap();
        assert_eq!(current.display_name.as_deref(), Some("Research"));
        let earlier = organization(
            "b.yaml",
            "schemaVersion: 1\nkind: organization\nhandle: research\nname: Research\n",
        )
        .unwrap();
        assert_eq!(earlier.display_name.as_deref(), Some("Research"));
        // Whichever spelling was read, the document is written with the
        // current one.
        let written = serde_json::to_value(&earlier).unwrap();
        assert_eq!(written["displayName"], "Research");
        assert!(written.get("name").is_none());
        let error = format!(
            "{:#}",
            organization(
                "c.yaml",
                "schemaVersion: 1\nkind: organization\nhandle: research\nname: Research\ndisplayName: Research\n",
            )
            .unwrap_err()
        );
        assert!(error.contains("duplicate field `displayName`"), "{error}");
    }

    #[test]
    fn an_environment_provider_document_registers_and_states_rules_without_positions() {
        let directory = tempfile::tempdir().unwrap();
        let path = write(
            directory.path(),
            "gpu.yaml",
            "schemaVersion: 1\nkind: environmentProvider\nproviderId: gpu\ncontrollerEndpoint: wss://gpu.example.com/controller\ncredentialFrom: { env: GPU_TOKEN }\nappliesTo:\n  - { scope: organization, organization: research, mode: offered }\n  - { scope: personalOrganizations, mode: required }\n",
        );
        let documents = load(&[path]).unwrap();
        assert_eq!(documents[0].subject(), "environment provider gpu");
        let Document::EnvironmentProvider(provider) = &documents[0].document else {
            panic!("an environment provider document");
        };
        assert!(provider.registers());
        assert_eq!(provider.applies_to.as_ref().unwrap().len(), 2);
        // Only the provider id is needed: such a document manages rules.
        let path = write(
            directory.path(),
            "rules.yaml",
            "schemaVersion: 1\nkind: environmentProvider\nproviderId: gpu\nappliesTo: []\n",
        );
        let Document::EnvironmentProvider(provider) = &load(&[path]).unwrap()[0].document else {
            panic!("an environment provider document");
        };
        assert!(!provider.registers());

        let refused = |name: &str, text: &str| {
            let path = write(directory.path(), name, text);
            format!("{:#}", load(&[path]).unwrap_err())
        };
        for (name, text, expected) in [
            (
                "a.yaml",
                "schemaVersion: 1\nkind: environmentProvider\nproviderId: ' '\n",
                "providerId is empty",
            ),
            (
                "b.yaml",
                "schemaVersion: 1\nkind: environmentProvider\nproviderId: gpu\ncontrollerEndpoint: ''\n",
                "controllerEndpoint is empty",
            ),
            (
                "c.yaml",
                "schemaVersion: 1\nkind: environmentProvider\nproviderId: gpu\nappliesTo: [{ scope: organization, mode: offered }]\n",
                "names an organization",
            ),
            (
                "d.yaml",
                "schemaVersion: 1\nkind: environmentProvider\nproviderId: gpu\nappliesTo: [{ scope: deployment, mode: offered, position: 1 }]\n",
                "unknown field `position`",
            ),
            (
                "e.yaml",
                "schemaVersion: 1\nkind: environmentProvider\nproviderId: gpu\navailableToAllUniverses: true\n",
                "unknown field `availableToAllUniverses`",
            ),
            (
                "f.yaml",
                "schemaVersion: 1\nkind: environmentProvider\nproviderId: gpu\nappliesTo: [{ scope: deployment, mode: offered }, { scope: deployment, mode: required }]\n",
                "twice",
            ),
        ] {
            let error = refused(name, text);
            assert!(error.contains(expected), "{name}: {error}");
        }
    }

    #[test]
    fn a_vault_document_holds_only_credentials_and_providers_and_a_list_is_bounded() {
        let directory = tempfile::tempdir().unwrap();
        let refused = |name: &str, text: &str| {
            let path = write(directory.path(), name, text);
            format!("{:#}", load(&[path]).unwrap_err())
        };
        let error = refused(
            "a.yaml",
            "schemaVersion: 1\nkind: vault\nhandle: shared\nmcpServers: []\n",
        );
        assert!(error.contains("unknown field `mcpServers`"), "{error}");
        let error = refused("b.yaml", "schemaVersion: 1\nkind: vault\nhandle: ' '\n");
        assert!(error.contains("handle is empty"), "{error}");
        let error = refused(
            "c.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: u\nvaults: [a, a]\n",
        );
        assert!(error.contains("lists a twice"), "{error}");
        let error = refused(
            "d.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: u\nvaults: [a, b, c, d, e, f, g, h]\n",
        );
        assert!(error.contains("at most 7"), "{error}");
        let error = refused("e.yaml", "schemaVersion: 1\nkind: cluster\nhandle: u\n");
        assert!(
            error.contains(
                "kind must be universe, vault, organization, template or environmentProvider"
            ),
            "{error}"
        );
    }

    #[test]
    fn a_vault_document_says_where_the_vault_applies() {
        let directory = tempfile::tempdir().unwrap();
        let path = write(
            directory.path(),
            "vault.yaml",
            "schemaVersion: 1\nkind: vault\nhandle: shared\nappliesTo:\n  - { scope: deployment, mode: offered }\n  - { scope: organization, organization: research, mode: required, position: 2 }\n  - { scope: personalOrganizations, mode: required }\n",
        );
        let documents = load(&[path]).unwrap();
        let Document::Vault(vault) = &documents[0].document else {
            panic!("a vault document");
        };
        let rules = vault.applies_to.as_ref().unwrap();
        assert_eq!(
            rules[1],
            VaultRuleEntry {
                scope: VaultRuleScope::Organization,
                organization: Some("research".to_owned()),
                mode: VaultRuleMode::Required,
                position: Some(2),
            }
        );
        assert!(rules[0].reaches("org-1", Some("other"), false));
        assert!(rules[1].reaches("org-1", Some("research"), false));
        assert!(rules[1].reaches("research", None, false), "by id");
        assert!(!rules[1].reaches("org-1", Some("other"), false));
        assert!(rules[2].reaches("org-1", None, true));
        assert!(!rules[2].reaches("org-1", None, false));
        // Left out, the rules are not managed; empty, there are none.
        let kept = write(
            directory.path(),
            "kept.yaml",
            "schemaVersion: 1\nkind: vault\nhandle: kept\n",
        );
        let Document::Vault(kept) = &load(&[kept]).unwrap()[0].document else {
            panic!("a vault document");
        };
        assert!(kept.applies_to.is_none());
        let none = write(
            directory.path(),
            "none.yaml",
            "schemaVersion: 1\nkind: vault\nhandle: none\nappliesTo: []\n",
        );
        let Document::Vault(none) = &load(&[none]).unwrap()[0].document else {
            panic!("a vault document");
        };
        assert_eq!(none.applies_to.as_deref(), Some(&[][..]));
    }

    #[test]
    fn a_vault_rule_names_an_organization_only_for_its_scope_and_each_scope_once() {
        let directory = tempfile::tempdir().unwrap();
        let refused = |name: &str, rules: &str| {
            let path = write(
                directory.path(),
                name,
                &format!("schemaVersion: 1\nkind: vault\nhandle: shared\nappliesTo:\n{rules}"),
            );
            format!("{:#}", load(&[path]).unwrap_err())
        };
        let error = refused("a.yaml", "  - { scope: organization, mode: offered }\n");
        assert!(
            error.contains("the organization scope names an organization"),
            "{error}"
        );
        let error = refused(
            "b.yaml",
            "  - { scope: deployment, organization: research, mode: offered }\n",
        );
        assert!(
            error.contains("only the organization scope names an organization"),
            "{error}"
        );
        let error = refused(
            "c.yaml",
            "  - { scope: organization, organization: research, mode: offered }\n  - { scope: organization, organization: research, mode: required }\n",
        );
        assert!(
            error.contains("lists organization research twice"),
            "{error}"
        );
        let error = refused(
            "d.yaml",
            "  - { scope: deployment, mode: offered }\n  - { scope: deployment, mode: required }\n",
        );
        assert!(
            error.contains("lists the deployment scope twice"),
            "{error}"
        );
        let error = refused(
            "e.yaml",
            "  - { scope: deployment, mode: offered, position: 1001 }\n",
        );
        assert!(error.contains("at most 1000"), "{error}");
        let error = refused("f.yaml", "  - { scope: everywhere, mode: offered }\n");
        assert!(error.contains("unknown variant `everywhere`"), "{error}");
        let error = refused(
            "g.yaml",
            "  - { scope: deployment, mode: offered, why: x }\n",
        );
        assert!(error.contains("unknown field `why`"), "{error}");
        let many: String = (0..51)
            .map(|index| {
                format!("  - {{ scope: organization, organization: o{index}, mode: offered }}\n")
            })
            .collect();
        let error = refused("h.yaml", &many);
        assert!(error.contains("at most 50"), "{error}");
        // Two organizations, and the same organization under different
        // scopes, are distinct.
        assert!(
            check_rules(&[
                VaultRuleEntry {
                    scope: VaultRuleScope::Organization,
                    organization: Some("a".to_owned()),
                    mode: VaultRuleMode::Offered,
                    position: None,
                },
                VaultRuleEntry {
                    scope: VaultRuleScope::Organization,
                    organization: Some("b".to_owned()),
                    mode: VaultRuleMode::Required,
                    position: None,
                },
                VaultRuleEntry {
                    scope: VaultRuleScope::PersonalOrganizations,
                    organization: None,
                    mode: VaultRuleMode::Required,
                    position: Some(1000),
                },
            ])
            .is_ok()
        );
    }

    #[test]
    fn a_template_document_inlines_its_includes_and_says_where_it_applies() {
        let directory = tempfile::tempdir().unwrap();
        write(
            directory.path(),
            "profiles/reviewer.json",
            r#"{"profileId":"reviewer","displayName":"Reviewer"}"#,
        );
        let path = write(
            directory.path(),
            "template.yaml",
            "schemaVersion: 1\nkind: template\nhandle: analyst-tools\ntags: [mcp]\nappliesTo:\n  - { scope: organization, organization: data-team, mode: required, takeOver: true }\n  - { scope: deployment, mode: offered }\nprofiles:\n  - file: profiles/reviewer.json\n",
        );
        let documents = load(std::slice::from_ref(&path)).unwrap();
        assert_eq!(documents[0].subject(), "template analyst-tools");
        let Document::Template(template) = &documents[0].document else {
            panic!("a template document");
        };
        assert_eq!(
            template.profiles.as_ref().unwrap()[0]["displayName"],
            "Reviewer"
        );
        let rules = template.applies_to.as_ref().unwrap();
        assert_eq!(rules[0].take_over, Some(true));
        assert!(rules[1].reach().reaches("org-1", None, false));
        // A template and a universe may share a handle; two templates may not.
        let universe = write(
            directory.path(),
            "universe.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: analyst-tools\ntemplates: [analyst-tools]\n",
        );
        assert_eq!(load(&[path.clone(), universe]).unwrap().len(), 2);
        let error = format!("{:#}", load(&[path.clone(), path]).unwrap_err());
        assert!(error.contains("configured by both"), "{error}");
    }

    #[test]
    fn a_template_document_is_refused_with_what_it_gets_wrong() {
        let directory = tempfile::tempdir().unwrap();
        let refused = |name: &str, rest: &str| {
            let path = write(
                directory.path(),
                name,
                &format!("schemaVersion: 1\nkind: template\nhandle: t\n{rest}"),
            );
            format!("{:#}", load(&[path]).unwrap_err())
        };
        let cases = [
            (
                "appliesTo:\n  - { scope: deployment, mode: offered, takeOver: true }\n",
                "only a required rule takes over",
            ),
            (
                "appliesTo:\n  - { scope: deployment, mode: required, position: 2 }\n",
                "unknown field `position`",
            ),
            (
                "appliesTo:\n  - { scope: organization, mode: required }\n",
                "the organization scope names an organization",
            ),
            (
                "appliesTo:\n  - { scope: deployment, mode: offered }\n  - { scope: deployment, mode: required }\n",
                "lists the deployment scope twice",
            ),
            ("tags: [mcp, mcp]\n", "tags lists mcp twice"),
            (
                "tags: [a-tag-that-is-far-too-long-to-be-a-tag]\n",
                "1-32 characters",
            ),
            ("description: ' '\n", "description must be"),
            (
                "metadata: { lightspeed.kind: x }\n",
                "`lightspeed.` prefix is reserved",
            ),
            (
                "appliesTo:\n  - { scope: deployment, mode: required, starter: true, takeOver: true }\n",
                "a starter rule never takes over",
            ),
            ("vaults: [shared, shared]\n", "vaults lists shared twice"),
            (
                "workspaces:\n  - { workspaceId: Docs }\n",
                "is not a workspace id",
            ),
            (
                "workspaces:\n  - workspaceId: docs\n    files:\n      - { path: ../a, content: x }\n",
                "is not a valid path",
            ),
            (
                "workspaces:\n  - { workspaceId: docs, contents: shared }\n",
                "unknown variant `shared`",
            ),
            (
                "workspaces:\n  - { workspaceId: docs, contents: managed }\nprofiles:\n  - profileId: writer\n    config: { features: { vfs: { version: 1, workspaces: [{ path: /docs, workspaceId: docs, access: edit }] } } }\n",
                "profiles/writer: attaches the managed workspace docs with edit",
            ),
            ("environments: []\n", "unknown field `environments`"),
            ("organization: research\n", "unknown field `organization`"),
        ];
        for (index, (rest, expected)) in cases.into_iter().enumerate() {
            let error = refused(&format!("{index}.yaml"), rest);
            assert!(error.contains(expected), "{rest}: {error}");
        }
        let error = format!(
            "{:#}",
            load(&[write(
                directory.path(),
                "u.yaml",
                "schemaVersion: 1\nkind: universe\nhandle: u\ntemplates: [a, a]\n",
            )])
            .unwrap_err()
        );
        assert!(error.contains("templates lists a twice"), "{error}");
        // A universe document's profiles attach its managed workspaces with
        // `read` only, too.
        let error = format!(
            "{:#}",
            load(&[write(
                directory.path(),
                "managed.yaml",
                "schemaVersion: 1\nkind: universe\nhandle: u\nworkspaces:\n  - { workspaceId: docs, contents: managed }\nprofiles:\n  - profileId: writer\n    config: { features: { vfs: { version: 1, workspaces: [{ path: /docs, workspaceId: docs, access: edit }] } } }\n",
            )])
            .unwrap_err()
        );
        assert!(
            error.contains("attaches the managed workspace docs with edit"),
            "{error}"
        );
    }

    #[test]
    fn a_template_lists_vaults_and_workspaces_and_hands_out_starter_copies() {
        let directory = tempfile::tempdir().unwrap();
        let path = write(
            directory.path(),
            "template.yaml",
            "schemaVersion: 1\nkind: template\nhandle: starter-kit\nappliesTo:\n  - { scope: personalOrganizations, mode: required, starter: true }\n  - { scope: deployment, mode: offered, starter: true }\nvaults: [analyst-keys]\nworkspaces:\n  - workspaceId: acme-skills\n    displayName: Acme skills\n    files:\n      - { path: .agents/prompts/style.md, content: Plain English. }\n",
        );
        let Document::Template(template) = &load(&[path]).unwrap()[0].document else {
            panic!("a template document");
        };
        let rules = template.applies_to.as_ref().unwrap();
        assert!(rules.iter().all(|rule| rule.starter == Some(true)));
        assert_eq!(
            template.vaults.as_deref(),
            Some(&["analyst-keys".to_owned()][..])
        );
        let workspaces = template.workspaces.as_ref().unwrap();
        assert_eq!(workspaces[0].workspace_id, "acme-skills");
        assert_eq!(
            workspaces[0].files.as_ref().unwrap()[0].path,
            ".agents/prompts/style.md"
        );
    }

    #[test]
    fn an_included_workspace_reads_its_files_from_beside_the_include() {
        let directory = tempfile::tempdir().unwrap();
        write(
            directory.path(),
            "shared/skills.yaml",
            "workspaceId: acme-skills\nfiles:\n  - { path: .agents/skills/review, from: skills/review }\n  - { path: notes.md, content: notes }\n",
        );
        let path = write(
            directory.path(),
            "universe.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: research\nworkspaces:\n  - file: shared/skills.yaml\n  - { workspaceId: team-docs, files: [{ path: README.md, from: docs/README.md }] }\n",
        );
        let loaded = load(&[path]).unwrap().remove(0);
        let Document::Universe(universe) = &loaded.document else {
            panic!("a universe document");
        };
        let workspaces = universe.workspaces.as_ref().unwrap();
        let from = |workspace: usize| {
            workspaces[workspace].files.as_ref().unwrap()[0]
                .from
                .clone()
        };
        assert_eq!(from(0), Some(PathBuf::from("shared/skills/review")));
        assert_eq!(from(1), Some(PathBuf::from("docs/README.md")));
        assert_eq!(
            loaded.file_sources(),
            [
                directory.path().join("shared/skills/review"),
                directory.path().join("docs/README.md"),
            ]
        );
    }

    #[test]
    fn what_a_document_reads_files_from_is_never_loaded_as_documents() {
        let directory = tempfile::tempdir().unwrap();
        write(
            directory.path(),
            "universe.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: research\nworkspaces:\n  - { workspaceId: team-docs, files: [{ path: config, from: content }, { path: one.yaml, from: one.yaml }] }\n",
        );
        // Files kept as workspace content may look like documents, or not
        // parse at all.
        write(
            directory.path(),
            "content/example.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: example\n",
        );
        write(directory.path(), "content/broken.json", "{ not json");
        write(
            directory.path(),
            "one.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: one\n",
        );
        let documents = load(&[directory.path().to_path_buf()]).unwrap();
        let subjects: Vec<String> = documents.iter().map(LoadedDocument::subject).collect();
        assert_eq!(subjects, ["universe research"]);
        // Outside what a document reads from, a file that does not parse is
        // still an error.
        write(directory.path(), "other/broken.json", "{ not json");
        assert!(load(&[directory.path().to_path_buf()]).is_err());
    }

    #[test]
    fn secret_sources_resolve_from_files_and_refuse_missing_or_empty_values() {
        let directory = tempfile::tempdir().unwrap();
        write(directory.path(), "token", "s3cret\n");
        write(directory.path(), "empty", "\n");
        let source: SecretSource = serde_json::from_str(r#"{"file":"token"}"#).unwrap();
        assert_eq!(source.resolve(directory.path()).unwrap(), "s3cret");
        assert!(
            SecretSource::File("empty".into())
                .resolve(directory.path())
                .is_err()
        );
        assert!(
            SecretSource::Env("LIGHTSPEED_TEST_SECRET_THAT_IS_NOT_SET".to_owned())
                .resolve(directory.path())
                .is_err()
        );
        // A source names exactly one place.
        assert!(serde_json::from_str::<SecretSource>(r#"{"env":"A","file":"b"}"#).is_err());
        assert_eq!(
            placeholder_source("tracker-token"),
            SecretSource::Env("TRACKER_TOKEN".to_owned())
        );
        assert_eq!(source_field("secret"), "secretFrom");
    }
    #[test]
    fn yaml_and_json_documents_load_alike_and_includes_are_resolved() {
        let directory = tempfile::tempdir().unwrap();
        write(
            directory.path(),
            "universes/research.yaml",
            "schemaVersion: 1\nkind: universe\nhandle: research\nprofiles:\n  - file: ../profiles/reviewer.json\n  - profileId: inline\n",
        );
        write(
            directory.path(),
            "profiles/reviewer.json",
            r#"{"profileId":"reviewer","displayName":"Reviewer"}"#,
        );
        write(
            directory.path(),
            "other.json",
            r#"{"schemaVersion":1,"kind":"universe","handle":"other"}"#,
        );
        let documents = load(&[directory.path().to_path_buf()]).unwrap();
        assert_eq!(documents.len(), 2, "the included profile is no document");
        let universe = documents
            .iter()
            .find_map(|loaded| match &loaded.document {
                Document::Universe(universe) => (universe.handle == "research").then_some(universe),
                _ => None,
            })
            .expect("universe document");
        assert_eq!(universe.handle, "research");
        let profiles = universe.profiles.as_ref().unwrap();
        assert_eq!(profiles[0]["profileId"], "reviewer");
        assert_eq!(profiles[0]["displayName"], "Reviewer");
        assert_eq!(profiles[1]["profileId"], "inline");
        assert!(
            universe.credentials.is_none(),
            "absent sections stay absent"
        );
    }
}
