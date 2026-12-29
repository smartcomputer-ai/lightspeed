-- One blob is found by its digest, always with the right index.
--
-- PostgreSQL chooses by its statistics. Those of a universe that was filled since
-- say that it has about one row. Then every index that starts with the universe
-- looks as good as the one that also has the digest, and with the wrong one each
-- lookup reads all entries of the universe. The checks of foreign keys keep such a
-- choice for a whole statement: deleting a universe with 50,000 blobs took more than
-- ten minutes that way. So there is no wrong index any more.

-- The digest alone identifies a blob; nothing looks for the generated column.
DROP INDEX cas_blobs_blob_ref_idx;

-- For the sweep only, which writes the expression to get it.
DROP INDEX cas_blobs_touched_at_idx;
CREATE INDEX cas_blobs_sweep_idx
    ON cas_blobs ((universe_id::text), touched_at_ms, digest);

-- Digests first. Only the deletion of a universe looks for all of its edges, and
-- reads the table for it.
ALTER TABLE cas_blob_edges DROP CONSTRAINT cas_blob_edges_pkey;
ALTER TABLE cas_blob_edges
    ADD CONSTRAINT cas_blob_edges_pkey
        PRIMARY KEY (parent_digest, child_digest, edge_kind, universe_id);
DROP INDEX cas_blob_edges_child_digest_idx;
CREATE INDEX cas_blob_edges_child_digest_idx
    ON cas_blob_edges (child_digest, universe_id);

-- These need an index for the session and the event as well. Without statistics about
-- the universe, PostgreSQL assumes that it has many rows. Setting the type to what
-- it is drops the statistics that are there and rewrites nothing.
ALTER TABLE cas_session_roots
    ALTER COLUMN universe_id TYPE uuid;
ALTER TABLE cas_session_roots
    ALTER COLUMN universe_id SET STATISTICS 0;
ALTER TABLE cas_bot_event_roots
    ALTER COLUMN universe_id TYPE uuid;
ALTER TABLE cas_bot_event_roots
    ALTER COLUMN universe_id SET STATISTICS 0;
