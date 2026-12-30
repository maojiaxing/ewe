-- One row per claimed Start. A real Turn ID is only known after acceptance.
CREATE TABLE turns (
    seq INTEGER PRIMARY KEY,
    run_id BLOB NOT NULL REFERENCES runs(id), prompt TEXT NOT NULL,
    start_id BLOB NOT NULL UNIQUE REFERENCES operations(id),
    cancel_id BLOB UNIQUE REFERENCES operations(id),
    turn_id BLOB UNIQUE, stop_reason TEXT, released INTEGER NOT NULL DEFAULT 0,
    effects TEXT, settled INTEGER NOT NULL DEFAULT 0,
    CHECK (NOT settled OR turn_id IS NULL OR
           (stop_reason IS NOT NULL AND released AND effects IS NOT NULL AND effects <> '"unknown"'))
);
CREATE UNIQUE INDEX active_turn ON turns(run_id) WHERE settled=0;
CREATE INDEX turn_history ON turns(run_id,seq);
INSERT INTO turns(run_id,prompt,start_id,cancel_id,turn_id,stop_reason,released,effects,settled)
SELECT r.id,r.prompt,s.id,c.id,r.turn_id,r.stop_reason,r.released,r.effects,
       r.state IN ('succeeded','failed','stopped')
FROM runs r JOIN operations s ON s.run_id=r.id AND s.kind='start'
LEFT JOIN operations c ON c.run_id=r.id AND c.kind='cancel';
DROP INDEX run_operation;
CREATE INDEX run_operations ON operations(run_id,kind);

-- The Run owns the next decision, not the last execution's mutable facts.
ALTER TABLE runs RENAME COLUMN turn_id TO next_after_turn_id;
UPDATE runs SET next_after_turn_id=NULL;
ALTER TABLE runs ADD COLUMN next_prompt TEXT CHECK ((next_after_turn_id IS NULL) = (next_prompt IS NULL));
ALTER TABLE runs DROP COLUMN stop_reason;
ALTER TABLE runs DROP COLUMN released;
ALTER TABLE runs DROP COLUMN effects;
PRAGMA user_version = 5;
