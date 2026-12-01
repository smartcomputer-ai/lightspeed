use super::*;

pub(super) fn parse_credential_grant_id(
    grant_id: String,
) -> Result<credentials::CredentialGrantId, AgentApiError> {
    credentials::CredentialGrantId::try_new(grant_id).map_err(|error| {
        AgentApiError::invalid_request(format!("invalid credential grant id: {error}"))
    })
}

/// A token credential as declared or imported: the grant, and the value it
/// points at unless it was declared without one.
pub(super) struct CredentialGrantImportDraft {
    pub(super) secret: Option<credentials::PutSecretRecord>,
    pub(super) grant: credentials::CreateCredentialGrantRecord,
}

/// An import always carries its token; it is validated exactly as a
/// declaration is, so the rules cannot drift.
pub(super) fn credential_grant_import_draft(
    params: CredentialGrantImportParams,
    now_ms: i64,
) -> Result<CredentialGrantImportDraft, AgentApiError> {
    let grant_id = params
        .grant_id
        .unwrap_or_else(|| format!("authgrant_{}", uuid::Uuid::new_v4().simple()));
    credential_grant_put_draft(
        CredentialGrantPutParams {
            grant_id,
            provider_id: params.provider_id,
            exposure: params.exposure,
            token: Some(params.token),
            display_name: params.display_name,
            subject_hint: params.subject_hint,
            scopes: params.scopes,
            audience: params.audience,
            expires_at_ms: params.expires_at_ms,
            metadata: params.metadata,
            dry_run: false,
        },
        now_ms,
    )
}

pub(super) fn credential_grant_put_draft(
    params: CredentialGrantPutParams,
    now_ms: i64,
) -> Result<CredentialGrantImportDraft, AgentApiError> {
    let grant_id = parse_credential_grant_id(params.grant_id)?;
    let secret = params
        .token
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
    let grant = credentials::CreateCredentialGrantRecord {
        grant_id,
        provider_id: params.provider_id.unwrap_or_else(|| "static".to_owned()),
        provider_kind: credentials::CredentialProviderKind::StaticToken,
        exposure: registry_credential_grant_exposure(params.exposure),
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
        status: credentials::CredentialGrantStatus::Active,
        created_at_ms: now_ms,
    };
    if let Some(secret) = &secret {
        secret.validate().map_err(map_credential_error)?;
    }
    grant
        .clone()
        .into_record()
        .validate()
        .map_err(map_credential_error)?;
    Ok(CredentialGrantImportDraft { secret, grant })
}

/// What a declaration writes over the token credential that exists: the
/// secret it is expected to still point at (`None` while it has no value),
/// and its declared settings (still pointing at that secret; the caller
/// swaps in a new one when a declared token differs). Refuses what a
/// declaration never changes: another kind of grant, so OAuth, GitHub App
/// and model grants keep their own refresh and reconnect paths; a credential
/// that is not active, so a revoked one stays revoked; and a different
/// provider label or exposure.
pub(super) fn token_credential_update(
    current: &credentials::CredentialGrantRecord,
    draft: &CredentialGrantImportDraft,
    now_ms: i64,
) -> Result<
    (
        Option<credentials::SecretId>,
        credentials::TokenCredentialUpdate,
    ),
    AgentApiError,
> {
    let grant_id = &current.grant_id;
    if current.provider_kind != credentials::CredentialProviderKind::StaticToken {
        return Err(AgentApiError::conflict(format!(
            "credential grant {grant_id} is a {:?} credential; only token credentials can be declared",
            current.provider_kind
        )));
    }
    if current.status != credentials::CredentialGrantStatus::Active {
        return Err(AgentApiError::conflict(format!(
            "credential grant {grant_id} is not active ({:?}); declare the credential under another id",
            current.status
        )));
    }
    if current.exposure != draft.grant.exposure {
        return Err(AgentApiError::conflict(format!(
            "credential grant {grant_id} already exists and its exposure cannot change; declare a new credential"
        )));
    }
    if current.provider_id != draft.grant.provider_id {
        return Err(AgentApiError::conflict(format!(
            "credential grant {grant_id} already exists under provider {}; declare a new credential",
            current.provider_id
        )));
    }
    let expected = current.access_token_secret.clone();
    let update = credentials::TokenCredentialUpdate {
        access_token_secret: expected.clone(),
        display_name: draft.grant.display_name.clone(),
        subject_hint: draft.grant.subject_hint.clone(),
        scopes: draft.grant.scopes.clone(),
        audience: draft.grant.audience.clone(),
        metadata: draft.grant.metadata.clone(),
        expires_at_ms: draft.grant.expires_at_ms,
        updated_at_ms: now_ms,
    };
    Ok((expected, update))
}

