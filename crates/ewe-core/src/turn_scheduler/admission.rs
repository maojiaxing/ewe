//! Admission is local to the single Worker domain. A claimed Start is a
//! reservation, even while its receipt is missing. Neither Pause nor a new
//! control generation resets the Run's spend.
use super::*;

pub const MAX_ROOT_STARTS: usize = 256;
// Leave room for worst-case JSON escaping inside the Worker's 2 MiB frame.
pub const MAX_PROMPT_BYTES: usize = 256 * 1024;
pub const MAX_QUEUE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_QUEUE_ITEMS: usize = 1024;
pub const MAX_ACTIVE_STARTS: i64 = 8;
pub const MAX_SUBJECT_STARTS: i64 = 4;

pub(super) fn exhausted(db: &Connection, run: Uuid) -> Result<bool> {
    Ok(db.query_row(
        "SELECT count(*)>=? FROM turns WHERE run_id=?",
        params![MAX_ROOT_STARTS as i64, run],
        |r| r.get(0),
    )?)
}

/// Validate the *result* of a compound command. Roll back the plan, cancellation
/// and queue changes together, but keep the rejection receipt in the outer tx.
pub(super) fn admit(
    tx: &Transaction<'_>,
    subject: &str,
    command_id: Uuid,
    command: &Command,
) -> Result<commands::Decision> {
    use Command::*;
    let (target, prompt) = match command {
        Submit {
            thread_id, prompt, ..
        } => (thread_id, prompt),
        Continue {
            continues_from,
            prompt,
            ..
        } => (continues_from, prompt),
        Steer { run_id, prompt, .. }
        | Supplement { run_id, prompt, .. }
        | PlanNextTurn { run_id, prompt, .. }
        | PlanHandoff { run_id, markdown: prompt, .. }
        | PlanWait { run_id, prompt, .. }
        | AnswerDecision {
            run_id,
            answer: DecisionAnswer::Revise { prompt },
            ..
        }
        | StopAndReplace { run_id, prompt, .. } => (run_id, prompt),
        _ => return commands::decide(tx, subject, command_id, command),
    };
    let reject = |why| (*target, Disposition::Rejected, Some(why));
    if prompt.len() > MAX_PROMPT_BYTES {
        return Ok(reject("prompt_too_large"));
    }
    tx.execute_batch("SAVEPOINT input")?;
    let mut decision = commands::decide(tx, subject, command_id, command)?;
    if decision.1 == Disposition::Accepted {
        let run = decision.0;
        let reason = if exhausted(tx, run)? {
            Some("start_budget_exhausted")
        } else if tx.query_row(
            "SELECT next_bytes>? FROM pending_load WHERE id=?",
            params![MAX_PROMPT_BYTES as i64, run],
            |r| r.get(0),
        )? {
            Some("prompt_too_large")
        } else if tx.query_row(
            "SELECT sum(items)>? OR sum(current_bytes+next_bytes+wait_bytes)>? FROM pending_load",
            params![MAX_QUEUE_ITEMS as i64, MAX_QUEUE_BYTES as i64],
            |r| r.get(0),
        )? {
            Some("queue_full")
        } else {
            None
        };
        if let Some(reason) = reason {
            tx.execute_batch("ROLLBACK TO input")?;
            decision = reject(reason);
        }
    }
    tx.execute_batch("RELEASE input")?;
    Ok(decision)
}

pub(super) struct Candidate {
    pub run: Uuid,
    pub first: bool,
    pub retry: Option<Uuid>,
    pub blocked: Option<&'static str>,
}

pub(super) fn candidate(
    db: &Connection,
    thread: Uuid,
    active_limit: i64,
) -> Result<Option<Candidate>> {
    let row = db.query_row(
        "SELECT id,first,retry_id FROM ready_starts WHERE thread_id=? AND (retry_ms IS NULL OR retry_ms<=?) ORDER BY seq LIMIT 1",
        params![thread, unix_ms()?], |r| Ok((r.get::<_,Uuid>(0)?, r.get::<_,bool>(1)?, r.get::<_,Option<Uuid>>(2)?)),
    ).optional()?;
    let Some((run, first, retry)) = row else {
        return Ok(None);
    };
    let (size, actor): (i64,Option<String>) = db.query_row(
        "SELECT CASE WHEN ? THEN current_bytes ELSE next_bytes END,submitted_by FROM pending_load WHERE id=?",
        params![first || retry.is_some(),run],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let (active, own): (i64,i64) = db.query_row(
        "SELECT count(*),count(*) FILTER (WHERE r.submitted_by IS ?) FROM turns e JOIN runs r ON r.id=e.run_id WHERE e.settled=0",
        [actor],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let blocked = if budget::blocked(db, run)? {
        Some("budget_blocked")
    } else if exhausted(db, run)? {
        Some("start_budget_exhausted")
    } else if size > MAX_PROMPT_BYTES as i64 {
        Some("prompt_too_large")
    } else if active >= active_limit {
        Some("worker_capacity")
    } else if own >= MAX_SUBJECT_STARTS {
        Some("subject_capacity")
    } else {
        None
    };
    Ok(Some(Candidate {
        run,
        first,
        retry,
        blocked,
    }))
}

/// Logical time, not wall time. Each served Thread goes behind the other roots.
pub(super) fn served(tx: &Transaction<'_>, thread: Uuid) -> Result<()> {
    tx.execute(
        "UPDATE threads SET dispatch_ticket=(SELECT revision+1 FROM domain) WHERE id=?",
        [thread],
    )?;
    Ok(())
}
