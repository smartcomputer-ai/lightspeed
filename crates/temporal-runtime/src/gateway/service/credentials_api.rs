use super::*;

pub(super) fn parse_credential_id(
    credential_id: String,
) -> Result<credentials::CredentialId, AgentApiError> {
    credentials::CredentialId::try_new(credential_id)
        .map_err(|error| AgentApiError::invalid_request(format!("invalid credential id: {error}")))
}

/// A token credential as declared or created: the record, the value it
/// points at unless it was declared without one, and for an OAuth token set
/// what renews it.
pub(super) struct CredentialDraft {
    pub(super) secret: Option<credentials::PutSecretRecord>,
    pub(super) credential: credentials::CreateCredentialRecord,
    pub(super) oauth: Option<OAuthTokenSetDraft>,
}

/// A create always carries its token; it is validated exactly as a
/// declaration is, so the rules cannot drift. With `oauth` the token is the
/// access token of a token set, drafted on top of the same rules.
pub(super) fn credential_create_draft(
    params: CredentialCreateParams,
    now_ms: i64,
) -> Result<CredentialDraft, AgentApiError> {
    let credential_id = params
        .credential_id
        .unwrap_or_else(|| format!("cred_{}", uuid::Uuid::new_v4().simple()));
    let provider_id = match (&params.provider_id, &params.oauth) {
        (None, Some(settings)) => Some(default_oauth_provider_id(settings.kind).to_owned()),
        _ => params.provider_id,
    };
    let draft = credential_put_draft(
        CredentialPutParams {
            vault: params.vault,
            credential_id,
            provider_id,
            exposure: params.exposure,
            secret: Some(params.secret),
            display_name: params.display_name,
            subject_hint: params.subject_hint,
            scopes: params.scopes,
            audience: params.audience,
            expires_at_ms: params.expires_at_ms,
            metadata: params.metadata,
            dry_run: false,
        },
        now_ms,
    )?;
    match params.oauth {
        Some(settings) => oauth_token_set_draft(draft, settings, now_ms),
        None => Ok(draft),
    }
}

pub(super) fn credential_put_draft(
    params: CredentialPutParams,
    now_ms: i64,
) -> Result<CredentialDraft, AgentApiError> {
    let credential_id = parse_credential_id(params.credential_id)?;
    let secret = params
        .secret
        .map(|token| {
            let secret_id = credentials::SecretId::try_new(format!(
                "authsec_{}",
                uuid::Uuid::new_v4().simple()
            ))
            .map_err(|error| AgentApiError::internal(format!("generate secret id: {error}")))?;
            Ok::<_, AgentApiError>(credentials::PutSecretRecord {
                secret_id,
                secret_kind: credentials::SECRET_KIND_STATIC_TOKEN.to_owned(),
                value: credentials::SecretValue::new(token),
                created_at_ms: now_ms,
            })
        })
        .transpose()?;
    let credential = credentials::CreateCredentialRecord {
        credential_id,
        provider_id: params.provider_id.unwrap_or_else(|| "static".to_owned()),
        provider_kind: credentials::CredentialProviderKind::StaticToken,
        exposure: registry_credential_exposure(params.exposure),
        created_by: crate::gateway::request_context::request_attribution()?,
        display_name: params.display_name,
        subject_hint: params.subject_hint,
        scopes: params.scopes,
        audience: params.audience,
        access_token_secret: secret.as_ref().map(|secret| secret.secret_id.clone()),
        refresh_token_secret: None,
        oauth_client: None,
        metadata: params
            .metadata
            .unwrap_or_else(|| serde_json::Value::Object(Default::default())),
        expires_at_ms: params.expires_at_ms,
        status: credentials::CredentialStatus::Active,
        created_at_ms: now_ms,
    };
    if let Some(secret) = &secret {
        secret.validate().map_err(map_credential_error)?;
    }
    credential
        .clone()
        .into_record()
        .validate()
        .map_err(map_credential_error)?;
    Ok(CredentialDraft {
        secret,
        credential,
        oauth: None,
    })
}

