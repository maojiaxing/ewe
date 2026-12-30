-- One database per domain. A queue position is not an identity.
CREATE TABLE domain (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    id BLOB NOT NULL, revision INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE threads (
    id BLOB PRIMARY KEY NOT NULL,
    spec TEXT NOT NULL,
    session_id BLOB UNIQUE,
    target TEXT,
    open_error TEXT,
    CHECK ((session_id IS NULL) = (target IS NULL))
);
CREATE TABLE commands (
    subject TEXT NOT NULL, id BLOB NOT NULL, digest BLOB NOT NULL,
    receipt TEXT NOT NULL, stopped_thread BLOB REFERENCES threads(id),
    PRIMARY KEY (subject, id)
);
CREATE TABLE runs (
    seq INTEGER PRIMARY KEY, id BLOB UNIQUE NOT NULL,
    thread_id BLOB NOT NULL REFERENCES threads(id), prompt TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('queued','held','running','settling','succeeded','failed','stopped')),
    predecessor BLOB REFERENCES runs(id),
    stop_subject TEXT, after_stop BLOB,
    stopping INTEGER NOT NULL DEFAULT 0,
    turn_id BLOB UNIQUE, stop_reason TEXT, released INTEGER NOT NULL DEFAULT 0,
    effects TEXT
);
CREATE INDEX queue ON runs(thread_id, state, seq);
CREATE UNIQUE INDEX foreground ON runs(thread_id) WHERE state IN ('running','settling');
-- NULL delivery means not yet claimed. Once claimed, only query this operation.
CREATE TABLE operations (
    id BLOB PRIMARY KEY NOT NULL, run_id BLOB REFERENCES runs(id), thread_id BLOB REFERENCES threads(id),
    kind TEXT NOT NULL CHECK (kind IN ('start','cancel','open')), delivery TEXT,
    CHECK ((kind='open' AND thread_id IS NOT NULL AND run_id IS NULL) OR
           (kind<>'open' AND run_id IS NOT NULL AND thread_id IS NULL)),
    UNIQUE (run_id, kind), UNIQUE (thread_id, kind)
);
PRAGMA user_version = 2;
