-- What somebody chose for each session of Lightspeed's own agent: a profile or a configuration
-- of its own, and where it works. A table of its own, because the row of a session changes with
-- every event, and this one only when somebody saves.

CREATE TABLE session_configs (
    universe_id uuid NOT NULL,
    session_id text NOT NULL,
    profile_id text,
    profile_revision bigint,
    config_json jsonb,
    environment_id text,
    directory text,
    model_provider_id text NOT NULL,
    model_api_kind text NOT NULL,
    model text NOT NULL,
    revision bigint NOT NULL,
    updated_at_ms bigint NOT NULL,

    PRIMARY KEY (universe_id, session_id),

    CONSTRAINT session_configs_session_fk
        FOREIGN KEY (universe_id, session_id)
        REFERENCES sessions (universe_id, session_id) ON DELETE CASCADE,
    CONSTRAINT session_configs_profile_fk
        FOREIGN KEY (universe_id, profile_id)
        REFERENCES agent_profiles (universe_id, profile_id),
    CONSTRAINT session_configs_profile_revision_fk
        FOREIGN KEY (universe_id, profile_id, profile_revision)
        REFERENCES agent_profile_revisions (universe_id, profile_id, revision),
    CONSTRAINT session_configs_profile_or_config
        CHECK ((profile_id IS NULL) <> (config_json IS NULL)),
    CONSTRAINT session_configs_revision_needs_profile
        CHECK (profile_revision IS NULL OR profile_id IS NOT NULL),
    CONSTRAINT session_configs_config_object
        CHECK (jsonb_typeof(config_json) = 'object'),
    CONSTRAINT session_configs_revision_positive
        CHECK (revision > 0)
);

CREATE INDEX session_configs_profile_idx
    ON session_configs (universe_id, profile_id)
    WHERE profile_id IS NOT NULL;

COMMENT ON COLUMN session_configs.profile_revision IS
    'The revision that the session stays on. Empty while it follows the latest.';
COMMENT ON COLUMN session_configs.environment_id IS
    'What the session chose itself, like directory. Empty if its profile decides.';
COMMENT ON COLUMN session_configs.model IS
    'The model that the session started with, like the other model columns. Never changes.';
COMMENT ON COLUMN session_configs.revision IS
    'Goes up with each change of the profile, config, environment or directory.';
