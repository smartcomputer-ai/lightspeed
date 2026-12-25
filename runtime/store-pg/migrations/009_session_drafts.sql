ALTER TABLE sessions ADD COLUMN draft_revision bigint NOT NULL DEFAULT 0 CHECK (draft_revision >= 0);

-- A retry can supersede an activity before its first displayable block arrives.
CREATE TABLE session_draft_attempts (
    universe_id uuid NOT NULL,
    session_id text NOT NULL,
    run_id bigint NOT NULL,
    turn_id bigint NOT NULL,
    attempt bigint NOT NULL,
    PRIMARY KEY (universe_id, session_id, run_id, turn_id),
    FOREIGN KEY (universe_id, session_id) REFERENCES sessions ON DELETE CASCADE
);

CREATE TABLE session_draft_items (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    universe_id uuid NOT NULL,
    session_id text NOT NULL,
    run_id bigint NOT NULL,
    turn_id bigint,
    generation text NOT NULL,
    item_id text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('assistant','reasoning','tool','native')),
    byte_length bigint NOT NULL DEFAULT 0 CHECK (byte_length >= 0),
    UNIQUE NULLS NOT DISTINCT (universe_id, session_id, run_id, turn_id, generation, item_id),
    FOREIGN KEY (universe_id, session_id) REFERENCES sessions ON DELETE CASCADE
);

-- Only the last block changes during append. UTF-8 characters can span blocks.
CREATE TABLE session_draft_blocks (
    item bigint NOT NULL REFERENCES session_draft_items ON DELETE CASCADE,
    block_no bigint NOT NULL,
    data bytea NOT NULL CHECK (octet_length(data) BETWEEN 1 AND 16384),
    PRIMARY KEY (item, block_no)
);

-- Durable import of an external agent instance's journal: its cursor, the
-- importer's checkpoint and the only copy of transcript items still open.
-- The draft tables above are a disposable preview and may be emptied at any time.
CREATE TABLE session_external_imports (
    universe_id uuid NOT NULL,
    session_id text NOT NULL,
    instance_id text NOT NULL,
    cursor bigint NOT NULL CHECK (cursor >= 0),
    receipt_from bigint CHECK (receipt_from <= cursor),
    receipt_expected_head bigint,
    receipt_sealed boolean,
    result_head bigint,
    state jsonb NOT NULL,
    PRIMARY KEY (universe_id, session_id, instance_id),
    FOREIGN KEY (universe_id, session_id) REFERENCES sessions ON DELETE CASCADE
);

CREATE TABLE session_external_import_items (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    universe_id uuid NOT NULL,
    session_id text NOT NULL,
    instance_id text NOT NULL,
    item_id text NOT NULL,
    byte_length bigint NOT NULL DEFAULT 0 CHECK (byte_length >= 0),
    UNIQUE (universe_id, session_id, instance_id, item_id),
    FOREIGN KEY (universe_id, session_id, instance_id)
        REFERENCES session_external_imports ON DELETE CASCADE
);

CREATE TABLE session_external_import_blocks (
    item bigint NOT NULL REFERENCES session_external_import_items ON DELETE CASCADE,
    block_no bigint NOT NULL,
    data bytea NOT NULL CHECK (octet_length(data) BETWEEN 1 AND 16384),
    PRIMARY KEY (item, block_no)
);

-- A delayed native writer must still see a durable turn/run end after the
-- corresponding draft rows have been retired.
CREATE INDEX session_events_draft_fence_idx ON session_events
    (universe_id, session_id, (entry_json #>> '{joins,run_id}'), event_kind,
     (entry_json #>> '{joins,turn_id}'))
    WHERE event_kind IN (
        'lightspeed.core.run.completed', 'lightspeed.core.run.failed',
        'lightspeed.core.run.cancelled', 'lightspeed.core.run.force_cancelled',
        'lightspeed.core.run.queued_cancelled', 'lightspeed.core.turn.generation_completed',
        'lightspeed.core.turn.cancelled', 'lightspeed.core.turn.completed'
    );