/// What a declaration writes over the token credential that exists: the
/// secret it is expected to still point at (`None` while it has no value),
/// and its declared settings (still pointing at that secret; the caller
/// swaps in a new one when a declared token differs). Refuses what a
/// declaration never changes: another kind of credential, so OAuth, GitHub App
/// and model credentials keep their own refresh and reconnect paths; a credential
/// that is not active, so a revoked one stays revoked; and a different
/// provider label or exposure.
pub(super) fn token_credential_update(
    current: &credentials::CredentialRecord,
    draft: &CredentialDraft,
    now_ms: i64,
) -> Result<
    (
        Option<credentials::SecretId>,
        credentials::TokenCredentialUpdate,
    ),
    AgentApiError,
> {
    let credential_id = &current.credential_id;
    if current.provider_kind != credentials::CredentialProviderKind::StaticToken {
        return Err(AgentApiError::conflict(format!(
            "credential {credential_id} is a {:?} credential; only token credentials can be declared",
            current.provider_kind
        )));
    }
    if current.status != credentials::CredentialStatus::Active {
        return Err(AgentApiError::conflict(format!(
            "credential {credential_id} is not active ({:?}); declare the credential under another id",
            current.status
        )));
    }
    if current.exposure != draft.credential.exposure {
        return Err(AgentApiError::conflict(format!(
            "credential {credential_id} already exists and its exposure cannot change; declare a new credential"
        )));
    }
    if current.provider_id != draft.credential.provider_id {
        return Err(AgentApiError::conflict(format!(
            "credential {credential_id} already exists under provider {}; declare a new credential",
            current.provider_id
        )));
    }
    let expected = current.access_token_secret.clone();
    let update = credentials::TokenCredentialUpdate {
        access_token_secret: expected.clone(),
        display_name: draft.credential.display_name.clone(),
        subject_hint: draft.credential.subject_hint.clone(),
        scopes: draft.credential.scopes.clone(),
        audience: draft.credential.audience.clone(),
        metadata: draft.credential.metadata.clone(),
        expires_at_ms: draft.credential.expires_at_ms,
        updated_at_ms: now_ms,
    };
    Ok((expected, update))
}

/// Store a token credential that does not exist yet: its values first, then
/// the renewal settings of a token set, then the credential that points at
/// them. A failed create removes what it wrote again best-effort, so it does
/// not leave sealed values or orphaned settings behind. A token set needs
/// `clients` to hold its renewal settings.
pub(super) async fn create_token_credential(
    credentials: &dyn credentials::CredentialStore,
    secrets: &dyn credentials::SecretStore,
    clients: Option<&dyn credentials::OAuthClientStore>,
    draft: CredentialDraft,
) -> Result<credentials::CredentialRecord, AgentApiError> {
    let oauth = match (&draft.oauth, clients) {
        (Some(oauth), Some(clients)) => Some((oauth, clients)),
        (Some(_), None) => {
            return Err(AgentApiError::internal(
                "a token set was drafted where renewal settings cannot be stored",
            ));
        }
        (None, _) => None,
    };
    let mut values: Vec<&credentials::PutSecretRecord> = draft.secret.iter().collect();
    if let Some((oauth, _)) = oauth {
        values.extend(&oauth.refresh_secret);
        values.extend(&oauth.client_secret);
    }
    let mut written = Vec::new();
    let mut client_written = false;
    let outcome = 'write: {
        for value in values {
            if let Err(error) = secrets.put_secret(value.clone()).await {
                break 'write Err(error);
            }
            written.push(&value.secret_id);
        }
        if let Some((oauth, clients)) = oauth {
            if let Err(error) = clients.create_oauth_client(oauth.client.clone()).await {
                break 'write Err(error);
            }
            client_written = true;
        }
        credentials
            .create_credential(draft.credential.clone())
            .await
    };
    match outcome {
        Ok(record) => Ok(record),
        Err(error) => {
            if client_written && let Some((oauth, clients)) = oauth {
                let _ = clients.delete_oauth_client(&oauth.client.client_id).await;
            }
            for secret_id in written {
                let _ = secrets.delete_secret(secret_id).await;
            }
            // Renewal settings are keyed by the credential id, so a row left
            // under that id makes the id unavailable.
            if let credentials::CredentialRegistryError::ClientAlreadyExists { .. } = error {
                return Err(AgentApiError::conflict(format!(
                    "credential id {} is in use",
                    draft.credential.credential_id
                )));
            }
            Err(map_credential_error(error))
        }
    }
}

