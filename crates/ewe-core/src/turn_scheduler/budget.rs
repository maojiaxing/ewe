use super::*;

// Commands and claims can race the next runtime deadline sweep.
pub(super) fn blocked(db: &Connection, run: Uuid) -> Result<bool> {
    Ok(db
        .prepare("SELECT 1 FROM runs WHERE id=? AND (deadline_ms<=? OR budget_block IS NOT NULL)")?
        .exists(params![run, unix_ms()?])?)
}

/// Count a final cumulative sample once, even if release arrives in another query.
pub(super) fn record_usage(
    tx: &Transaction<'_>,
    run: Uuid,
    start: Uuid,
    usage: &TokenUsage,
) -> Result<bool> {
    let encoded = serde_json::to_string(usage)?;
    if tx.execute(
        "UPDATE turns SET usage=? WHERE start_id=? AND usage IS NULL",
        params![encoded, start],
    )? == 0
    {
        ensure!(
            tx.prepare("SELECT 1 FROM turns WHERE start_id=? AND usage=?")?
                .exists(params![start, encoded])?,
            "conflicting final usage"
        );
        return Ok(false);
    }
    let spent = usage.input_tokens.saturating_add(usage.output_tokens);
    tx.execute(
        "UPDATE runs SET tokens_remaining=max(0,tokens_remaining-?) WHERE id=? AND tokens_remaining IS NOT NULL",
        params![i64::try_from(spent).unwrap_or(i64::MAX),run],
    )?;
    Ok(true)
}

pub(super) fn check_tokens(tx: &Transaction<'_>, run: Uuid, start: Uuid) -> Result<()> {
    let reason: Option<String> = tx.query_row(
        "SELECT CASE WHEN tokens_remaining=0 THEN 'token_budget_exhausted'
            WHEN tokens_remaining IS NOT NULL AND (SELECT usage IS NULL FROM turns WHERE start_id=?)
            THEN 'usage_unavailable' END FROM runs WHERE id=?",
        [start, run],
        |r| r.get(0),
    )?;
    if let Some(reason) = reason {
        block(tx, run, &reason)?;
    }
    Ok(())
}

fn block(tx: &Transaction<'_>, run: Uuid, reason: &str) -> Result<()> {
    tx.execute(
        "UPDATE runs SET budget_block=?,control_revision=control_revision+1 WHERE id=? AND budget_block IS NULL",
        params![reason,run],
    )?;
    run_state::pause_run(tx, run)
}

impl TurnScheduler {
    /// Elapsed time includes waits and restarts. Expiry can pause, never certify release.
    pub fn expire_budgets(&mut self, now_ms: i64) -> Result<Option<i64>> {
        self.write(|tx| {
            let expired = tx
                .prepare(
                    "SELECT id FROM runs WHERE foreground AND budget_block IS NULL
                AND deadline_ms<=? AND state<>'settling'",
                )?
                .query_map([now_ms], |r| r.get::<_, Uuid>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for &run in &expired {
                block(tx, run, "time_budget_exhausted")?;
            }
            if !expired.is_empty() {
                advance(tx)?;
            }
            Ok(tx.query_row(
                "SELECT min(deadline_ms) FROM runs WHERE foreground AND budget_block IS NULL
                AND state<>'settling'",
                [],
                |r| r.get(0),
            )?)
        })
    }
}
