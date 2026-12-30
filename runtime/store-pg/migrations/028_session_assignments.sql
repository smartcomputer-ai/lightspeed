-- Every session names the root of its tree, itself if it is no child, so that queries
-- need no fallback.
ALTER TABLE sessions ADD COLUMN root_session_id text;
UPDATE sessions SET root_session_id = COALESCE(origin_root_session_id, session_id);
DROP INDEX sessions_origin_root_idx;
ALTER TABLE sessions
    DROP CONSTRAINT sessions_origin_shape,
    DROP COLUMN origin_root_session_id,
    ALTER COLUMN root_session_id SET NOT NULL,
    ADD CONSTRAINT sessions_origin_shape CHECK (
        (origin_json IS NULL) = (origin_parent_session_id IS NULL)
        AND (origin_json IS NULL OR jsonb_typeof(origin_json) = 'object')),
    ADD CONSTRAINT sessions_root_shape CHECK (
        (origin_parent_session_id IS NULL) = (root_session_id = session_id));
CREATE INDEX sessions_root_idx ON sessions (universe_id, root_session_id);
COMMENT ON COLUMN sessions.root_session_id IS
    'The session at the top of the tree, itself if it is no child. It can outlive that session.';

-- Work that one session gave to another. It holds a slot in the tree of the caller until
-- it is released. The row stays, so that a delayed retry cannot start the work.
CREATE TABLE session_assignments (
    universe_id uuid NOT NULL,
    execution_id text NOT NULL,
    caller_session_id text NOT NULL,
    caller_root_session_id text NOT NULL,
    target_session_id text,
    submission_id text,
    run_id bigint,
    released boolean NOT NULL DEFAULT false,
    PRIMARY KEY (universe_id, execution_id),
    CONSTRAINT session_assignments_claimed
        CHECK (released OR (target_session_id IS NOT NULL AND submission_id IS NOT NULL)),
    FOREIGN KEY (universe_id, caller_session_id)
        REFERENCES sessions (universe_id, session_id) ON DELETE CASCADE,
    FOREIGN KEY (universe_id, target_session_id)
        REFERENCES sessions (universe_id, session_id) ON DELETE CASCADE
);

-- The executions that these belong to end with the update, so none of them holds a slot.
INSERT INTO session_assignments (universe_id, execution_id, caller_session_id,
    caller_root_session_id, target_session_id, submission_id, released)
SELECT d.universe_id, d.execution_id, d.parent_session_id, s.root_session_id,
    d.child_session_id, d.submission_id, true
FROM session_subagent_delegations d
JOIN sessions s ON s.universe_id = d.universe_id AND s.session_id = d.parent_session_id;
DROP TABLE session_subagent_delegations;

CREATE UNIQUE INDEX session_assignments_submission_idx
    ON session_assignments (universe_id, target_session_id, submission_id);
CREATE INDEX session_assignments_slots_idx
    ON session_assignments (universe_id, caller_root_session_id) WHERE NOT released;
CREATE INDEX session_assignments_caller_idx
    ON session_assignments (universe_id, caller_session_id);

COMMENT ON COLUMN session_assignments.target_session_id IS
    'Empty if the work was given up before it was claimed, or its unopened session was discarded.';
COMMENT ON COLUMN session_assignments.run_id IS
    'The run that the target accepted for this work. Empty until then.';
