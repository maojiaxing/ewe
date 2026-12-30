-- Keep presentation progress separate from control and resource settlement.
CREATE TABLE turn_output (
    start_id BLOB PRIMARY KEY NOT NULL REFERENCES turns(start_id),
    cursor TEXT NOT NULL DEFAULT '0', final_seq TEXT, input_ack INTEGER,
    truncated INTEGER NOT NULL DEFAULT 0, failures INTEGER NOT NULL DEFAULT 0,
    next_ms INTEGER DEFAULT 0
);
CREATE INDEX pending_output ON turn_output(next_ms) WHERE final_seq IS NOT cursor;
CREATE TABLE output_chunks (
    start_id BLOB NOT NULL REFERENCES turn_output(start_id), text TEXT NOT NULL
);
CREATE INDEX chunks_by_start ON output_chunks(start_id);

