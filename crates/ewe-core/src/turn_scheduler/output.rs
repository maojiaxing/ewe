use super::*;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Output {
    pub cursor: String,
    pub final_seq: Option<String>,
    /// Durable control watermark, not proof of the output tail and never an ACK fence.
    pub recovery_seq: Option<String>,
    pub input_ack: Option<bool>,
    pub text: String,
    pub truncated: bool,
    pub blocked: bool,
}

pub struct OutputReader {
    pub start_id: Uuid,
    pub spec: SessionSpec,
    pub after: u64,
    pub check_tail: bool,
    pub next_ms: i64,
}

pub(super) fn observe(
    tx: &Transaction<'_>,
    start: Uuid,
    end: Option<(StopReason, u64)>,
    ack: Option<bool>,
) -> Result<bool> {
    let mut changed = tx.execute(
        "INSERT INTO turn_output(start_id,input_ack) VALUES(?1,?2)
         ON CONFLICT(start_id) DO UPDATE SET input_ack=?2
         WHERE ?2 IS NOT NULL AND (input_ack IS NULL OR input_ack<?2)",
        params![start, ack],
    )?;
    if let Some((reason, end)) = end {
        let (cursor, previous): (String, Option<String>) = tx.query_row(
            "SELECT cursor,coalesce(final_seq,recovery_seq) FROM turn_output WHERE start_id=?",
            [start],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let interrupted = reason == StopReason::Interrupted;
        let regressed = end < cursor.parse::<u64>()?;
        ensure!(interrupted || !regressed, "final output cursor regressed");
        if let Some(previous) = previous {
            ensure!(
                previous == end.to_string(),
                "conflicting final output cursor"
            );
        } else if interrupted {
            // Even equality needs a new attach after this receipt. Never rewind local text.
            changed += tx.execute(
                "UPDATE turn_output SET recovery_seq=?1,truncated=truncated OR ?2,
                 failures=0,next_ms=CASE WHEN NOT ?2 THEN 0 END WHERE start_id=?3",
                params![end.to_string(), regressed, start],
            )?;
        } else {
            changed += tx.execute(
                "UPDATE turn_output SET final_seq=? WHERE start_id=?",
                params![end.to_string(), start],
            )?;
        }
    }
    Ok(changed != 0)
}

impl TurnScheduler {
    pub fn output_ended(&self, start: Uuid) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT coalesce(final_seq,recovery_seq) IS NOT NULL FROM turn_output WHERE start_id=?",
            [start],
            |row| row.get(0),
        )?)
    }

    pub fn pending_outputs(&self) -> Result<Vec<OutputReader>> {
        let mut stmt = self.db.prepare(
            "SELECT o.start_id,t.spec,o.cursor,o.next_ms,o.recovery_seq IS o.cursor
             FROM turn_output o JOIN turns e USING(start_id)
             JOIN runs r ON r.id=e.run_id JOIN threads t ON t.id=r.thread_id
             WHERE o.final_seq IS NOT o.cursor AND o.next_ms IS NOT NULL ORDER BY o.next_ms",
        )?;
        let mut rows = stmt.query([])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            pending.push(OutputReader {
                start_id: row.get(0)?,
                spec: serde_json::from_str(&row.get::<_, String>(1)?)?,
                after: row.get::<_, String>(2)?.parse()?,
                next_ms: row.get(3)?,
                check_tail: row.get(4)?,
            });
        }
        Ok(pending)
    }

    /// Only an attach opened *after* the interrupted receipt, at its exact watermark,
    /// can confirm a known end. A lost tail keeps final_seq NULL, blocking both ACKs.
    pub fn check_output_tail(&mut self, start: Uuid, after: u64, truncated: bool) -> Result<()> {
        self.write(|tx| {
            if tx.execute(
                "UPDATE turn_output SET truncated=truncated OR ?1,
                 final_seq=CASE WHEN NOT ?1 THEN recovery_seq END,
                 recovery_seq=CASE WHEN ?1 THEN recovery_seq END, next_ms=NULL
                 WHERE start_id=?2 AND cursor=?3 AND recovery_seq=?3 AND next_ms IS NOT NULL",
                params![truncated, start, after.to_string()],
            )? != 0
            {
                advance(tx)?;
            }
            Ok(())
        })
    }

    /// A gap is a presentation fact and a hint to query this Start, not a release.
    pub fn output_gap(&mut self, start: Uuid, after: u64) -> Result<()> {
        self.write(|tx| {
            if tx.execute(
                "UPDATE turn_output SET truncated=1 WHERE start_id=? AND cursor=?
                 AND final_seq IS NOT cursor AND next_ms IS NOT NULL",
                params![start, after.to_string()],
            )? != 0
            {
                recovery::expedite(tx, start, None)?;
                advance(tx)?;
            }
            Ok(())
        })
    }

    /// Only the verified reader may advance its own cursor. Never apply output as control facts.
    /// False means the reader is stale or passed the confirmed end; storage errors are fatal.
    pub fn append_output(
        &mut self,
        start: Uuid,
        after: u64,
        cursor: u64,
        text: &str,
        truncated: bool,
    ) -> Result<bool> {
        ensure!(
            cursor > after || (truncated && cursor == after && text.is_empty()),
            "invalid output range"
        );
        self.write(|tx| {
            let end: Option<String> = tx.query_row("SELECT coalesce(final_seq,recovery_seq) FROM turn_output WHERE start_id=?", [start], |r| r.get(0))?;
            if end.map(|s| s.parse::<u64>()).transpose()?.is_some_and(|n| cursor > n) {
                return Ok(false);
            }
            let changed = tx.execute("UPDATE turn_output SET cursor=?1,truncated=truncated OR ?2,
                failures=CASE WHEN cursor<>?1 THEN 0 ELSE failures END,next_ms=0
                WHERE start_id=?3 AND cursor=?4 AND next_ms IS NOT NULL AND (cursor<>?1 OR truncated=0)",
                params![cursor.to_string(),truncated,start,after.to_string()])?;
            if changed == 0 { return Ok(false); }
            if !text.is_empty() {
                tx.execute("INSERT INTO output_chunks VALUES(?,?)",params![start,text])?;
            }
            advance(tx)?;
            Ok(true)
        })
    }

    pub fn output_disconnected(&mut self, start: Uuid, now: i64) -> Result<()> {
        self.write(|tx| {
            if tx.execute(
                "UPDATE turn_output SET failures=failures+1,
                next_ms=CASE WHEN failures<5 THEN ?+(250 << failures) END
                WHERE start_id=? AND final_seq IS NOT cursor AND next_ms IS NOT NULL",
                params![now, start],
            )? != 0
            {
                advance(tx)?;
            }
            Ok(())
        })
    }
}
