-- The v5 CHECK constrains the local resolution. All readers of effects still
-- see the Worker's original unknown, even after a human resolves the Run.
ALTER TABLE turns RENAME COLUMN effects TO resolution;
ALTER TABLE turns ADD COLUMN effect_review TEXT;
ALTER TABLE turns ADD COLUMN effects TEXT AS
    (CASE WHEN effect_review IS NULL THEN resolution ELSE '"unknown"' END);

-- A human review is local evidence only. Keep the Worker's emergency receipt, too.
CREATE VIEW dispatchable_maintenance AS SELECT m.* FROM ready_maintenance m
WHERE NOT EXISTS (SELECT 1 FROM operations src JOIN turns e ON e.start_id=coalesce(src.emergency_start_id,src.id)
                  WHERE src.id=m.target_id AND e.effect_review IS NOT NULL);