/// Store a token credential that does not exist yet, with its value first
/// when it has one. A failed create removes that value again best-effort, so
/// it does not leave sealed values behind.
pub(super) async fn create_token_credential(
    grants: &dyn credentials::CredentialGrantStore,
    secrets: &dyn credentials::SecretStore,
    draft: CredentialGrantImportDraft,
) -> Result<credentials::CredentialGrantRecord, AgentApiError> {
    if let Some(secret) = &draft.secret {
        secrets
            .put_secret(secret.clone())
            .await
            .map_err(map_credential_error)?;
    }
    match grants.create_grant(draft.grant).await {
        Ok(record) => Ok(record),
        Err(error) => {
            if let Some(secret) = &draft.secret {
                let _ = secrets.delete_secret(&secret.secret_id).await;
            }
            Err(map_credential_error(error))
        }
    }
}

/// Apply a validated declaration of a token credential (see
/// [`CredentialGrantPutParams`]): create it when it is missing, with or
/// without a value; otherwise write its settings and, when a declared token
/// differs from the stored one or the credential has none yet, its value.
/// A declaration without a token keeps the stored value, or its absence.
pub(super) async fn declare_token_credential(
    grants: &dyn credentials::CredentialGrantStore,
    secrets: &dyn credentials::SecretStore,
    draft: CredentialGrantImportDraft,
    dry_run: bool,
    now_ms: i64,
) -> Result<CredentialGrantPutResponse, AgentApiError> {
    let grant_id = draft.grant.grant_id.clone();
    let current = match grants.read_grant(&grant_id).await {
        Ok(record) => Some(record),
        Err(credentials::CredentialRegistryError::GrantNotFound { .. }) => None,
        Err(error) => return Err(map_credential_error(error)),
    };
    let outcome = |record, created, token_replaced| {
        Ok(CredentialGrantPutResponse {
            grant: credential_grant_view(record),
            created,
            token_replaced,
        })
    };
    let Some(current) = current else {
        if dry_run {
            return outcome(draft.grant.into_record(), true, false);
        }
        let record = create_token_credential(grants, secrets, draft).await?;
        return outcome(record, true, false);
    };
    let (expected, update) = token_credential_update(&current, &draft, now_ms)?;
    // The stored token is compared here, where it can be read, so the caller
    // never has to keep a fingerprint of what it last supplied.
    let token_replaced = match (&draft.secret, &expected) {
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
    let replacement = draft.secret.as_ref().filter(|_| token_replaced);
    let update = credentials::TokenCredentialUpdate {
        access_token_secret: match replacement {
            Some(secret) => Some(secret.secret_id.clone()),
            None => expected.clone(),
        },
        ..update
    };
    let declared = update.apply(&current);
    declared.validate().map_err(map_credential_error)?;
    let unchanged = !token_replaced && {
        let mut same_time = declared.clone();
        same_time.updated_at_ms = current.updated_at_ms;
        same_time == current
    };
    if unchanged {
        return outcome(current, false, false);
    }
    if dry_run {
        return outcome(declared, false, token_replaced);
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
    let written = grants
        .update_token_credential(&grant_id, expected.as_ref(), update)
        .await;
    let record = match written {
        Ok(Some(record)) => record,
        other => {
            if let Some(secret) = replacement {
                let _ = secrets.delete_secret(&secret.secret_id).await;
            }
            return Err(match other {
                Ok(_) => AgentApiError::conflict(format!(
                    "credential grant {grant_id} was changed while it was being declared; retry"
                )),
                Err(error) => map_credential_error(error),
            });
        }
    };
    // The old value is unreferenced now. A failed delete leaves an
    // unreachable sealed value behind, never a broken credential.
    if token_replaced
        && let Some(expected) = &expected
        && let Err(error) = secrets.delete_secret(expected).await
    {
        tracing::warn!(grant_id = %grant_id, %error, "could not delete a replaced credential value");
    }
    outcome(record, false, token_replaced)
}

pub(super) fn credential_grant_view(
    record: credentials::CredentialGrantRecord,
) -> api::CredentialGrantView {
    api::CredentialGrantView {
        grant_id: record.grant_id.as_str().to_owned(),
        provider_id: record.provider_id,
        provider_kind: api_credential_provider_kind(record.provider_kind),
        exposure: api_credential_grant_exposure(record.exposure),
        created_by: record.created_by,
        display_name: record.display_name,
        subject_hint: record.subject_hint,
        scopes: record.scopes,
        audience: record.audience,
        has_access_token: record.access_token_secret.is_some(),
        has_refresh_token: record.refresh_token_secret.is_some(),
        expires_at_ms: record.expires_at_ms,
        status: api_credential_grant_status(record.status),
        metadata: record.metadata,
        last_leased_at_ms: record.last_leased_at_ms,
        lease_count: record.lease_count,
        created_at_ms: record.created_at_ms,
        updated_at_ms: record.updated_at_ms,
    }
}

pub(super) fn require_retrievable_grant(
    grant: &credentials::CredentialGrantRecord,
) -> Result<(), AgentApiError> {
    if grant.exposure == credentials::CredentialGrantExposure::Retrievable {
        Ok(())
    } else {
        Err(AgentApiError::rejected(format!(
            "credential grant {} is brokered and cannot be leased",
            grant.grant_id
        )))
    }
}

pub(super) fn map_credential_broker_error(
    error: credentials::CredentialBrokerError,
) -> AgentApiError {
    match error {
        credentials::CredentialBrokerError::GrantNotFound { grant_id } => {
            AgentApiError::not_found(format!("credential grant not found: {grant_id}"))
        }
        credentials::CredentialBrokerError::GrantNotActive { .. }
        | credentials::CredentialBrokerError::GrantExpired { .. }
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

pub(crate) fn map_credential_error(error: credentials::CredentialRegistryError) -> AgentApiError {
    match error {
        credentials::CredentialRegistryError::GrantAlreadyExists { grant_id } => {
            AgentApiError::conflict(format!("credential grant already exists: {grant_id}"))
        }
        credentials::CredentialRegistryError::GrantNotFound { grant_id } => {
            AgentApiError::not_found(format!("credential grant not found: {grant_id}"))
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
        credentials::CredentialRegistryError::FlowAlreadyExists { flow_id } => {
            AgentApiError::conflict(format!("credential flow already exists: {flow_id}"))
        }
        credentials::CredentialRegistryError::FlowNotFound { flow_id } => {
            AgentApiError::not_found(format!("credential flow not found: {flow_id}"))
        }
        credentials::CredentialRegistryError::FlowAlreadyConsumed { flow_id } => {
            AgentApiError::conflict(format!("credential flow was already consumed: {flow_id}"))
        }
        credentials::CredentialRegistryError::FlowAlreadyCompleted { flow_id } => {
            AgentApiError::conflict(format!("credential flow was already completed: {flow_id}"))
        }
        credentials::CredentialRegistryError::FlowExpired { flow_id } => {
            AgentApiError::rejected(format!("credential flow is expired: {flow_id}"))
        }
        credentials::CredentialRegistryError::UnknownCallbackState => {
            AgentApiError::rejected("authorization callback state is unknown or no longer valid")
        }
        credentials::CredentialRegistryError::InvalidInput { message } => {
            AgentApiError::invalid_request(message)
        }
        credentials::CredentialRegistryError::Store { message } => AgentApiError::internal(message),
    }
}

/// MCP-specific grant compatibility for a universe server credential: the grant
/// must be active, its provider-kind class must match the server auth policy,
/// and its audience (when bound) must cover the server URL and configured OAuth
/// resource. Universe equality holds by construction: the gateway's grant and
/// catalog stores are bound to the same universe.
pub(super) fn validate_mcp_grant_for_server(
    record: &mcp::McpServerRecord,
    grant: &credentials::CredentialGrantRecord,
) -> Result<(), AgentApiError> {
    if grant.status != credentials::CredentialGrantStatus::Active {
        return Err(AgentApiError::rejected(format!(
            "credential grant {} is not active: {:?}",
            grant.grant_id, grant.status
        )));
    }

    let kind_compatible = match &record.auth_policy {
        mcp::McpServerAuthPolicy::None => false,
        mcp::McpServerAuthPolicy::OptionalBearer | mcp::McpServerAuthPolicy::RequiredBearer => {
            grant.provider_kind == credentials::CredentialProviderKind::StaticToken
        }
        mcp::McpServerAuthPolicy::OptionalOAuth { .. }
        | mcp::McpServerAuthPolicy::RequiredOAuth { .. } => {
            grant.provider_kind == credentials::CredentialProviderKind::McpOAuth
        }
    };
    if !kind_compatible {
        return Err(AgentApiError::rejected(format!(
            "credential grant {} provider kind {:?} is not compatible with MCP server {} auth policy",
            grant.grant_id, grant.provider_kind, record.server_id
        )));
    }

    if let Some(audience) = &grant.audience {
        if !credentials::audience_covers(audience, &record.server_url) {
            // This text can reach the model and session context through the notice on
            // unavailable servers, so it names the grant and not the URL.
            return Err(AgentApiError::rejected(format!(
                "credential grant {} audience does not cover this MCP server's URL",
                grant.grant_id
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
                "credential grant {} audience does not cover this MCP server's OAuth resource",
                grant.grant_id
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

fn api_credential_grant_exposure(
    value: credentials::CredentialGrantExposure,
) -> api::CredentialGrantExposure {
    match value {
        credentials::CredentialGrantExposure::Brokered => api::CredentialGrantExposure::Brokered,
        credentials::CredentialGrantExposure::Retrievable => {
            api::CredentialGrantExposure::Retrievable
        }
    }
}

pub(super) fn registry_credential_grant_exposure(
    value: api::CredentialGrantExposure,
) -> credentials::CredentialGrantExposure {
    match value {
        api::CredentialGrantExposure::Brokered => credentials::CredentialGrantExposure::Brokered,
        api::CredentialGrantExposure::Retrievable => {
            credentials::CredentialGrantExposure::Retrievable
        }
    }
}

fn api_credential_grant_status(
    value: credentials::CredentialGrantStatus,
) -> api::CredentialGrantStatus {
    match value {
        credentials::CredentialGrantStatus::Active => api::CredentialGrantStatus::Active,
        credentials::CredentialGrantStatus::NeedsReauth => api::CredentialGrantStatus::NeedsReauth,
        credentials::CredentialGrantStatus::Revoked => api::CredentialGrantStatus::Revoked,
        credentials::CredentialGrantStatus::Failed => api::CredentialGrantStatus::Failed,
    }
}

pub(super) fn registry_credential_grant_status_for_filter(
    value: api::CredentialGrantStatus,
) -> credentials::CredentialGrantStatus {
    match value {
        api::CredentialGrantStatus::Active => credentials::CredentialGrantStatus::Active,
        api::CredentialGrantStatus::NeedsReauth => credentials::CredentialGrantStatus::NeedsReauth,
        api::CredentialGrantStatus::Revoked => credentials::CredentialGrantStatus::Revoked,
        api::CredentialGrantStatus::Failed => credentials::CredentialGrantStatus::Failed,
    }
}
