-- Credential vaults. Credentials and model providers belong to a vault
-- instead of a universe. Every universe has its own vault, with the
-- universe's id, created and removed with it. A shared vault stands alone and
-- is attached to universes through their ordered vault lists.

CREATE TABLE credentials_vaults (
    vault_id uuid PRIMARY KEY,
    -- Set for a universe's own vault, and then equal to vault_id.
    universe_id uuid UNIQUE
        REFERENCES universes (universe_id) ON DELETE CASCADE,
    -- Set for a shared vault only: a deployment-unique URL label.
    handle text,
    display_name text,
    metadata_json jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at_ms bigint NOT NULL,
    updated_at_ms bigint NOT NULL,

    CONSTRAINT credentials_vaults_own_vault_id
        CHECK (universe_id IS NULL OR universe_id = vault_id),
    CONSTRAINT credentials_vaults_shared_has_handle
        CHECK ((universe_id IS NULL) = (handle IS NOT NULL)),
    CONSTRAINT credentials_vaults_handle_format CHECK (
        handle IS NULL OR (
            handle ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'
            AND handle !~ '^[0-9a-f]{32}$'
            AND handle !~ '^[0-9a-f]{8}-([0-9a-f]{4}-){3}[0-9a-f]{12}$'
        )
    ),
    CONSTRAINT credentials_vaults_display_name_len
        CHECK (display_name IS NULL OR char_length(display_name) BETWEEN 1 AND 120),
    CONSTRAINT credentials_vaults_metadata_object
        CHECK (jsonb_typeof(metadata_json) = 'object'),
    CONSTRAINT credentials_vaults_created_at_ms_nonnegative
        CHECK (created_at_ms >= 0),
    CONSTRAINT credentials_vaults_updated_after_created
        CHECK (updated_at_ms >= created_at_ms)
);

CREATE UNIQUE INDEX credentials_vaults_handle_key
    ON credentials_vaults (handle);

CREATE INDEX credentials_vaults_metadata_idx
    ON credentials_vaults USING gin (metadata_json jsonb_path_ops);

-- A universe's vaults in lookup order: its own vault first, then up to seven
-- shared vaults. The store admits only shared vaults after the first.
CREATE TABLE credentials_universe_vaults (
    universe_id uuid NOT NULL
        REFERENCES universes (universe_id) ON DELETE CASCADE,
    vault_id uuid NOT NULL,
    position int NOT NULL,

    PRIMARY KEY (universe_id, vault_id),
    -- A shared vault cannot be deleted while it is attached. Deferrable, so a
    -- universe delete removes its own vault and its list together in either
    -- cascade order.
    CONSTRAINT credentials_universe_vaults_vault_fk
        FOREIGN KEY (vault_id)
        REFERENCES credentials_vaults (vault_id)
        ON DELETE NO ACTION DEFERRABLE INITIALLY IMMEDIATE,
    -- Deferrable so a list can be reordered in one transaction.
    CONSTRAINT credentials_universe_vaults_position_key
        UNIQUE (universe_id, position) DEFERRABLE INITIALLY IMMEDIATE,
    CONSTRAINT credentials_universe_vaults_position_range
        CHECK (position BETWEEN 0 AND 7),
    CONSTRAINT credentials_universe_vaults_own_vault_first
        CHECK ((position = 0) = (vault_id = universe_id))
);

CREATE INDEX credentials_universe_vaults_vault_idx
    ON credentials_universe_vaults (vault_id);

-- Every existing universe, deleting ones included, gets its own vault and the
-- first row of its list. Its credentials keep their ids and their sealed
-- values: the encryption binding uses the owner id, which stays the same.
INSERT INTO credentials_vaults (vault_id, universe_id, created_at_ms, updated_at_ms)
SELECT universe_id, universe_id, created_at_ms, created_at_ms
FROM universes;

INSERT INTO credentials_universe_vaults (universe_id, vault_id, position)
SELECT universe_id, universe_id, 0
FROM universes;

-- The credential tables are keyed by their vault. Keys, indexes and the
-- foreign keys among them follow the renamed column.
ALTER TABLE credentials_secrets DROP CONSTRAINT credentials_secrets_universe_id_fkey;
ALTER TABLE credentials_secrets RENAME COLUMN universe_id TO vault_id;
ALTER TABLE credentials_secrets
    ADD CONSTRAINT credentials_secrets_vault_fk
        FOREIGN KEY (vault_id)
        REFERENCES credentials_vaults (vault_id) ON DELETE CASCADE;

