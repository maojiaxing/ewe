ALTER TABLE runs ADD COLUMN continues_from BLOB REFERENCES runs(id);
ALTER TABLE turns ADD COLUMN superseded INTEGER NOT NULL DEFAULT 0 CHECK (superseded IN (0,1));
CREATE TABLE supplements (
    seq INTEGER PRIMARY KEY, subject TEXT NOT NULL, command_id BLOB NOT NULL,
    run_id BLOB NOT NULL REFERENCES runs(id), prompt TEXT NOT NULL,
    start_id BLOB REFERENCES turns(start_id), UNIQUE(subject,command_id),
    FOREIGN KEY(subject,command_id) REFERENCES commands(subject,id) DEFERRABLE INITIALLY DEFERRED
);
CREATE INDEX supplements_by_run ON supplements(run_id,seq);
PRAGMA user_version = 9;
