-- A stored credential record is a credential. Its table, its columns, the
-- columns that refer to it, their constraints and indexes, the source kinds
-- of an environment binding, and the stored documents that name a credential
-- take that name. Ids already stored keep their values.

-- The credential table. Renaming an index-backed constraint renames its
-- index too.
ALTER TABLE credentials_grants RENAME TO credentials;
ALTER TABLE credentials RENAME COLUMN grant_id TO credential_id;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_pkey TO credentials_pkey;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_vault_fk TO credentials_vault_fk;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_grant_id_format TO credentials_credential_id_format;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_provider_id_not_empty TO credentials_provider_id_not_empty;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_provider_kind_known TO credentials_provider_kind_known;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_display_name_not_empty TO credentials_display_name_not_empty;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_subject_hint_not_empty TO credentials_subject_hint_not_empty;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_audience_not_empty TO credentials_audience_not_empty;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_status_known TO credentials_status_known;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_exposure_known TO credentials_exposure_known;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_last_leased_at_ms_nonnegative TO credentials_last_leased_at_ms_nonnegative;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_lease_count_nonnegative TO credentials_lease_count_nonnegative;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_metadata_is_object TO credentials_metadata_is_object;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_expires_at_ms_nonnegative TO credentials_expires_at_ms_nonnegative;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_created_at_ms_nonnegative TO credentials_created_at_ms_nonnegative;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_updated_at_ms_nonnegative TO credentials_updated_at_ms_nonnegative;
ALTER TABLE credentials RENAME CONSTRAINT credentials_grants_updated_after_created TO credentials_updated_after_created;
ALTER INDEX credentials_grants_status_idx RENAME TO credentials_status_idx;
ALTER INDEX credentials_grants_provider_idx RENAME TO credentials_provider_idx;

-- A flow records the exposure of the credential it creates, and then the
-- credential.
ALTER TABLE credentials_flows RENAME COLUMN grant_id TO credential_id;
ALTER TABLE credentials_flows RENAME COLUMN grant_exposure TO credential_exposure;
ALTER TABLE credentials_flows
    RENAME CONSTRAINT credentials_flows_grant_exposure_known TO credentials_flows_credential_exposure_known;

ALTER TABLE credentials_provider_headers RENAME COLUMN grant_id TO credential_id;
ALTER TABLE credentials_provider_headers
    RENAME CONSTRAINT credentials_provider_headers_grant_fk TO credentials_provider_headers_credential_fk;
ALTER TABLE credentials_provider_headers
    RENAME CONSTRAINT credentials_provider_headers_secret_names_require_grant
    TO credentials_provider_headers_secret_names_require_credential;
ALTER INDEX credentials_provider_headers_grant_idx RENAME TO credentials_provider_headers_credential_idx;

ALTER TABLE mcp_servers RENAME COLUMN auth_grant_id TO credential_id;
ALTER TABLE mcp_servers RENAME COLUMN auth_grant_vault_id TO credential_vault_id;
ALTER TABLE mcp_servers RENAME CONSTRAINT mcp_servers_auth_grant_fk TO mcp_servers_credential_fk;
ALTER TABLE mcp_servers RENAME CONSTRAINT mcp_servers_auth_grant_vault_fk TO mcp_servers_credential_vault_fk;
ALTER TABLE mcp_servers RENAME CONSTRAINT mcp_servers_auth_grant_vault_pair TO mcp_servers_credential_vault_pair;
ALTER TABLE mcp_servers
    RENAME CONSTRAINT mcp_servers_no_auth_grant_without_policy TO mcp_servers_no_credential_without_policy;
ALTER INDEX mcp_servers_auth_grant_idx RENAME TO mcp_servers_credential_idx;
ALTER INDEX mcp_servers_auth_grant_vault_idx RENAME TO mcp_servers_credential_vault_idx;

ALTER TABLE mcp_server_headers RENAME COLUMN grant_id TO credential_id;
ALTER TABLE mcp_server_headers RENAME COLUMN grant_vault_id TO credential_vault_id;
ALTER TABLE mcp_server_headers RENAME CONSTRAINT mcp_server_headers_grant_fk TO mcp_server_headers_credential_fk;
ALTER TABLE mcp_server_headers
    RENAME CONSTRAINT mcp_server_headers_grant_vault_fk TO mcp_server_headers_credential_vault_fk;
ALTER TABLE mcp_server_headers
    RENAME CONSTRAINT mcp_server_headers_grant_vault_pair TO mcp_server_headers_credential_vault_pair;
