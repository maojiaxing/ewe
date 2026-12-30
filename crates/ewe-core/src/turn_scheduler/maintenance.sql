-- A Thread may open again only after its discarded binding was verifiably closed.
CREATE TABLE operations_v9 (
    id BLOB PRIMARY KEY NOT NULL, run_id BLOB REFERENCES runs(id), thread_id BLOB REFERENCES threads(id),
    kind TEXT NOT NULL CHECK(kind IN ('start','cancel','open','permission','close','ack')),
    delivery TEXT, target_id BLOB REFERENCES operations_v9(id), result TEXT, retired INTEGER NOT NULL DEFAULT 0,
    CHECK ((kind IN ('open','close','ack'))=(thread_id IS NOT NULL)),
    CHECK (kind='open' OR (thread_id IS NULL)=(run_id IS NOT NULL)),
    CHECK ((kind IN ('close','ack'))=(target_id IS NOT NULL)),
    UNIQUE (kind,target_id)
);
INSERT INTO operations_v9(id,run_id,thread_id,kind,delivery) SELECT id,run_id,thread_id,kind,delivery FROM operations;
DROP TABLE operations;
ALTER TABLE operations_v9 RENAME TO operations;
CREATE INDEX run_operations ON operations(run_id,kind);
CREATE UNIQUE INDEX current_open ON operations(thread_id) WHERE kind='open' AND NOT retired;
CREATE INDEX cleanup ON operations(kind) WHERE result IS NULL AND kind IN ('cancel','close','ack');
UPDATE operations SET run_id=(SELECT id FROM runs WHERE thread_id=operations.thread_id AND state='queued'
    AND after_stop IS NULL ORDER BY seq LIMIT 1) WHERE kind='open' AND thread_id IN
    (SELECT id FROM threads WHERE target IS NULL AND open_error IS NULL);
ALTER TABLE turns ADD COLUMN attempt INTEGER NOT NULL DEFAULT 0 CHECK (attempt BETWEEN 0 AND 3);
ALTER TABLE turns ADD COLUMN resource_rejection TEXT;
ALTER TABLE turns ADD COLUMN retry_ms INTEGER;
PRAGMA user_version = 8;
