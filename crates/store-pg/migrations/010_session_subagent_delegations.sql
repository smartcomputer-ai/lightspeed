-- Each delegation reserves one slot in the root session's concurrency limit.
-- Releasing the slot keeps the row so a delayed retry cannot start the work.
-- A cancellation that wins before reservation records only the execution and parent.
CREATE TABLE session_subagent_delegations (
    universe_id uuid NOT NULL,
    execution_id text NOT NULL,
    parent_session_id text NOT NULL,
    child_session_id text,
    submission_id text,
    released boolean NOT NULL DEFAULT false,
    PRIMARY KEY (universe_id, execution_id),
    CHECK (released OR (child_session_id IS NOT NULL AND submission_id IS NOT NULL)),
    FOREIGN KEY (universe_id, parent_session_id) REFERENCES sessions ON DELETE CASCADE,
    FOREIGN KEY (universe_id, child_session_id) REFERENCES sessions ON DELETE CASCADE
        DEFERRABLE INITIALLY DEFERRED
);
CREATE UNIQUE INDEX session_subagent_delegations_by_submission ON session_subagent_delegations (universe_id, child_session_id, submission_id);
CREATE INDEX session_subagent_delegations_active ON session_subagent_delegations (universe_id, child_session_id) WHERE NOT released;
CREATE INDEX session_subagent_delegations_by_parent ON session_subagent_delegations (universe_id, parent_session_id);
