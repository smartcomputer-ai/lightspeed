-- Agents have one way to run something on a machine, so the access level above
-- `exec` is gone. What it allowed, `exec` allows as well. Sessions keep the
-- settings they were created with and read the old name themselves.
UPDATE agent_profiles
SET document_json = jsonb_set(
        document_json,
        '{config,features,environments,environments}',
        (
            SELECT jsonb_agg(
                CASE
                    WHEN attachment ->> 'access' = 'jobs'
                        THEN jsonb_set(attachment, '{access}', '"exec"')
                    ELSE attachment
                END
                ORDER BY position
            )
            FROM jsonb_array_elements(
                document_json #> '{config,features,environments,environments}'
            ) WITH ORDINALITY AS attachments (attachment, position)
        )
    ),
    revision = revision + 1
WHERE document_json @> '{"config": {"features": {"environments": {"environments": [{"access": "jobs"}]}}}}';
