-- Workspaces that are connected to environments: folders on the machine that are
-- kept the same as the workspace.
CREATE SEQUENCE environment_workspace_connections;

CREATE TABLE environment_workspaces (
    universe_id uuid NOT NULL,
    environment_id text NOT NULL,
    workspace_id text NOT NULL,
    connection bigint NOT NULL,
    path text NOT NULL,
    access text NOT NULL,
    description text,
    patterns text[] NOT NULL DEFAULT '{}',
    limits_json jsonb NOT NULL,
    metadata_json jsonb NOT NULL DEFAULT '{}',
    disconnect_by_ms bigint,
    created_at_ms bigint NOT NULL,
    updated_at_ms bigint NOT NULL,

    status text NOT NULL,
    message text,
    since_ms bigint NOT NULL,
    outdated_since_ms bigint,
    epoch bigint NOT NULL DEFAULT 0,
    established boolean NOT NULL DEFAULT false,
    folder_path text,
    synced_state bigint,
    synced_revision bigint,
    synced_digest text,
    synced_at_ms bigint,
    left_behind_json jsonb NOT NULL DEFAULT '[]',
    refused_json jsonb NOT NULL DEFAULT '[]',
    may_lose_work boolean NOT NULL DEFAULT false,
    awaits_earlier_changes boolean NOT NULL DEFAULT false,
    requested bigint NOT NULL,
    save_requested bigint NOT NULL DEFAULT 0,
    requested_since_ms bigint NOT NULL,
    completed bigint NOT NULL DEFAULT 0,
    failed bigint NOT NULL DEFAULT 0,
    failed_revision bigint,
    away boolean NOT NULL DEFAULT false,

    PRIMARY KEY (universe_id, environment_id, workspace_id),
    CONSTRAINT environment_workspaces_environment_fk
        FOREIGN KEY (universe_id, environment_id)
        REFERENCES environments (universe_id, environment_id) ON DELETE CASCADE,
    -- A connected workspace cannot be deleted.
    CONSTRAINT environment_workspaces_workspace_fk
        FOREIGN KEY (universe_id, workspace_id)
        REFERENCES vfs_workspaces (universe_id, workspace_id)
        ON DELETE NO ACTION DEFERRABLE INITIALLY IMMEDIATE,
    CONSTRAINT environment_workspaces_synced_fk
        FOREIGN KEY (universe_id, synced_digest)
        REFERENCES cas_blobs (universe_id, digest)
        ON DELETE NO ACTION DEFERRABLE INITIALLY IMMEDIATE,

    CONSTRAINT environment_workspaces_connection_unique UNIQUE (connection),
    CONSTRAINT environment_workspaces_access_known CHECK (access IN ('read', 'edit')),
    CONSTRAINT environment_workspaces_status_known
        CHECK (status IN ('syncing', 'upToDate', 'waiting', 'stopped')),
    CONSTRAINT environment_workspaces_path_not_empty CHECK (path <> ''),
    CONSTRAINT environment_workspaces_metadata_is_object
        CHECK (jsonb_typeof(metadata_json) = 'object'),
    CONSTRAINT environment_workspaces_synced_complete CHECK (
        (synced_state IS NULL) = (synced_digest IS NULL)
        AND (synced_revision IS NULL) = (synced_digest IS NULL)
        AND (synced_at_ms IS NOT NULL OR synced_digest IS NULL)
    ),
    CONSTRAINT environment_workspaces_times_valid
        CHECK (created_at_ms >= 0 AND updated_at_ms >= created_at_ms)
);

CREATE INDEX environment_workspaces_workspace_idx
    ON environment_workspaces (universe_id, workspace_id);
CREATE INDEX environment_workspaces_synced_idx
    ON environment_workspaces (universe_id, synced_digest);

COMMENT ON TABLE environment_workspaces IS
    'Workspaces connected to environments, and how far their syncs are.';
COMMENT ON COLUMN environment_workspaces.epoch IS
    'Counts the syncs of the connection. Only the latest one may record anything.';

COMMENT ON COLUMN environment_workspaces.disconnect_by_ms IS
    'The connection ends after a last sync, unless that takes longer than this.';
COMMENT ON COLUMN environment_workspaces.save_requested IS
    'The latest request of somebody who needs everything from the machine saved.';

COMMENT ON COLUMN environment_workspaces.may_lose_work IS
    'The last sync has left out something that an agent should look at.';
COMMENT ON COLUMN environment_workspaces.requested_since_ms IS
    'Since when somebody waits for a sync, while a request has no answer.';

-- One process at a time syncs the folders of an environment.
CREATE TABLE environment_sync_leases (
    universe_id uuid NOT NULL,
    environment_id text NOT NULL,
    owner uuid NOT NULL,
    expires_at_ms bigint NOT NULL,
    PRIMARY KEY (universe_id, environment_id),
    CONSTRAINT environment_sync_leases_environment_fk
        FOREIGN KEY (universe_id, environment_id)
        REFERENCES environments (universe_id, environment_id) ON DELETE CASCADE
);

CREATE INDEX environment_sync_leases_owner_idx ON environment_sync_leases (owner);

-- Files on machines that were replaced. Each session hears it once. Kept for a day.
CREATE TABLE environment_workspace_notices (
    notice_id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    universe_id uuid NOT NULL,
    environment_id text NOT NULL,
    workspace_id text NOT NULL,
    folder_path text NOT NULL,
    replaced_json jsonb NOT NULL,
    created_at_ms bigint NOT NULL,
    CONSTRAINT environment_workspace_notices_environment_fk
        FOREIGN KEY (universe_id, environment_id)
        REFERENCES environments (universe_id, environment_id) ON DELETE CASCADE
);

CREATE INDEX environment_workspace_notices_environment_idx
    ON environment_workspace_notices (universe_id, environment_id, notice_id);

CREATE TABLE environment_workspace_listeners (
    universe_id uuid NOT NULL,
    environment_id text NOT NULL,
    session_id text NOT NULL,
    heard_notice_id bigint NOT NULL,
    told_where_to_look boolean NOT NULL DEFAULT false,
    PRIMARY KEY (universe_id, environment_id, session_id),
    CONSTRAINT environment_workspace_listeners_environment_fk
        FOREIGN KEY (universe_id, environment_id)
        REFERENCES environments (universe_id, environment_id) ON DELETE CASCADE,
    CONSTRAINT environment_workspace_listeners_session_fk
        FOREIGN KEY (universe_id, session_id)
        REFERENCES sessions (universe_id, session_id) ON DELETE CASCADE
);

CREATE INDEX environment_workspace_listeners_session_idx
    ON environment_workspace_listeners (universe_id, session_id);

COMMENT ON TABLE environment_workspace_listeners IS
    'What a session has been told about the connected workspaces of an environment.';
