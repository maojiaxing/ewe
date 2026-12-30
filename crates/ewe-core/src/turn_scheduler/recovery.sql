ALTER TABLE threads ADD COLUMN blocked_reason TEXT;
ALTER TABLE threads ADD COLUMN queue_revision INTEGER NOT NULL DEFAULT 0;
-- At most one outstanding Open or Start per foreground Thread. NULL next_ms
-- means the query budget was exhausted, never that the execution is idle.
CREATE TABLE rechecks (
    thread_id BLOB PRIMARY KEY NOT NULL REFERENCES threads(id),
    operation_id BLOB NOT NULL REFERENCES operations(id),
    attempts INTEGER NOT NULL, next_ms INTEGER, deadline_ms INTEGER NOT NULL
);
PRAGMA user_version = 3;