/// Apply a validated declaration of a token credential (see
/// [`CredentialPutParams`]): create it when it is missing, with or
/// without a value; otherwise write its settings and, when a declared token
/// differs from the stored one or the credential has none yet, its value.
/// A declaration without a token keeps the stored value, or its absence.
///
/// In a shared vault the declaration also meets the shared-vault rule
/// before anything is reported, so a dry run refuses what the write would.
/// The store enforces the same rule on the write itself.
pub(super) async fn declare_token_credential(
    credentials: &dyn credentials::CredentialStore,
    secrets: &dyn credentials::SecretStore,
    draft: CredentialDraft,
    dry_run: bool,
    now_ms: i64,
    vault_id: uuid::Uuid,
    shared_vault: bool,
) -> Result<CredentialPutResponse, AgentApiError> {
    let credential_id = draft.credential.credential_id.clone();
    let current = match credentials.read_credential(&credential_id).await {
        Ok(record) => Some(record),
        Err(credentials::CredentialRegistryError::CredentialNotFound { .. }) => None,
        Err(error) => return Err(map_credential_error(error)),
    };
    let outcome = |record, created, secret_replaced| {
        Ok(CredentialPutResponse {
            credential: credential_view(record, vault_id),
            created,
            secret_replaced,
        })
    };
    let Some(current) = current else {
        if shared_vault {
            credentials::validate_shared_vault_credential(
                draft.credential.exposure,
                draft.credential.audience.as_deref(),
            )
            .map_err(map_credential_error)?;
        }
        if dry_run {
            return outcome(draft.credential.into_record(), true, false);
        }
        // A declaration is never a token set, so it writes no renewal settings.
        let record = create_token_credential(credentials, secrets, None, draft).await?;
        return outcome(record, true, false);
    };
    let (expected, update) = token_credential_update(&current, &draft, now_ms)?;
    // The stored token is compared here, where it can be read, so the caller
    // never has to keep a fingerprint of what it last supplied.
    let secret_replaced = match (&draft.secret, &expected) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(declared), Some(expected)) => {
            let (_, stored) = secrets
                .read_secret(expected)
                .await
                .map_err(map_credential_error)?;
            credentials::secret_sha256_hex(stored.expose())
                != credentials::secret_sha256_hex(declared.value.expose())
        }
    };
    let replacement = draft.secret.as_ref().filter(|_| secret_replaced);
    let update = credentials::TokenCredentialUpdate {
        access_token_secret: match replacement {
            Some(secret) => Some(secret.secret_id.clone()),
            None => expected.clone(),
        },
        ..update
    };
    let declared = update.apply(&current);
    declared.validate().map_err(map_credential_error)?;
    if shared_vault {
        declared
            .validate_for_shared_vault()
            .map_err(map_credential_error)?;
    }
    let unchanged = !secret_replaced && {
        let mut same_time = declared.clone();
        same_time.updated_at_ms = current.updated_at_ms;
        same_time == current
    };
    if unchanged {
        return outcome(current, false, false);
    }
    if dry_run {
        return outcome(declared, false, secret_replaced);
    }
    if let Some(secret) = replacement {
        secrets
            .put_secret(secret.clone())
            .await
            .map_err(map_credential_error)?;
    }
    // Write only if nobody changed the value since the read (including
    // giving a credential without a value its first), so two concurrent
    // declarations never strand each other's secrets.
    let written = credentials
        .update_token_credential(&credential_id, expected.as_ref(), update)
        .await;
    let record = match written {
        Ok(Some(record)) => record,
        other => {
            if let Some(secret) = replacement {
                let _ = secrets.delete_secret(&secret.secret_id).await;
            }
            return Err(match other {
                Ok(_) => AgentApiError::conflict(format!(
                    "credential {credential_id} was changed while it was being declared; retry"
                )),
                Err(error) => map_credential_error(error),
            });
        }
    };
    // The old value is unreferenced now. A failed delete leaves an
    // unreachable sealed value behind, never a broken credential.
    if secret_replaced
        && let Some(expected) = &expected
        && let Err(error) = secrets.delete_secret(expected).await
    {
        tracing::warn!(credential_id = %credential_id, %error, "could not delete a replaced credential value");
    }
    outcome(record, false, secret_replaced)
}