ALTER TABLE credentials_grants DROP CONSTRAINT credentials_grants_universe_id_fkey;
ALTER TABLE credentials_grants RENAME COLUMN universe_id TO vault_id;
ALTER TABLE credentials_grants
    ADD CONSTRAINT credentials_grants_vault_fk
        FOREIGN KEY (vault_id)
        REFERENCES credentials_vaults (vault_id) ON DELETE CASCADE;

ALTER TABLE credentials_clients DROP CONSTRAINT credentials_clients_universe_id_fkey;
ALTER TABLE credentials_clients RENAME COLUMN universe_id TO vault_id;
ALTER TABLE credentials_clients
    ADD CONSTRAINT credentials_clients_vault_fk
        FOREIGN KEY (vault_id)
        REFERENCES credentials_vaults (vault_id) ON DELETE CASCADE;

ALTER TABLE credentials_flows DROP CONSTRAINT credentials_flows_universe_id_fkey;
ALTER TABLE credentials_flows RENAME COLUMN universe_id TO vault_id;
ALTER TABLE credentials_flows
    ADD CONSTRAINT credentials_flows_vault_fk
        FOREIGN KEY (vault_id)
        REFERENCES credentials_vaults (vault_id) ON DELETE CASCADE;

ALTER TABLE credentials_providers DROP CONSTRAINT credentials_providers_universe_id_fkey;
ALTER TABLE credentials_providers RENAME COLUMN universe_id TO vault_id;
ALTER TABLE credentials_providers
    ADD CONSTRAINT credentials_providers_vault_fk
        FOREIGN KEY (vault_id)
        REFERENCES credentials_vaults (vault_id) ON DELETE CASCADE;

-- Header rows reach their vault through their provider.
ALTER TABLE credentials_provider_headers RENAME COLUMN universe_id TO vault_id;

-- Whether a model API key provider's key may be bound into an environment.
-- Existing providers are in their universe's own vault, where it may.
ALTER TABLE credentials_providers
    ADD COLUMN bindable boolean NOT NULL DEFAULT true;

-- A reference to a credential names its vault. Two foreign keys hold each
-- reference: (vault, id) to the credential, so a credential in use cannot be
-- deleted whichever universe uses it, and (universe, vault) to the
-- universe's vault list, so a universe refers only to vaults it has and a
-- vault stays attached while one of its records refers to it. Both are
-- deferrable but checked immediately, so a universe delete (which defers its
-- constraints) removes references, lists and vaults in any cascade order.

ALTER TABLE mcp_servers ADD COLUMN auth_grant_vault_id uuid;
UPDATE mcp_servers SET auth_grant_vault_id = universe_id WHERE auth_grant_id IS NOT NULL;
ALTER TABLE mcp_servers DROP CONSTRAINT mcp_servers_auth_grant_fk;
DROP INDEX mcp_servers_auth_grant_idx;
ALTER TABLE mcp_servers
    ADD CONSTRAINT mcp_servers_auth_grant_vault_pair
        CHECK ((auth_grant_id IS NULL) = (auth_grant_vault_id IS NULL)),
    ADD CONSTRAINT mcp_servers_auth_grant_fk
        FOREIGN KEY (auth_grant_vault_id, auth_grant_id)
        REFERENCES credentials_grants (vault_id, grant_id)
        ON DELETE NO ACTION DEFERRABLE INITIALLY IMMEDIATE,
    ADD CONSTRAINT mcp_servers_auth_grant_vault_fk
        FOREIGN KEY (universe_id, auth_grant_vault_id)
        REFERENCES credentials_universe_vaults (universe_id, vault_id)
        ON DELETE NO ACTION DEFERRABLE INITIALLY IMMEDIATE;

CREATE INDEX mcp_servers_auth_grant_idx
    ON mcp_servers (auth_grant_vault_id, auth_grant_id)
    WHERE auth_grant_id IS NOT NULL;

CREATE INDEX mcp_servers_auth_grant_vault_idx
    ON mcp_servers (universe_id, auth_grant_vault_id)
    WHERE auth_grant_vault_id IS NOT NULL;

ALTER TABLE mcp_server_headers ADD COLUMN grant_vault_id uuid;
UPDATE mcp_server_headers SET grant_vault_id = universe_id WHERE grant_id IS NOT NULL;
ALTER TABLE mcp_server_headers DROP CONSTRAINT mcp_server_headers_grant_fk;
DROP INDEX mcp_server_headers_grant_idx;
ALTER TABLE mcp_server_headers
    ADD CONSTRAINT mcp_server_headers_grant_vault_pair
        CHECK ((grant_id IS NULL) = (grant_vault_id IS NULL)),
    ADD CONSTRAINT mcp_server_headers_grant_fk
        FOREIGN KEY (grant_vault_id, grant_id)
        REFERENCES credentials_grants (vault_id, grant_id)
        ON DELETE NO ACTION DEFERRABLE INITIALLY IMMEDIATE,
    ADD CONSTRAINT mcp_server_headers_grant_vault_fk
        FOREIGN KEY (universe_id, grant_vault_id)
        REFERENCES credentials_universe_vaults (universe_id, vault_id)
        ON DELETE NO ACTION DEFERRABLE INITIALLY IMMEDIATE;

