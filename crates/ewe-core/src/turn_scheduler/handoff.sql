-- The checkpoint and its one successor are committed before any Session change.
ALTER TABLE runs ADD COLUMN epoch INTEGER NOT NULL DEFAULT 1 CHECK(epoch>0);
CREATE TABLE checkpoints (
    run_id BLOB NOT NULL REFERENCES runs(id), epoch INTEGER NOT NULL,
    turn_id BLOB NOT NULL UNIQUE REFERENCES turns(turn_id),
    summary TEXT NOT NULL, markdown TEXT NOT NULL, workspace_version TEXT NOT NULL,
    from_session BLOB NOT NULL, open_id BLOB UNIQUE REFERENCES operations(id),
    to_session BLOB UNIQUE, resume_start BLOB UNIQUE REFERENCES turns(start_id),
    PRIMARY KEY(run_id,epoch), CHECK (from_session<>to_session),
    CHECK (resume_start IS NULL OR to_session IS NOT NULL)
);
CREATE VIEW pending_rotations AS
SELECT r.thread_id,r.id AS run_id,c.turn_id,c.from_session,c.open_id FROM runs r
JOIN checkpoints c ON c.run_id=r.id AND c.epoch=r.epoch AND c.turn_id=r.next_after_turn_id
JOIN turns e ON e.turn_id=c.turn_id AND e.run_id=r.id
WHERE c.to_session IS NULL AND e.settled AND NOT e.superseded;
