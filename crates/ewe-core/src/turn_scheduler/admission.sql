-- Pin the original Unix file and the grant sequence independently of the
-- event cursor: a control handoff need not emit an execution event.
ALTER TABLE domain ADD COLUMN store_identity TEXT;
ALTER TABLE runtime_guard ADD COLUMN control_generation TEXT;

-- The foreground Run is the root until hosted children are supported. Legacy
-- Runs share one anonymous quota bucket; never infer authority from this field.
ALTER TABLE runs ADD COLUMN submitted_by TEXT;
ALTER TABLE runs ADD COLUMN wait_question TEXT CHECK (wait_question IS NULL OR next_prompt IS NOT NULL);
ALTER TABLE runs ADD COLUMN wait_event_id BLOB CHECK (wait_event_id IS NULL OR wait_question IS NOT NULL);
ALTER TABLE runs ADD COLUMN wait_deadline_ms INTEGER CHECK ((wait_deadline_ms IS NULL) = (wait_event_id IS NULL));
CREATE INDEX wait_deadlines ON runs(wait_deadline_ms) WHERE wait_deadline_ms IS NOT NULL;
ALTER TABLE threads ADD COLUMN dispatch_ticket INTEGER NOT NULL DEFAULT 0;
CREATE INDEX live_runs ON runs(id) WHERE state NOT IN ('succeeded','failed','stopped');

-- Reserve a claimed prompt until it settles, including any not-started retry.
-- Supplements already assembled into that prompt must not be counted twice.
CREATE VIEW pending_load AS
SELECT r.id, r.submitted_by,
    CASE WHEN state IN ('queued','held') THEN octet_length(prompt)
         ELSE coalesce((SELECT octet_length(e.prompt) FROM turns e WHERE e.run_id=r.id
             AND (e.settled=0 OR (e.resource_rejection IS NOT NULL AND e.start_id=r.waiting_start_id))),0) END AS current_bytes,
    coalesce(octet_length(wait_question),0) AS wait_bytes,
    coalesce(octet_length(next_prompt),0) + coalesce((SELECT sum(octet_length(s.prompt)+2)
        FROM supplements s WHERE s.run_id=r.id AND s.start_id IS NULL),0) AS next_bytes,
    1 + (next_prompt IS NOT NULL) + (SELECT count(*) FROM supplements s
        WHERE s.run_id=r.id AND s.start_id IS NULL) AS items
FROM runs r WHERE state NOT IN ('succeeded','failed','stopped');

-- Inventory, Session Open, Start and the blocked-reason projection must all see
-- the same head. A future retry remains visible to the runtime's wake timer.
CREATE VIEW ready_starts AS
SELECT r.id,r.thread_id,r.seq,r.state='queued' AS first,retry.start_id AS retry_id,retry.retry_ms
FROM runs r LEFT JOIN turns retry ON retry.start_id=r.waiting_start_id
WHERE (r.state='running' AND r.stopping=0 AND r.wait_question IS NULL AND EXISTS (
        SELECT 1 FROM turns e WHERE e.run_id=r.id AND e.turn_id=r.next_after_turn_id
        AND e.settled=1 AND (e.stop_reason=json_quote('completed') OR e.superseded)))
   OR (r.state='waiting' AND retry.settled=1 AND retry.resource_rejection IS NOT NULL AND retry.retry_ms IS NOT NULL)
   OR (r.state='queued' AND r.after_stop IS NULL
        AND NOT EXISTS (SELECT 1 FROM runs q WHERE q.thread_id=r.thread_id AND q.foreground=1)
        AND (r.predecessor IS NULL OR EXISTS (SELECT 1 FROM runs p WHERE p.id=r.predecessor AND p.state='succeeded')));
-- Imported Cancel receipts have no local delivery: the writer was frozen.
ALTER TABLE operations ADD COLUMN emergency_start_id BLOB REFERENCES turns(start_id)
    CHECK (emergency_start_id IS NULL OR (kind='cancel' AND delivery IS NULL AND result IS NOT NULL));
-- A recovered emergency Cancel and its Start share the same release/output
-- barrier. Discovery and claim must agree, including after a restart.
CREATE VIEW ready_maintenance AS
SELECT o.rowid AS claim_seq,o.* FROM operations o
LEFT JOIN operations src ON src.id=o.target_id
LEFT JOIN turns e ON e.start_id=src.emergency_start_id
LEFT JOIN turn_output p ON p.start_id=coalesce(src.emergency_start_id,o.target_id)
WHERE o.result IS NULL AND o.kind IN ('cancel','close','ack')
    AND (o.kind<>'cancel' OR o.delivery IS NOT NULL)
    AND (src.emergency_start_id IS NULL OR e.settled=1)
    AND (p.start_id IS NULL OR p.cursor=p.final_seq);
PRAGMA user_version = 11;
