-- The operating system of a machine, as its daemon last stated it, so that a caller
-- can choose the right command for it.
ALTER TABLE environments
    ADD COLUMN daemon_os text,
    ADD CONSTRAINT environments_daemon_os_known CHECK (
        daemon_os IS NULL
        OR (daemon_protocol_version IS NOT NULL
            AND daemon_os IN ('linux', 'macos', 'windows', 'other'))
    );