/// A credential as reads return it, naming the vault that holds it.
pub(super) fn credential_view(
    record: credentials::CredentialRecord,
    vault_id: uuid::Uuid,
) -> api::CredentialView {
    api::CredentialView {
        vault: vault_id.to_string(),
        credential_id: record.credential_id.as_str().to_owned(),
        provider_id: record.provider_id,
        provider_kind: api_credential_provider_kind(record.provider_kind),
        exposure: api_credential_exposure(record.exposure),
        created_by: record.created_by,
        display_name: record.display_name,
        subject_hint: record.subject_hint,
        scopes: record.scopes,
        audience: record.audience,
        has_secret: record.access_token_secret.is_some(),
        has_refresh_token: record.refresh_token_secret.is_some(),
        expires_at_ms: record.expires_at_ms,
        status: api_credential_status(record.status),
        metadata: record.metadata,
        last_leased_at_ms: record.last_leased_at_ms,
        lease_count: record.lease_count,
        created_at_ms: record.created_at_ms,
        updated_at_ms: record.updated_at_ms,
    }
}

pub(super) fn require_retrievable_credential(
    credential: &credentials::CredentialRecord,
) -> Result<(), AgentApiError> {
    if credential.exposure == credentials::CredentialExposure::Retrievable {
        Ok(())
    } else {
        Err(AgentApiError::rejected(format!(
            "credential {} is brokered and cannot be leased",
            credential.credential_id
        )))
    }
}

/// A shared vault holds model providers that authenticate with their own
/// API key, or need none. A model provider that uses an OAuth credential is
/// configured per universe, so it belongs in the universe's own vault.
pub(super) fn refuse_model_oauth_in_shared_vault(
    shared_vault: bool,
    config: &credentials::CredentialProviderConfig,
) -> Result<(), AgentApiError> {
    if shared_vault && matches!(config, credentials::CredentialProviderConfig::ModelOAuth(_)) {
        return Err(AgentApiError::invalid_request(
            "a shared vault takes model providers with an API key or without authentication; \
             declare a provider that uses a sign-in credential in a universe's own vault",
        ));
    }
    Ok(())
}

pub(super) fn map_credential_broker_error(
    error: credentials::CredentialBrokerError,
) -> AgentApiError {
    match error {
        credentials::CredentialBrokerError::CredentialNotFound { credential_id } => {
            AgentApiError::not_found(format!("credential not found: {credential_id}"))
        }
        credentials::CredentialBrokerError::CredentialNotActive { .. }
        | credentials::CredentialBrokerError::CredentialExpired { .. }
        | credentials::CredentialBrokerError::AudienceMismatch { .. }
        | credentials::CredentialBrokerError::ValueNotSet { .. }
        | credentials::CredentialBrokerError::SecretMissing { .. }
        | credentials::CredentialBrokerError::RefreshFailed { .. }
        | credentials::CredentialBrokerError::MintFailed { .. }
        | credentials::CredentialBrokerError::SourceNotConfigured { .. } => {
            AgentApiError::rejected(error.to_string())
        }
        credentials::CredentialBrokerError::Store { message } => AgentApiError::internal(message),
    }
}

