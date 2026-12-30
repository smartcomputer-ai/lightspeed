-- Handles can precede a child session and outlive a deleted resource.
-- Retain them until the universe itself is deleted.
CREATE TABLE resource_handles (
    universe_id uuid NOT NULL REFERENCES universes (universe_id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('s', 'e', 'w')),
    resource_id text NOT NULL,
    number bigint NOT NULL CHECK (number > 0),
    PRIMARY KEY (universe_id, kind, resource_id),
    UNIQUE (universe_id, kind, number)
);
