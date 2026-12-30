-- Rebuild the v5 state constraint without changing IDs referenced by operations or Turns.
CREATE TABLE runs_v6 (
    seq INTEGER PRIMARY KEY, id BLOB UNIQUE NOT NULL,
    thread_id BLOB NOT NULL REFERENCES threads(id), prompt TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('queued','held','running','waiting','pausing','paused',
                                        'settling','succeeded','failed','stopped')),
    predecessor BLOB REFERENCES runs(id), stop_subject TEXT, after_stop BLOB,
    stopping INTEGER NOT NULL DEFAULT 0 CHECK (NOT stopping OR state IN ('settling','stopped')),
    next_after_turn_id BLOB UNIQUE, next_prompt TEXT,
    control_revision INTEGER NOT NULL DEFAULT 0,
    waiting_start_id BLOB REFERENCES turns(start_id),
    -- Settling retains prior ownership: withdrawing an unclaimed item never takes the slot.
    foreground INTEGER NOT NULL DEFAULT 0 CHECK (foreground IN (0,1)),
    CHECK (state='settling' OR foreground=(state IN ('running','waiting','pausing','paused'))),
    CHECK ((next_after_turn_id IS NULL) = (next_prompt IS NULL)),
    CHECK (next_prompt IS NULL OR state IN ('running','waiting','pausing','paused')),
    CHECK (state IN ('pausing','paused') OR (state='waiting')=(waiting_start_id IS NOT NULL))
);
INSERT INTO runs_v6(seq,id,thread_id,prompt,state,predecessor,stop_subject,after_stop,stopping,
                    next_after_turn_id,next_prompt,foreground)
SELECT seq,id,thread_id,prompt,state,predecessor,stop_subject,after_stop,stopping,
       next_after_turn_id,next_prompt,state IN ('running','settling') FROM runs;
DROP TABLE runs;
ALTER TABLE runs_v6 RENAME TO runs;
CREATE INDEX queue ON runs(thread_id,state,seq);
CREATE UNIQUE INDEX foreground ON runs(thread_id) WHERE foreground=1;

-- Every writer, including bulk queue updates, follows the same graph (§2.1).
CREATE TRIGGER run_transition BEFORE UPDATE OF state ON runs
WHEN OLD.state<>NEW.state AND NOT CASE OLD.state
    WHEN 'queued' THEN NEW.state IN ('running','held','settling')
    WHEN 'held' THEN NEW.state IN ('queued','settling')
    WHEN 'running' THEN NEW.state IN ('waiting','pausing','settling')
    WHEN 'waiting' THEN NEW.state IN ('running','pausing','settling')
    WHEN 'pausing' THEN NEW.state IN ('paused','settling')
    WHEN 'paused' THEN NEW.state IN ('running','waiting','settling')
    WHEN 'settling' THEN NEW.state IN ('succeeded','failed','stopped')
    ELSE 0 END
BEGIN SELECT RAISE(ABORT,'illegal Run transition'); END;

CREATE TRIGGER run_boundary BEFORE UPDATE OF state ON runs
WHEN NEW.state IN ('paused','succeeded','failed','stopped') AND EXISTS (
    SELECT 1 FROM turns WHERE run_id=NEW.id AND settled=0)
BEGIN SELECT RAISE(ABORT,'unsettled Turn'); END;

CREATE TRIGGER run_revision AFTER UPDATE OF state,stopping,next_after_turn_id,waiting_start_id ON runs
WHEN OLD.state<>NEW.state OR OLD.stopping<>NEW.stopping
  OR OLD.next_after_turn_id IS NOT NEW.next_after_turn_id OR OLD.waiting_start_id IS NOT NEW.waiting_start_id
BEGIN UPDATE runs SET control_revision=control_revision+1 WHERE id=NEW.id; END;

-- An old pending approval is a wait, not authorization to answer after takeover.
UPDATE runs SET state='waiting',waiting_start_id=e.start_id FROM turns e
WHERE runs.id=e.run_id AND runs.state='running' AND e.settled=0
  AND EXISTS (SELECT 1 FROM permissions p WHERE p.start_id=e.start_id AND p.state IN ('pending','answered'));
PRAGMA user_version = 6;