/// The vault a provider is written to, and its `bindable` default there.
#[derive(Clone, Copy, Debug)]
pub(super) struct ProviderVault {
    pub(super) vault_id: uuid::Uuid,
    pub(super) bindable_default: bool,
}

/// A reference naming a vault the universe does not have is a bad request;
/// a failed lookup is the runtime's.
pub(crate) fn map_reference_vault_error(
    error: crate::credential_vaults::ReferenceVaultError,
) -> AgentApiError {
    match error {
        crate::credential_vaults::ReferenceVaultError::NotAttached { .. } => {
            AgentApiError::invalid_request(error.to_string())
        }
        crate::credential_vaults::ReferenceVaultError::Lookup { message } => {
            AgentApiError::internal(message)
        }
    }
}

pub(crate) fn map_credential_error(error: credentials::CredentialRegistryError) -> AgentApiError {
    match error {
        credentials::CredentialRegistryError::CredentialAlreadyExists { credential_id } => {
            AgentApiError::conflict(format!("credential already exists: {credential_id}"))
        }
        credentials::CredentialRegistryError::CredentialNotFound { credential_id } => {
            AgentApiError::not_found(format!("credential not found: {credential_id}"))
        }
        credentials::CredentialRegistryError::SecretAlreadyExists { secret_id } => {
            AgentApiError::conflict(format!("secret already exists: {secret_id}"))
        }
        credentials::CredentialRegistryError::SecretNotFound { secret_id } => {
            AgentApiError::not_found(format!("secret not found: {secret_id}"))
        }
        credentials::CredentialRegistryError::ClientAlreadyExists { client_id } => {
            AgentApiError::conflict(format!("oauth client already exists: {client_id}"))
        }
        credentials::CredentialRegistryError::ClientNotFound { client_id } => {
            AgentApiError::not_found(format!("oauth client not found: {client_id}"))
        }
        credentials::CredentialRegistryError::ProviderAlreadyExists { provider_id } => {
            AgentApiError::conflict(format!("credential provider already exists: {provider_id}"))
        }
        credentials::CredentialRegistryError::ProviderNotFound { provider_id } => {
            AgentApiError::not_found(format!("credential provider not found: {provider_id}"))
        }
        credentials::CredentialRegistryError::InvalidInput { message } => {
            AgentApiError::invalid_request(message)
        }
        credentials::CredentialRegistryError::Store { message } => AgentApiError::internal(message),
    }
}

