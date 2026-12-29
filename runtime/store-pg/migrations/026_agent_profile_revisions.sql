-- Every saved state of an agent profile stays. A revision never changes, so an ID
-- and a revision always name the same document.

CREATE TABLE agent_profile_revisions (
    universe_id uuid NOT NULL,
    profile_id text NOT NULL,
    revision bigint NOT NULL,
    display_name text,
    description text,
    document_json jsonb NOT NULL,
    saved_at_ms bigint NOT NULL,

    PRIMARY KEY (universe_id, profile_id, revision),

    CONSTRAINT agent_profile_revisions_profile_fk
        FOREIGN KEY (universe_id, profile_id)
        REFERENCES agent_profiles (universe_id, profile_id) ON DELETE CASCADE,
    CONSTRAINT agent_profile_revisions_revision_positive
        CHECK (revision > 0),
    CONSTRAINT agent_profile_revisions_display_name_not_empty
        CHECK (display_name IS NULL OR display_name <> ''),
    CONSTRAINT agent_profile_revisions_description_not_empty
        CHECK (description IS NULL OR description <> ''),
    CONSTRAINT agent_profile_revisions_document_object
        CHECK (jsonb_typeof(document_json) = 'object'),
    CONSTRAINT agent_profile_revisions_saved_nonnegative
        CHECK (saved_at_ms >= 0)
);

-- Earlier states were overwritten, so the history starts with the current one.
INSERT INTO agent_profile_revisions (
    universe_id, profile_id, revision, display_name, description, document_json, saved_at_ms
)
SELECT universe_id, profile_id, revision, display_name, description, document_json, updated_at_ms
FROM agent_profiles;

ALTER TABLE agent_profiles RENAME COLUMN revision TO current_revision;
ALTER TABLE agent_profiles
    DROP COLUMN display_name,
    DROP COLUMN description,
    DROP COLUMN document_json,
    ADD COLUMN deleted_at_ms bigint;

COMMENT ON TABLE agent_profiles IS
    'Agent profiles of a universe. A deleted one keeps its row, so its ID continues the numbering and its revisions stay readable.';
COMMENT ON TABLE agent_profile_revisions IS
    'Every saved state of an agent profile. Rows are only added.';
COMMENT ON COLUMN agent_profile_revisions.document_json IS
    'Serialized ProfileDocument. Contains references only, never secrets.';
