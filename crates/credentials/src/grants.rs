use api::Attribution;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    CredentialGrantId, CredentialRegistryError, OAuthClientId, SecretId, validate_audience_url,
    validate_nonempty_optional, validate_nonnegative_i64, validate_scopes,
    validate_token_component,
};

/// Names two related things, depending on where it is stored.
///
/// On a grant it says how the broker obtains the grant's token: stored as
/// pasted (`StaticToken`), OAuth with endpoints discovered from an MCP server
/// (`McpOAuth`) or configured by hand (`CustomOAuth`), a GitHub App
/// installation token minted from a signed app JWT (`GitHubApp`), or a model
/// provider credential (`ModelApiKey`, `ModelOAuth`).
///
/// On a provider configuration row it says what the row configures: a GitHub
/// App (`GitHubApp`) or a model provider reached with an API key
/// (`ModelApiKey`), an OAuth grant (`ModelOAuth`), or no credential at all
/// (`ModelEndpoint`, which never appears on a grant).
///
/// A grant kind is added only for a new token-minting protocol. Standard OAuth
/// providers use `CustomOAuth` rather than a kind of their own; `GitHubApp`
/// exists because installation tokens are not OAuth and need GitHub's API.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CredentialProviderKind {
    #[serde(rename = "static_token")]
    StaticToken,
    #[serde(rename = "mcp_oauth")]
    McpOAuth,
    #[serde(rename = "github_app")]
    GitHubApp,
    #[serde(rename = "custom_oauth")]
    CustomOAuth,
    #[serde(rename = "model_api_key")]
    ModelApiKey,
    #[serde(rename = "model_oauth")]
    ModelOAuth,
    #[serde(rename = "model_endpoint")]
    ModelEndpoint,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialGrantStatus {
    #[default]
    Active,
    NeedsReauth,
    Revoked,
    Failed,
}

