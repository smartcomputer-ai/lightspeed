-- A poll reads from a URL. One that ran a command on a machine can't be read any
-- more, and would break the list of all triggers in its universe.
DELETE FROM bot_triggers
WHERE kind = 'poll'
  AND document_json -> 'source' ->> 'kind' = 'exec';
