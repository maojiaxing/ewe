//! A plan gate is not a tool permission. Only a settled predecessor may expose
//! a decision; a host event can arrive earlier without settling that Turn.
use super::*;
use Disposition::*;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WaitSignal {
    pub event_id: Uuid,
    pub deadline_ms: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DecisionAnswer {
    Confirm,
    Revise { prompt: String },
    Reject,
}

pub(super) fn answer(
    tx: &Transaction<'_>,
    thread: Uuid,
    run: Uuid,
    turn: Uuid,
    revision: i64,
    answer: &DecisionAnswer,
) -> Result<commands::Decision> {
    if let Some(conflict) = run_state::check_active(tx, thread, run, revision)? {
        return Ok(conflict);
    }
    if !tx.prepare("SELECT 1 FROM runs r JOIN turns e ON e.start_id=r.waiting_start_id
        WHERE r.id=?1 AND r.state='waiting' AND r.next_after_turn_id=?2 AND r.wait_question IS NOT NULL
        AND r.wait_event_id IS NULL AND e.turn_id=?2 AND e.settled=1")?.exists([run,turn])? {
        return Ok((run, Conflict, Some("decision_changed")));
    }
    match answer {
        DecisionAnswer::Reject => {
            commands::hold_queue(tx, thread, run)?;
            run_state::settle(tx, run, true, Some(RunState::Stopped))?;
            queue_changed(tx, thread)?;
        }
        DecisionAnswer::Revise { prompt } if prompt.trim().is_empty() => {
            return Ok((run, Rejected, Some("invalid_input")));
        }
        DecisionAnswer::Confirm | DecisionAnswer::Revise { .. } => {
            let replacement = match answer {
                DecisionAnswer::Revise { prompt } => Some(prompt),
                _ => None,
            };
            tx.execute(
                "UPDATE runs SET state='running',waiting_start_id=NULL,wait_question=NULL,
                next_prompt=coalesce(?,next_prompt) WHERE id=?",
                params![replacement, run],
            )?;
        }
    }
    Ok((run, Accepted, None))
}

impl TurnScheduler {
    /// A trusted host event is not a user command. Duplicates, expired signals and
    /// events from an obsolete step cannot open this or a subsequent gate.
    pub fn signal_wait(
        &mut self,
        domain: Uuid,
        thread: Uuid,
        run: Uuid,
        turn: Uuid,
        event: Uuid,
    ) -> Result<bool> {
        ensure!(domain == self.domain_id, "wrong domain");
        self.write(|tx| {
            let settled = tx.query_row("SELECT e.settled FROM runs r JOIN turns e ON e.turn_id=r.next_after_turn_id
                WHERE r.thread_id=? AND r.id=? AND r.next_after_turn_id=? AND r.wait_event_id=? AND r.wait_deadline_ms>?",
                params![thread,run,turn,event,unix_ms()?], |r|r.get::<_,bool>(0)).optional()?;
            let Some(settled) = settled else { return Ok(false) };
            // An early signal must not discharge a live Worker permission wait or a pause.
            tx.execute("UPDATE runs SET wait_question=NULL,wait_event_id=NULL,wait_deadline_ms=NULL,
                state=CASE WHEN ?1 AND state='waiting' THEN 'running' ELSE state END,
                waiting_start_id=CASE WHEN ?1 THEN NULL ELSE waiting_start_id END,
                control_revision=control_revision+NOT ?1 WHERE id=?2",params![settled,run])?;
            advance(tx)?;
            Ok(true)
        })
    }

    /// Timeouts escalate to a human decision, never automatic success.
    pub fn expire_waits(&mut self, now_ms: i64) -> Result<Option<i64>> {
        self.write(|tx| {
            if tx.execute("UPDATE runs SET wait_event_id=NULL,wait_deadline_ms=NULL,control_revision=control_revision+1
                WHERE wait_deadline_ms<=?", [now_ms])? != 0 {
                advance(tx)?;
            }
            Ok(tx.query_row("SELECT min(wait_deadline_ms) FROM runs WHERE wait_deadline_ms IS NOT NULL", [], |row| row.get(0))?)
        })
    }
}