/// Whether a grant may only be resolved inside trusted runtime adapters or
/// may also be leased to an authenticated first-party service worker.
/// Exposure is immutable for the lifetime of a grant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialGrantExposure {
    #[default]
    Brokered,
    Retrievable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialGrantRecord {
    pub grant_id: CredentialGrantId,
    pub provider_id: String,
    pub provider_kind: CredentialProviderKind,
    #[serde(default)]
    pub exposure: CredentialGrantExposure,
    /// Who created the grant, as the request was attributed. Attribution
    /// only; it confers no access.
    pub created_by: Attribution,
    pub display_name: Option<String>,
    pub subject_hint: Option<String>,
    pub scopes: Vec<String>,
    /// Normalized resource the grant is bound to. `None` means unrestricted;
    /// for MCP this is the canonical server resource URL (RFC 8707 resource).
    pub audience: Option<String>,
    pub access_token_secret: Option<SecretId>,
    pub refresh_token_secret: Option<SecretId>,
    /// The OAuth client configuration this grant was minted through, when it
    /// came from an authorization flow. The broker uses it to resolve token
    /// endpoint and client credentials for refresh.
    pub oauth_client: Option<OAuthClientId>,
    /// For OAuth grants this is the access-token expiry; the broker refreshes
    /// past the margin when a refresh token exists. For static grants it is a
    /// hard expiry.
    pub expires_at_ms: Option<i64>,
    pub status: CredentialGrantStatus,
    /// Non-secret, provider-specific metadata. For GitHub App installation
    /// grants this carries the installation id, account, permissions, and
    /// repository selection. Must be a JSON object; never secret values.
    #[serde(default = "empty_metadata")]
    pub metadata: serde_json::Value,
    #[serde(default)]
    pub last_leased_at_ms: Option<i64>,
    #[serde(default)]
    pub lease_count: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

pub(crate) fn empty_metadata() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

impl CredentialGrantRecord {
    pub fn validate(&self) -> Result<(), CredentialRegistryError> {
        validate_token_component("provider id", &self.provider_id)?;
        validate_nonempty_optional("display_name", self.display_name.as_deref())?;
        validate_nonempty_optional("subject_hint", self.subject_hint.as_deref())?;
        validate_scopes(&self.scopes)?;
        if let Some(audience) = &self.audience {
            validate_audience_url(audience)?;
        }
        if let Some(expires_at_ms) = self.expires_at_ms {
            validate_nonnegative_i64(expires_at_ms, "expires_at_ms")?;
        }
        if !self.metadata.is_object() {
            return Err(CredentialRegistryError::InvalidInput {
                message: "grant metadata must be a JSON object".to_owned(),
            });
        }
        if let Some(last_leased_at_ms) = self.last_leased_at_ms {
            validate_nonnegative_i64(last_leased_at_ms, "last_leased_at_ms")?;
        }
        validate_nonnegative_i64(self.created_at_ms, "created_at_ms")?;
        validate_nonnegative_i64(self.updated_at_ms, "updated_at_ms")?;
        if self.updated_at_ms < self.created_at_ms {
            return Err(CredentialRegistryError::InvalidInput {
                message: format!(
                    "updated_at_ms {} must be >= created_at_ms {}",
                    self.updated_at_ms, self.created_at_ms
                ),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateCredentialGrantRecord {
    pub grant_id: CredentialGrantId,
    pub provider_id: String,
    pub provider_kind: CredentialProviderKind,
    #[serde(default)]
    pub exposure: CredentialGrantExposure,
    /// Who created the grant, as the request was attributed. Attribution
    /// only; it confers no access.
    pub created_by: Attribution,
    pub display_name: Option<String>,
    pub subject_hint: Option<String>,
    pub scopes: Vec<String>,
    pub audience: Option<String>,
    pub access_token_secret: Option<SecretId>,
    pub refresh_token_secret: Option<SecretId>,
    pub oauth_client: Option<OAuthClientId>,
    pub expires_at_ms: Option<i64>,
    pub status: CredentialGrantStatus,
    #[serde(default = "empty_metadata")]
    pub metadata: serde_json::Value,
    pub created_at_ms: i64,
}

impl CreateCredentialGrantRecord {
    pub fn into_record(self) -> CredentialGrantRecord {
        CredentialGrantRecord {
            grant_id: self.grant_id,
            provider_id: self.provider_id,
            provider_kind: self.provider_kind,
            exposure: self.exposure,
            created_by: self.created_by,
            display_name: self.display_name,
            subject_hint: self.subject_hint,
            scopes: self.scopes,
            audience: self.audience,
            access_token_secret: self.access_token_secret,
            refresh_token_secret: self.refresh_token_secret,
            oauth_client: self.oauth_client,
            expires_at_ms: self.expires_at_ms,
            status: self.status,
            metadata: self.metadata,
            last_leased_at_ms: None,
            lease_count: 0,
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.created_at_ms,
        }
    }
}

/// Atomic pointer swap recorded after a successful token refresh. New secret
/// values are written under fresh ids first; this update then swaps the
/// grant's references in one step. `refresh_token_secret = None` keeps the
/// existing refresh token (no rotation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialGrantTokenRefresh {
    pub access_token_secret: SecretId,
    pub refresh_token_secret: Option<SecretId>,
    pub expires_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

/// What declaring a token credential writes over the one that exists: its
/// settings, and the secret it points at. `access_token_secret` is the secret
/// the credential already holds when only its settings change, which is
/// `None` for a credential that has no value yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenCredentialUpdate {
    pub access_token_secret: Option<SecretId>,
    pub display_name: Option<String>,
    pub subject_hint: Option<String>,
    pub scopes: Vec<String>,
    pub audience: Option<String>,
    pub metadata: serde_json::Value,
    pub expires_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

impl TokenCredentialUpdate {
    /// The record as it reads once the update is applied.
    pub fn apply(&self, record: &CredentialGrantRecord) -> CredentialGrantRecord {
        let mut next = record.clone();
        next.access_token_secret = self.access_token_secret.clone();
        next.display_name = self.display_name.clone();
        next.subject_hint = self.subject_hint.clone();
        next.scopes = self.scopes.clone();
        next.audience = self.audience.clone();
        next.metadata = self.metadata.clone();
        next.expires_at_ms = self.expires_at_ms;
        next.updated_at_ms = self.updated_at_ms.max(record.updated_at_ms);
        next
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListCredentialGrants {
    pub status: Option<CredentialGrantStatus>,
}

#[async_trait]
pub trait CredentialGrantStore: Send + Sync {
    async fn create_grant(
        &self,
        record: CreateCredentialGrantRecord,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError>;

    async fn read_grant(
        &self,
        grant_id: &CredentialGrantId,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError>;

    async fn list_grants(
        &self,
        request: ListCredentialGrants,
    ) -> Result<Vec<CredentialGrantRecord>, CredentialRegistryError>;

    async fn update_grant_status(
        &self,
        grant_id: &CredentialGrantId,
        status: CredentialGrantStatus,
        updated_at_ms: i64,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError>;

    /// Swap the grant's token secret references and expiry after a refresh.
    async fn record_grant_refresh(
        &self,
        grant_id: &CredentialGrantId,
        refresh: CredentialGrantTokenRefresh,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError>;

    /// Write a token credential's settings and the secret it points at, only
    /// if it still points at `expected` (`None`: it still has no value).
    /// `Ok(None)` means another writer changed its value first; the caller
    /// still owns any secret it stored.
    async fn update_token_credential(
        &self,
        grant_id: &CredentialGrantId,
        expected: Option<&SecretId>,
        update: TokenCredentialUpdate,
    ) -> Result<Option<CredentialGrantRecord>, CredentialRegistryError>;

    /// Record the expiry of a token minted on demand without persisting the
    /// token itself (for example a GitHub App installation token).
    async fn record_grant_mint_expiry(
        &self,
        grant_id: &CredentialGrantId,
        expires_at_ms: i64,
        updated_at_ms: i64,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError>;

    /// Atomically record one successful service lease.
    async fn record_grant_lease(
        &self,
        grant_id: &CredentialGrantId,
        leased_at_ms: i64,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError>;

    async fn delete_grant(
        &self,
        grant_id: &CredentialGrantId,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn create_request(grant_id: &str) -> CreateCredentialGrantRecord {
        CreateCredentialGrantRecord {
            grant_id: CredentialGrantId::new(grant_id),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: CredentialGrantExposure::Brokered,
            created_by: Attribution::Local,
            display_name: Some("CRM token".to_owned()),
            subject_hint: None,
            scopes: vec!["contacts.read".to_owned()],
            audience: Some("https://crm.example.com/mcp".to_owned()),
            access_token_secret: Some(SecretId::new("authsec_1")),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialGrantStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 10,
        }
    }

    #[test]
    fn grant_records_validate() {
        let record = create_request("authgrant_1").into_record();

        record.validate().expect("valid grant record");
    }

    #[test]
    fn legacy_grant_records_default_to_brokered_without_lease_audit() {
        let record = create_request("authgrant_1").into_record();
        let mut value = serde_json::to_value(record).expect("serialize grant");
        let object = value.as_object_mut().expect("grant object");
        object.remove("exposure");
        object.remove("last_leased_at_ms");
        object.remove("lease_count");

        let decoded: CredentialGrantRecord =
            serde_json::from_value(value).expect("decode legacy grant");

        assert_eq!(decoded.exposure, CredentialGrantExposure::Brokered);
        assert_eq!(decoded.last_leased_at_ms, None);
        assert_eq!(decoded.lease_count, 0);
    }

    #[test]
    fn grant_records_reject_credentialed_audience() {
        let mut record = create_request("authgrant_1").into_record();
        record.audience = Some("https://user:pw@crm.example.com/mcp".to_owned());

        let error = record
            .validate()
            .expect_err("audience credentials must be rejected");

        assert!(matches!(
            error,
            CredentialRegistryError::InvalidInput { .. }
        ));
    }

    #[test]
    fn grant_records_reject_duplicate_scopes() {
        let mut record = create_request("authgrant_1").into_record();
        record.scopes = vec!["a".to_owned(), "a".to_owned()];

        let error = record.validate().expect_err("duplicate scopes rejected");

        assert!(matches!(
            error,
            CredentialRegistryError::InvalidInput { .. }
        ));
    }
}
