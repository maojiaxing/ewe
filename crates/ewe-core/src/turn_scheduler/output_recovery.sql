ALTER TABLE turn_output ADD COLUMN recovery_seq TEXT;
-- v13 trusted equality. Recheck any interrupted tail that can still gate a new ACK.
UPDATE turn_output SET recovery_seq=final_seq,final_seq=NULL
WHERE final_seq IS NOT NULL AND start_id IN (
    SELECT e.start_id FROM turns e WHERE e.stop_reason=json_quote('interrupted')
    AND (e.settled=0 OR e.effect_review IS NOT NULL OR EXISTS (
        SELECT 1 FROM operations a JOIN operations src ON src.id=a.target_id
        WHERE a.kind='ack' AND a.delivery IS NULL AND coalesce(src.emergency_start_id,src.id)=e.start_id
    ))
);

-- A claimed ACK remains query-only (claim_maintenance requires NULL delivery).
-- It must not let an unclaimed Start or emergency Cancel ACK bypass the tail check.
DROP VIEW ready_maintenance;
CREATE VIEW ready_maintenance AS
SELECT o.rowid AS claim_seq,o.* FROM operations o
LEFT JOIN operations src ON src.id=o.target_id
LEFT JOIN turns e ON e.start_id=src.emergency_start_id
LEFT JOIN turn_output p ON p.start_id=coalesce(src.emergency_start_id,o.target_id)
WHERE o.result IS NULL AND o.kind IN ('cancel','close','ack')
    AND (o.kind<>'cancel' OR o.delivery IS NOT NULL)
    AND (src.emergency_start_id IS NULL OR e.settled=1)
    AND (p.start_id IS NULL OR p.cursor=p.final_seq
         OR (o.kind='ack' AND o.delivery IS NOT NULL));
PRAGMA user_version = 14;