/// MCP-specific credential compatibility for a universe server credential: the credential
/// must be active, its provider-kind class must match the server auth policy,
/// and its audience (when bound) must cover the server URL and configured OAuth
/// resource. Universe equality holds by construction: the gateway's credential and
/// catalog stores are bound to the same universe.
pub(super) fn validate_mcp_credential_for_server(
    record: &mcp::McpServerRecord,
    credential: &credentials::CredentialRecord,
) -> Result<(), AgentApiError> {
    if credential.status != credentials::CredentialStatus::Active {
        return Err(AgentApiError::rejected(format!(
            "credential {} is not active: {:?}",
            credential.credential_id, credential.status
        )));
    }

    let kind_compatible = match &record.auth_policy {
        mcp::McpServerAuthPolicy::None => false,
        mcp::McpServerAuthPolicy::OptionalBearer | mcp::McpServerAuthPolicy::RequiredBearer => {
            credential.provider_kind == credentials::CredentialProviderKind::StaticToken
        }
        mcp::McpServerAuthPolicy::OptionalOAuth { .. }
        | mcp::McpServerAuthPolicy::RequiredOAuth { .. } => {
            credential.provider_kind == credentials::CredentialProviderKind::McpOAuth
        }
    };
    if !kind_compatible {
        return Err(AgentApiError::rejected(format!(
            "credential {} provider kind {:?} is not compatible with MCP server {} auth policy",
            credential.credential_id, credential.provider_kind, record.server_id
        )));
    }

    if let Some(audience) = &credential.audience {
        if !credentials::audience_covers(audience, &record.server_url) {
            // This text can reach the model and session context through the notice on
            // unavailable servers, so it names the credential and not the URL.
            return Err(AgentApiError::rejected(format!(
                "credential {} audience does not cover this MCP server's URL",
                credential.credential_id
            )));
        }
        let oauth_resource = match &record.auth_policy {
            mcp::McpServerAuthPolicy::OptionalOAuth { resource, .. }
            | mcp::McpServerAuthPolicy::RequiredOAuth { resource, .. } => Some(resource),
            _ => None,
        };
        if let Some(resource) = oauth_resource
            && !credentials::audience_covers(audience, resource)
        {
            return Err(AgentApiError::rejected(format!(
                "credential {} audience does not cover this MCP server's OAuth resource",
                credential.credential_id
            )));
        }
    }
    Ok(())
}

pub(super) fn api_credential_provider_kind(
    value: credentials::CredentialProviderKind,
) -> api::CredentialProviderKind {
    match value {
        credentials::CredentialProviderKind::StaticToken => {
            api::CredentialProviderKind::StaticToken
        }
        credentials::CredentialProviderKind::McpOAuth => api::CredentialProviderKind::McpOAuth,
        credentials::CredentialProviderKind::GitHubApp => api::CredentialProviderKind::GitHubApp,
        credentials::CredentialProviderKind::CustomOAuth => {
            api::CredentialProviderKind::CustomOAuth
        }
        credentials::CredentialProviderKind::ModelApiKey => {
            api::CredentialProviderKind::ModelApiKey
        }
        credentials::CredentialProviderKind::ModelOAuth => api::CredentialProviderKind::ModelOAuth,
        credentials::CredentialProviderKind::ModelEndpoint => {
            api::CredentialProviderKind::ModelEndpoint
        }
    }
}

fn api_credential_exposure(value: credentials::CredentialExposure) -> api::CredentialExposure {
    match value {
        credentials::CredentialExposure::Brokered => api::CredentialExposure::Brokered,
        credentials::CredentialExposure::Retrievable => api::CredentialExposure::Retrievable,
    }
}

pub(super) fn registry_credential_exposure(
    value: api::CredentialExposure,
) -> credentials::CredentialExposure {
    match value {
        api::CredentialExposure::Brokered => credentials::CredentialExposure::Brokered,
        api::CredentialExposure::Retrievable => credentials::CredentialExposure::Retrievable,
    }
}

fn api_credential_status(value: credentials::CredentialStatus) -> api::CredentialStatus {
    match value {
        credentials::CredentialStatus::Active => api::CredentialStatus::Active,
        credentials::CredentialStatus::NeedsReauth => api::CredentialStatus::NeedsReauth,
        credentials::CredentialStatus::Revoked => api::CredentialStatus::Revoked,
        credentials::CredentialStatus::Failed => api::CredentialStatus::Failed,
    }
}

pub(super) fn registry_credential_status_for_filter(
    value: api::CredentialStatus,
) -> credentials::CredentialStatus {
    match value {
        api::CredentialStatus::Active => credentials::CredentialStatus::Active,
        api::CredentialStatus::NeedsReauth => credentials::CredentialStatus::NeedsReauth,
        api::CredentialStatus::Revoked => credentials::CredentialStatus::Revoked,
        api::CredentialStatus::Failed => credentials::CredentialStatus::Failed,
    }
}
