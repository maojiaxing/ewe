-- A Run can answer several tools. Preserve v3 claims and their probe budgets.
ALTER TABLE rechecks RENAME TO old_rechecks;
ALTER TABLE operations RENAME TO old_operations;
CREATE TABLE operations (
    id BLOB PRIMARY KEY NOT NULL, run_id BLOB REFERENCES runs(id), thread_id BLOB REFERENCES threads(id),
    kind TEXT NOT NULL CHECK (kind IN ('start','cancel','open','permission')), delivery TEXT,
    CHECK ((kind='open' AND thread_id IS NOT NULL AND run_id IS NULL) OR
           (kind<>'open' AND run_id IS NOT NULL AND thread_id IS NULL)),
    UNIQUE (thread_id, kind)
);
CREATE UNIQUE INDEX run_operation ON operations(run_id,kind) WHERE kind <> 'permission';
INSERT INTO operations SELECT * FROM old_operations;
CREATE TABLE rechecks (
    thread_id BLOB NOT NULL REFERENCES threads(id),
    operation_id BLOB PRIMARY KEY NOT NULL REFERENCES operations(id),
    attempts INTEGER NOT NULL, next_ms INTEGER, deadline_ms INTEGER NOT NULL
);
CREATE INDEX thread_checks ON rechecks(thread_id);
INSERT INTO rechecks SELECT * FROM old_rechecks;
DROP TABLE old_rechecks;
DROP TABLE old_operations;

CREATE TABLE permissions (
    start_id BLOB NOT NULL REFERENCES operations(id),
    permission_id BLOB NOT NULL, revision TEXT NOT NULL,
    expires_at_ms INTEGER NOT NULL, tool_summary TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending','answered','unconfirmed','allowed','denied','rejected','revoked','expired')),
    subject TEXT, decision TEXT CHECK (decision IN ('allow','deny')),
    operation_id BLOB UNIQUE REFERENCES operations(id),
    PRIMARY KEY(start_id,permission_id,revision)
);
CREATE UNIQUE INDEX live_permission ON permissions(start_id,permission_id) WHERE state IN ('pending','answered');
CREATE INDEX permission_work ON permissions(state,expires_at_ms);
PRAGMA user_version = 4;
