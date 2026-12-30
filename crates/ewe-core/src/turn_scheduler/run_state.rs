//! Run transitions are serialized with their causes. The database enforces the
//! graph and increments the Run's control revision independently of UI updates.
use super::*;
use Disposition::*;

pub(super) fn check_active(
    tx: &Transaction<'_>,
    thread: Uuid,
    run: Uuid,
    expected: i64,
) -> Result<Option<commands::Decision>> {
    let current = tx.query_row(
        "SELECT control_revision,state IN ('running','waiting') FROM runs WHERE thread_id=? AND id=?",
        [thread,run],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,bool>(1)?))).optional()?;
    Ok(match current {
        None => Some((run, Rejected, Some("unknown_run"))),
        Some((revision, _)) if revision != expected => Some((run, Conflict, Some("run_changed"))),
        Some((_, false)) => Some((run, Conflict, Some("invalid_run_state"))),
        _ => None,
    })
}

pub(super) fn control(
    tx: &Transaction<'_>,
    thread: Uuid,
    run: Uuid,
    expected: i64,
    pause: bool,
) -> Result<commands::Decision> {
    let current = tx
        .query_row(
            "SELECT json_quote(state),control_revision FROM runs WHERE thread_id=? AND id=?",
            [thread, run],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?;
    let Some((state, revision)) = current else {
        return Ok((run, Rejected, Some("unknown_run")));
    };
    if revision != expected {
        return Ok((run, Conflict, Some("run_changed")));
    }
    match (pause, serde_json::from_str::<RunState>(&state)?) {
        (true, RunState::Running | RunState::Waiting) => {
            pause_run(tx, run)?;
        }
        (false, RunState::Paused) => {
            if budget::blocked(tx, run)? {
                return Ok((run, Conflict, Some("budget_blocked")));
            }
            tx.execute("UPDATE runs SET state=CASE WHEN waiting_start_id IS NULL THEN 'running' ELSE 'waiting' END
                WHERE id=?",[run])?;
        }
        _ => return Ok((run, Conflict, Some("invalid_run_state"))),
    }
    Ok((run, Accepted, None))
}

pub(super) fn pause_run(tx: &Transaction<'_>, run: Uuid) -> Result<()> {
    tx.execute(
        "UPDATE runs SET state='pausing' WHERE id=? AND state IN ('running','waiting')",
        [run],
    )?;
    // An Allow waiting for reinspection must not survive a pause. Already
    // claimed replies are reconciled by their original operation IDs.
    tx.execute(
        "UPDATE permissions SET state='revoked' WHERE state='answered' AND decision='allow'
                AND start_id=(SELECT start_id FROM turns WHERE run_id=? AND settled=0)",
        [run],
    )?;
    pause_at_boundary(tx, run)?;
    Ok(())
}

pub(super) fn pause_at_boundary(tx: &Transaction<'_>, run: Uuid) -> Result<()> {
    tx.execute(
        "UPDATE runs SET state='paused' WHERE id=?1 AND state='pausing' AND (next_prompt IS NOT NULL OR waiting_start_id IS NOT NULL)
        AND NOT EXISTS (SELECT 1 FROM turns WHERE run_id=?1 AND settled=0)",
        [run],
    )?;
    Ok(())
}

/// A local deadline or answer does not prove that the Worker left its wait.
pub(super) fn permission_wait(
    tx: &Transaction<'_>,
    run: Uuid,
    start: Option<Uuid>,
) -> Result<usize> {
    Ok(tx.execute(
        "UPDATE runs SET waiting_start_id=?1,state=CASE
        WHEN state='pausing' THEN state WHEN ?1 IS NULL THEN 'running' ELSE 'waiting' END
        WHERE id=?2 AND state IN ('running','waiting','pausing') AND waiting_start_id IS NOT ?1",
        params![start, run],
    )?)
}

/// Even an immediate completion goes through Settling in the same transaction.
pub(super) fn settle(
    tx: &Transaction<'_>,
    run: Uuid,
    stopping: bool,
    terminal: Option<RunState>,
) -> Result<()> {
    tx.execute(
        "UPDATE runs SET state='settling',stopping=stopping OR ?,waiting_start_id=NULL,
        next_after_turn_id=NULL,next_prompt=NULL,wait_question=NULL,wait_event_id=NULL,wait_deadline_ms=NULL WHERE id=?",
        params![stopping, run],
    )?;
    if let Some(outcome) = terminal {
        tx.execute(
            "UPDATE supplements SET start_id=NULL WHERE run_id=?1 AND start_id IN
            (SELECT start_id FROM turns WHERE run_id=?1 AND turn_id IS NULL)",
            [run],
        )?;
        tx.execute(
            "UPDATE runs SET state=json_extract(?,'$'),foreground=0 WHERE id=?",
            params![serde_json::to_string(&outcome)?, run],
        )?;
    }
    Ok(())
}