CREATE INDEX mcp_server_headers_grant_idx
    ON mcp_server_headers (grant_vault_id, grant_id)
    WHERE grant_id IS NOT NULL;

CREATE INDEX mcp_server_headers_grant_vault_idx
    ON mcp_server_headers (universe_id, grant_vault_id)
    WHERE grant_vault_id IS NOT NULL;

-- A binding has exactly one source, a grant or a provider, so one vault
-- column serves both.
ALTER TABLE environment_credentials ADD COLUMN source_vault_id uuid;
UPDATE environment_credentials SET source_vault_id = universe_id;
ALTER TABLE environment_credentials ALTER COLUMN source_vault_id SET NOT NULL;
ALTER TABLE environment_credentials
    DROP CONSTRAINT environment_credentials_universe_id_grant_id_fkey,
    DROP CONSTRAINT environment_credentials_universe_id_auth_provider_id_fkey,
    ADD CONSTRAINT environment_credentials_grant_fk
        FOREIGN KEY (source_vault_id, grant_id)
        REFERENCES credentials_grants (vault_id, grant_id)
        ON DELETE NO ACTION DEFERRABLE INITIALLY IMMEDIATE,
    ADD CONSTRAINT environment_credentials_provider_fk
        FOREIGN KEY (source_vault_id, auth_provider_id)
        REFERENCES credentials_providers (vault_id, provider_id)
        ON DELETE NO ACTION DEFERRABLE INITIALLY IMMEDIATE,
    ADD CONSTRAINT environment_credentials_vault_fk
        FOREIGN KEY (universe_id, source_vault_id)
        REFERENCES credentials_universe_vaults (universe_id, vault_id)
        ON DELETE NO ACTION DEFERRABLE INITIALLY IMMEDIATE;

CREATE INDEX environment_credentials_grant_idx
    ON environment_credentials (source_vault_id, grant_id)
    WHERE grant_id IS NOT NULL;

CREATE INDEX environment_credentials_provider_idx
    ON environment_credentials (source_vault_id, auth_provider_id)
    WHERE auth_provider_id IS NOT NULL;

CREATE INDEX environment_credentials_vault_idx
    ON environment_credentials (universe_id, source_vault_id);

COMMENT ON TABLE credentials_vaults IS
    'Containers of credentials and model providers: one own vault per universe (same id), and shared vaults with a handle.';
COMMENT ON TABLE credentials_universe_vaults IS
    'Each universe''s vaults in lookup order; position 0 is its own vault, the rest are shared vaults attached by the deployment.';
COMMENT ON TABLE credentials_secrets IS
    'Vault-scoped AEAD-encrypted credential secret values; plaintext exists only in adapter memory.';
COMMENT ON TABLE credentials_grants IS
    'Vault-scoped credential grants referencing credentials_secrets; never stores token values.';
COMMENT ON TABLE credentials_clients IS
    'Vault-scoped OAuth client configurations; secrets live in credentials_secrets.';
COMMENT ON COLUMN credentials_provider_headers.grant_id IS
    'Credential grant in the provider''s vault whose token is resolved per request and sent raw; the token never enters this table.';
COMMENT ON COLUMN credentials_providers.bindable IS
    'Whether a model API key provider''s key may be bound into environments of the universes that have the vault.';
COMMENT ON COLUMN mcp_servers.auth_grant_id IS
    'Credential grant selected by this configured MCP server, in the vault auth_grant_vault_id; sessions never override this binding.';
COMMENT ON COLUMN mcp_servers.auth_grant_vault_id IS
    'The universe vault holding auth_grant_id; set exactly when auth_grant_id is.';
COMMENT ON COLUMN mcp_server_headers.grant_id IS
    'Credential grant whose token is resolved per request and sent raw; the token never enters this table.';
COMMENT ON COLUMN mcp_server_headers.grant_vault_id IS
    'The universe vault holding grant_id; set exactly when grant_id is.';
COMMENT ON COLUMN environment_credentials.source_vault_id IS
    'The universe vault holding the bound grant or provider.';
