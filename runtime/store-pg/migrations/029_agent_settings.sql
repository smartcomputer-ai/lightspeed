-- What an agent may do with other agents is one section of a configuration now. The profiles
-- that `subagents` had are its `profiles`, and `environmentUse.agents` is its `installed`.
-- Session logs keep what they have.
CREATE FUNCTION pg_temp.with_agents(document jsonb) RETURNS jsonb LANGUAGE sql IMMUTABLE AS $$
    SELECT (document - 'subagents' #- '{environmentUse,agents}')
        || CASE WHEN document ? 'subagents' OR document #> '{environmentUse,agents}' = 'true'
            THEN jsonb_build_object('agents',
                COALESCE(document -> 'subagents', '{}') - 'agents'
                || CASE WHEN document #> '{subagents,agents}' IS NULL THEN '{}'
                    ELSE jsonb_build_object('profiles', document #> '{subagents,agents}') END
                || CASE WHEN document #> '{environmentUse,agents}' = 'true'
                    THEN '{"installed": "all"}'::jsonb ELSE '{}' END)
            ELSE '{}' END
$$;

UPDATE agent_profile_revisions SET document_json = pg_temp.with_agents(document_json)
WHERE document_json ? 'subagents' OR document_json #> '{environmentUse,agents}' IS NOT NULL;
UPDATE session_configs SET config_json = pg_temp.with_agents(config_json)
WHERE config_json ? 'subagents' OR config_json #> '{environmentUse,agents}' IS NOT NULL;

DROP FUNCTION pg_temp.with_agents(jsonb);
