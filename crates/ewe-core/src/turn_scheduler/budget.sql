-- A charge belongs to the Worker Start, not to a query or an output stream.
ALTER TABLE turns ADD COLUMN usage TEXT;
ALTER TABLE runs ADD COLUMN tokens_remaining INTEGER CHECK (tokens_remaining >= 0);
ALTER TABLE runs ADD COLUMN deadline_ms INTEGER;
ALTER TABLE runs ADD COLUMN budget_block TEXT;
CREATE INDEX run_deadlines ON runs(deadline_ms) WHERE foreground AND budget_block IS NULL;
PRAGMA user_version = 12;