ALTER INDEX mcp_server_headers_grant_idx RENAME TO mcp_server_headers_credential_idx;
ALTER INDEX mcp_server_headers_grant_vault_idx RENAME TO mcp_server_headers_credential_vault_idx;

-- An environment binding's source is a credential or a provider's key.
ALTER TABLE environment_credentials RENAME COLUMN grant_id TO credential_id;
ALTER TABLE environment_credentials RENAME COLUMN auth_provider_id TO provider_id;
ALTER TABLE environment_credentials
    RENAME CONSTRAINT environment_credentials_grant_fk TO environment_credentials_credential_fk;
ALTER INDEX environment_credentials_grant_idx RENAME TO environment_credentials_credential_idx;
ALTER TABLE environment_credentials
    DROP CONSTRAINT environment_credentials_source_kind_known,
    DROP CONSTRAINT environment_credentials_source_exactly_one;
UPDATE environment_credentials
SET source_kind = CASE source_kind
    WHEN 'auth_grant' THEN 'credential'
    WHEN 'auth_provider_credential' THEN 'provider_key'
    ELSE source_kind
END;
ALTER TABLE environment_credentials
    ADD CONSTRAINT environment_credentials_source_kind_known
        CHECK (source_kind IN ('credential', 'provider_key')),
    ADD CONSTRAINT environment_credentials_source_exactly_one CHECK (
        (source_kind = 'credential' AND credential_id IS NOT NULL AND provider_id IS NULL)
        OR (source_kind = 'provider_key' AND credential_id IS NULL AND provider_id IS NOT NULL)
    );

-- Stored documents that name a credential. A model OAuth provider's
-- configuration names the credential whose token it sends; a webhook
-- trigger's verification and an HTTP poll trigger's auth name the credential
-- they lease. Bot documents, trigger secrets and cursors, MCP auth metadata
-- and profiles name none; recorded session events stay as they were written.
UPDATE credentials_providers
SET config_json = (config_json - 'grant_id')
    || jsonb_build_object('credential_id', config_json -> 'grant_id')
WHERE config_json ? 'grant_id';

UPDATE bot_triggers
SET document_json = jsonb_set(
    document_json,
    '{verification}',
    ((document_json -> 'verification') - 'grantId')
        || jsonb_build_object('credentialId', document_json -> 'verification' -> 'grantId')
)
WHERE jsonb_typeof(document_json -> 'verification') = 'object'
  AND document_json -> 'verification' ? 'grantId';

UPDATE bot_triggers
SET document_json = jsonb_set(
    document_json,
    '{source,auth}',
    ((document_json -> 'source' -> 'auth') - 'grantId')
        || jsonb_build_object('credentialId', document_json -> 'source' -> 'auth' -> 'grantId')
)
WHERE jsonb_typeof(document_json -> 'source' -> 'auth') = 'object'
  AND document_json -> 'source' -> 'auth' ? 'grantId';

COMMENT ON TABLE credentials IS
    'Vault-scoped credentials referencing credentials_secrets; never stores token values.';
COMMENT ON COLUMN credentials.audience IS
    'Normalized resource the credential is bound to (for MCP: the server resource URL). NULL means unrestricted.';
COMMENT ON COLUMN credentials.oauth_client_id IS
    'OAuth client configuration the credential was minted through; used for refresh.';
COMMENT ON COLUMN credentials.exposure IS
    'Creation-time authority, immutable through the service: brokered credentials stay inside the token broker; only retrievable credentials may be leased to trusted services or injected into environments.';
COMMENT ON COLUMN credentials_provider_headers.credential_id IS
    'Credential in the provider''s vault whose token is resolved per request and sent raw; the token never enters this table.';
COMMENT ON COLUMN mcp_servers.auth_policy IS
    'Non-secret MCP auth requirement hint. Credentials and token refresh are owned by the credential registry.';
COMMENT ON COLUMN mcp_servers.credential_id IS
    'Credential selected by this configured MCP server, in the vault credential_vault_id; sessions never override this binding.';
COMMENT ON COLUMN mcp_servers.credential_vault_id IS
    'The universe vault holding credential_id; set exactly when credential_id is.';
COMMENT ON COLUMN mcp_server_headers.credential_id IS
    'Credential whose token is resolved per request and sent raw; the token never enters this table.';
COMMENT ON COLUMN mcp_server_headers.credential_vault_id IS
    'The universe vault holding credential_id; set exactly when credential_id is.';
COMMENT ON TABLE environment_credentials IS
    'Universe-owned credential bindings for an environment: a retrievable credential or the API key of a model API key provider.';
COMMENT ON COLUMN environment_credentials.source_vault_id IS
    'The universe vault holding the bound credential or provider.';
