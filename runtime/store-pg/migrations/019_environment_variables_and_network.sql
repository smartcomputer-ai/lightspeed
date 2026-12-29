-- Credential bindings become variables: they can also hold a plain value, be
-- delivered as a file, and say what they are for.
ALTER TABLE environment_credentials RENAME TO environment_variables;
ALTER TABLE environment_variables RENAME COLUMN env_name TO name;
ALTER TABLE environment_variables RENAME COLUMN source_vault_id TO vault_id;
ALTER TABLE environment_variables ALTER COLUMN vault_id DROP NOT NULL;
ALTER TABLE environment_variables
    ADD COLUMN value text,
    ADD COLUMN delivery text NOT NULL DEFAULT 'value',
    ADD COLUMN description text,
    ADD COLUMN metadata_json jsonb NOT NULL DEFAULT '{}';
ALTER TABLE environment_variables ALTER COLUMN delivery DROP DEFAULT;

ALTER INDEX environment_credentials_pkey RENAME TO environment_variables_pkey;
ALTER INDEX environment_credentials_credential_idx RENAME TO environment_variables_credential_idx;
ALTER INDEX environment_credentials_provider_idx RENAME TO environment_variables_provider_idx;
ALTER INDEX environment_credentials_vault_idx RENAME TO environment_variables_vault_idx;
ALTER TABLE environment_variables
    RENAME CONSTRAINT environment_credentials_universe_id_environment_id_fkey
        TO environment_variables_environment_fk;
ALTER TABLE environment_variables
    RENAME CONSTRAINT environment_credentials_credential_fk TO environment_variables_credential_fk;
ALTER TABLE environment_variables
    RENAME CONSTRAINT environment_credentials_provider_fk TO environment_variables_provider_fk;
ALTER TABLE environment_variables
    RENAME CONSTRAINT environment_credentials_vault_fk TO environment_variables_vault_fk;
ALTER TABLE environment_variables
    RENAME CONSTRAINT environment_credentials_env_name_format TO environment_variables_name_format;
ALTER TABLE environment_variables
    RENAME CONSTRAINT environment_credentials_times_valid TO environment_variables_times_valid;
ALTER TABLE environment_variables
    DROP CONSTRAINT environment_credentials_source_kind_known,
    DROP CONSTRAINT environment_credentials_source_exactly_one,
    ADD CONSTRAINT environment_variables_source_kind_known
        CHECK (source_kind IN ('value', 'credential', 'provider_key')),
    ADD CONSTRAINT environment_variables_source_exactly_one CHECK (
        (value IS NOT NULL) = (source_kind = 'value')
        AND (credential_id IS NOT NULL) = (source_kind = 'credential')
        AND (provider_id IS NOT NULL) = (source_kind = 'provider_key')
        AND (vault_id IS NOT NULL) = (source_kind <> 'value')
    ),
    ADD CONSTRAINT environment_variables_delivery_known
        CHECK (delivery IN ('value', 'file')),
    ADD CONSTRAINT environment_variables_metadata_is_object
        CHECK (jsonb_typeof(metadata_json) = 'object');

COMMENT ON TABLE environment_variables IS
    'Settings and secrets every command on an environment receives. A secret is a reference into a vault; only plain values are stored here.';
COMMENT ON COLUMN environment_variables.vault_id IS
    'The universe vault holding the credential or provider of a secret.';

-- Where the programs of an environment may connect to. The wanted network is
-- counted by network_revision; observed_network_json is what the provider last
-- reported, with the revision it applied.
ALTER TABLE environments
    ADD COLUMN network_access text NOT NULL DEFAULT 'open',
    ADD COLUMN network_revision bigint NOT NULL DEFAULT 0,
    -- Set exactly while a change is owed to the provider.
    ADD COLUMN network_next_attempt_at_ms bigint,
    ADD COLUMN network_attempts integer NOT NULL DEFAULT 0,
    ADD COLUMN network_message text,
    ADD COLUMN observed_network_json jsonb,
    ADD COLUMN observed_mounts_json jsonb,
    -- Counts additions to daemon_protocol_version; never compared.
    ADD COLUMN daemon_protocol_revision integer NOT NULL DEFAULT 0,
    ADD CONSTRAINT environments_network_access_known
        CHECK (network_access IN ('open', 'restricted')),
    ADD CONSTRAINT environments_network_valid CHECK (
        network_revision >= 0 AND network_attempts >= 0
        AND (
            network_next_attempt_at_ms IS NULL
            OR (source_kind = 'provisioned' AND network_revision > 0)
        )
    );

CREATE INDEX environments_network_work_idx
    ON environments (network_next_attempt_at_ms)
    WHERE network_next_attempt_at_ms IS NOT NULL;

CREATE TABLE environment_destinations (
    universe_id uuid NOT NULL,
    environment_id text NOT NULL,
    name text NOT NULL,
    host text NOT NULL,
    ports integer[] NOT NULL,
    description text,
    metadata_json jsonb NOT NULL DEFAULT '{}',
    created_at_ms bigint NOT NULL,
    updated_at_ms bigint NOT NULL,
    PRIMARY KEY (universe_id, environment_id, name),
    CONSTRAINT environment_destinations_environment_fk
        FOREIGN KEY (universe_id, environment_id)
        REFERENCES environments (universe_id, environment_id) ON DELETE CASCADE,
    CONSTRAINT environment_destinations_name_format
        CHECK (name ~ '^[A-Za-z0-9][A-Za-z0-9_.:-]{0,127}$'),
    CONSTRAINT environment_destinations_host_not_empty CHECK (host <> ''),
    CONSTRAINT environment_destinations_ports_not_empty CHECK (cardinality(ports) > 0),
    CONSTRAINT environment_destinations_metadata_is_object
        CHECK (jsonb_typeof(metadata_json) = 'object'),
    CONSTRAINT environment_destinations_times_valid
        CHECK (created_at_ms >= 0 AND updated_at_ms >= created_at_ms)
);

COMMENT ON TABLE environment_destinations IS
    'Where the programs of an environment may connect to, or while its network is open, what they are meant to reach.';
