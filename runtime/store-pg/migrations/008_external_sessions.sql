ALTER TABLE sessions ADD COLUMN engine text NOT NULL DEFAULT 'core'
    CHECK (engine IN ('core', 'external'));

-- External admissions can be retried while newer runs continue to arrive.
CREATE INDEX session_events_external_submission_idx
    ON session_events (universe_id, session_id, (entry_json #>> '{event,payload,submission_id}'))
    WHERE event_kind = 'lightspeed.external.run.accepted';
