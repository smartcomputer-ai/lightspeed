-- Every state that a workspace had, so that an earlier one can be looked at and
-- restored. A row keeps its state from being collected. Old rows are deleted
-- after a while, but never the one of the head.
CREATE TABLE vfs_workspace_revisions (
    universe_id uuid NOT NULL
        REFERENCES universes (universe_id) ON DELETE CASCADE,
    workspace_id text NOT NULL,
    revision bigint NOT NULL,
    snapshot_digest text NOT NULL,
    files bigint NOT NULL,
    bytes bigint NOT NULL,
    created_at_ms bigint NOT NULL,
    kind text NOT NULL,
    author_json jsonb NOT NULL,
    source_revision bigint,

    PRIMARY KEY (universe_id, workspace_id, revision),
    CONSTRAINT vfs_workspace_revisions_workspace_fk
        FOREIGN KEY (universe_id, workspace_id)
        REFERENCES vfs_workspaces (universe_id, workspace_id) ON DELETE CASCADE,
    CONSTRAINT vfs_workspace_revisions_snapshot_fk
        FOREIGN KEY (universe_id, snapshot_digest)
        REFERENCES cas_blobs (universe_id, digest) ON DELETE RESTRICT,

    CONSTRAINT vfs_workspace_revisions_revision_nonnegative
        CHECK (revision >= 0),
    CONSTRAINT vfs_workspace_revisions_totals_nonnegative
        CHECK (files >= 0 AND bytes >= 0),
    CONSTRAINT vfs_workspace_revisions_created_at_ms_nonnegative
        CHECK (created_at_ms >= 0),
    CONSTRAINT vfs_workspace_revisions_kind_known
        CHECK (kind IN ('change', 'keptVersion', 'restore')),
    CONSTRAINT vfs_workspace_revisions_author_is_object
        CHECK (jsonb_typeof(author_json) = 'object'),
    CONSTRAINT vfs_workspace_revisions_source_of_restore
        CHECK ((source_revision IS NOT NULL) = (kind = 'restore'))
);

CREATE INDEX vfs_workspace_revisions_snapshot_idx
    ON vfs_workspace_revisions (universe_id, snapshot_digest);

-- Finds what is old enough to be deleted.
CREATE INDEX vfs_workspace_revisions_created_idx
    ON vfs_workspace_revisions (universe_id, created_at_ms);

COMMENT ON TABLE vfs_workspace_revisions IS
    'The states that workspaces had, with who made them.';

-- Nobody recorded how a workspace got to its head.
INSERT INTO vfs_workspace_revisions (
    universe_id, workspace_id, revision, snapshot_digest, files, bytes,
    created_at_ms, kind, author_json
)
SELECT universe_id, workspace_id, revision, head_snapshot_digest, head_files, head_bytes,
       updated_at_ms, 'change', '{"kind": "system"}'
FROM vfs_workspaces;
