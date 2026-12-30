-- A missing Stop is not a negative decision. A submitted dependency is scoped
-- by the authenticated principal; other clients cannot resolve it by ID alone.
CREATE VIEW queue_blocks AS
SELECT r.id AS run_id, CASE WHEN r.after_stop IS NOT NULL THEN
    CASE WHEN c.id IS NULL THEN 'stop_missing' ELSE 'stop_not_accepted' END
    ELSE 'predecessor_unsuccessful' END AS reason
FROM runs r LEFT JOIN commands c ON c.subject=r.stop_subject AND c.id=r.after_stop
LEFT JOIN runs p ON p.id=r.predecessor
WHERE r.state='queued' AND (r.after_stop IS NOT NULL OR p.state IN ('failed','stopped'));
CREATE INDEX stop_dependencies ON runs(stop_subject,after_stop) WHERE after_stop IS NOT NULL;
PRAGMA user_version = 13;
