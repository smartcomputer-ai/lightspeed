-- Steering originally recorded the ID only in its payload. The two event
-- kinds must compete for the same key, even across workflow executions.
CREATE UNIQUE INDEX session_events_native_submission_idx ON session_events (
    universe_id, session_id,
    (COALESCE(entry_json #>> '{joins,submission_id}',
              entry_json #>> '{event,payload,run,steering_accepted,submission_id}',
              entry_json #>> '{event,payload,run,accepted,submission_id}'))
) WHERE event_kind IN ('lightspeed.core.run.accepted', 'lightspeed.core.run.steering_accepted')
    AND COALESCE(entry_json #>> '{joins,submission_id}',
                 entry_json #>> '{event,payload,run,steering_accepted,submission_id}',
                 entry_json #>> '{event,payload,run,accepted,submission_id}') IS NOT NULL;

-- Fetching the original summary after a receipt hit must also be bounded.
CREATE INDEX session_events_run_record_idx ON session_events (
    universe_id, session_id, ((entry_json #>> '{joins,run_id}')::bigint), seq
) WHERE event_kind IN (
    'lightspeed.core.run.accepted', 'lightspeed.core.run.started', 'lightspeed.core.run.prepared',
    'lightspeed.core.run.completed', 'lightspeed.core.run.failed',
    'lightspeed.core.run.cancelled', 'lightspeed.core.run.force_cancelled',
    'lightspeed.core.run.queued_cancelled'
);

-- A dispatched external steer can still be awaiting its acknowledgement.
-- Look up the newest fact for the key across both delivery paths.
DROP INDEX session_events_external_submission_idx;
CREATE INDEX session_events_external_submission_idx ON session_events (
    universe_id, session_id, (entry_json #>> '{event,payload,submission_id}'), seq DESC
) WHERE event_kind IN (
    'lightspeed.external.run.accepted', 'lightspeed.external.run.steering_accepted',
    'lightspeed.external.command.dispatched'
);
