use super::*;
use Disposition::*;

fn lookup(db: &Connection, subject: &str, id: Uuid) -> Result<Option<(Vec<u8>, Receipt)>> {
    let row: Option<(Vec<u8>, String)> = db
        .query_row(
            "SELECT digest,receipt FROM commands WHERE subject=? AND id=?",
            params![subject, id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(digest, json)| Ok((digest, serde_json::from_str(&json)?)))
        .transpose()
}

impl TurnScheduler {
    pub fn receipt(
        &self,
        domain: Uuid,
        subject: &str,
        command_id: Uuid,
    ) -> Result<Option<Receipt>> {
        ensure!(
            domain == self.domain_id && !subject.is_empty(),
            "invalid command scope"
        );
        Ok(lookup(&self.db, subject, command_id)?.map(|(_, receipt)| receipt))
    }

    /// `subject` must come from the authenticated transport, not the command body.
    pub fn submit(
        &mut self,
        domain: Uuid,
        subject: &str,
        command_id: Uuid,
        command: &Command,
    ) -> Result<Receipt> {
        ensure!(
            domain == self.domain_id && !subject.trim().is_empty(),
            "invalid command scope"
        );
        ensure!(valid_id(command_id), "invalid command id");
        let digest = blake3::hash(&serde_json::to_vec(command)?);
        self.write(|tx| {
            if let Some((stored, mut receipt)) = lookup(tx, subject, command_id)? {
                if stored != digest.as_bytes() {
                    receipt.disposition = Conflict;
                    receipt.reason = Some("command_id_reused".into());
                    receipt.control_revision = None;
                    receipt.revision = revision(tx)?;
                }
                return Ok(receipt);
            }
            let (target_id, disposition, reason) =
                admission::admit(tx, subject, command_id, command)?;
            if disposition == Accepted {
                match command {
                    Command::CreateThread { .. }
                    | Command::AnswerPermission { .. }
                    | Command::PlanHandoff { .. }
                    | Command::PlanWait { .. }
                    | Command::AnswerDecision { .. }
                    | Command::Steer { .. }
                    | Command::Supplement { .. }
                    | Command::Pause { .. }
                    | Command::Resume { .. }
                    | Command::PlanNextTurn { .. } => (),
                    Command::Submit { thread_id, .. }
                    | Command::Continue { thread_id, .. }
                    | Command::Withdraw { thread_id, .. }
                    | Command::ConfirmQueued { thread_id, .. }
                    | Command::RetryOpen { thread_id, .. }
                    | Command::ResumeQueue { thread_id, .. }
                    | Command::ReviewAndStop { thread_id, .. }
                    | Command::Recheck { thread_id, .. }
                    | Command::Stop { thread_id, .. }
                    | Command::StopAndReplace { thread_id, .. } => queue_changed(tx, *thread_id)?,
                }
            }
            if disposition == Accepted
                && let Command::Stop { thread_id, .. }
                | Command::StopAndReplace { thread_id, .. }
                | Command::Withdraw { thread_id, .. } = command
            {
                maintenance::close_unused(tx, *thread_id)?;
            }
            // A negative receipt changes what a waiting submitter can confirm too.
            let resolved = tx.execute(
                "UPDATE threads SET queue_revision=queue_revision+1 WHERE id IN
                 (SELECT thread_id FROM runs WHERE state='queued' AND stop_subject=? AND after_stop=?)
                 AND id IS NOT ?",
                params![subject, command_id, match command {
                    Command::Stop {thread_id,..} if disposition == Accepted => Some(thread_id),
                    _ => None,
                }],
            )?;
            let receipt = Receipt {
                command_id,
                target_id,
                disposition,
                control_revision: match command {
                    Command::Pause { thread_id, .. }
                    | Command::Steer { thread_id, .. }
                    | Command::Supplement { thread_id, .. }
                    | Command::Resume { thread_id, .. }
                    | Command::PlanNextTurn { thread_id, .. }
                    | Command::PlanHandoff { thread_id, .. }
                    | Command::PlanWait { thread_id, .. }
                    | Command::AnswerDecision { thread_id, .. }
                    | Command::ReviewAndStop { thread_id, .. }
                    | Command::Stop { thread_id, .. } => tx
                        .query_row(
                            "SELECT control_revision FROM runs WHERE thread_id=? AND id=?",
                            [*thread_id, target_id],
                            |r| r.get(0),
                        )
                        .optional()?,
                    _ => None,
                },
                reason: reason.map(str::to_owned),
                revision: if disposition == Accepted || resolved != 0 {
                    advance(tx)?
                } else {
                    revision(tx)?
                },
            };
            let stopped_thread = match command {
                Command::Stop { thread_id, .. } if disposition == Accepted => Some(*thread_id),
                _ => None,
            };
            tx.execute(
                "INSERT INTO commands(subject,id,digest,receipt,stopped_thread) VALUES(?,?,?,?,?)",
                params![
                    subject,
                    command_id,
                    digest.as_bytes(),
                    serde_json::to_string(&receipt)?,
                    stopped_thread
                ],
            )?;
            if let Some(thread_id) = stopped_thread {
                // A submit from a second connection may have arrived before its Stop.
                tx.execute(
                    "UPDATE runs SET after_stop=NULL,stop_subject=NULL
                     WHERE thread_id=? AND stop_subject=? AND after_stop=? AND state='queued'",
                    params![thread_id, subject, command_id],
                )?;
            }
            Ok(receipt)
        })
    }
}

pub(super) type Decision = (Uuid, Disposition, Option<&'static str>);

pub(super) fn decide(
    tx: &Transaction<'_>,
    subject: &str,
    command_id: Uuid,
    command: &Command,
) -> Result<Decision> {
    if let Command::Withdraw {
        thread_id,
        expected_revision,
        ..
    }
    | Command::ConfirmQueued { thread_id, expected_revision, .. }
    | Command::RetryOpen { thread_id, expected_revision }
    | Command::ResumeQueue {
        thread_id,
        expected_revision,
    }
    | Command::Recheck {
        thread_id,
        expected_revision,
        ..
    } = command
    {
        let current = tx
            .query_row(
                "SELECT queue_revision FROM threads WHERE id=?",
                [thread_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        if current.is_none() {
            return Ok((*thread_id, Rejected, Some("unknown_thread")));
        }
        if current != Some(*expected_revision) {
            let target = match command {
                Command::Withdraw { run_id, .. } | Command::ConfirmQueued { run_id, .. } => *run_id,
                Command::Recheck { operation_id, .. } => *operation_id,
                _ => *thread_id,
            };
            return Ok((target, Conflict, Some("queue_changed")));
        }
    }
    match command {
        Command::CreateThread { spec } => {
            let id = new_id()?;
            let policy = &spec.policy;
            let mut names = std::collections::HashSet::new();
            if policy.max_run_tokens.is_some_and(|n| n <= 0)
                || policy
                    .max_run_ms
                    .is_some_and(|n| n <= 0 || n > i64::MAX / 2)
                || policy
                    .mcp_names
                    .iter()
                    .any(|s| s.trim().is_empty() || !names.insert(s))
                || !valid_id(spec.worker_store_id)
                || [
                    &spec.machine_id,
                    &spec.profile_id,
                    &spec.cwd,
                    &spec.context_fingerprint,
                ]
                .iter()
                .any(|s| s.trim().is_empty())
            {
                return Ok((id, Rejected, Some("invalid_target")));
            }
            tx.execute(
                "INSERT INTO threads(id,spec) VALUES(?,?)",
                params![id, serde_json::to_string(spec)?],
            )?;
            Ok((id, Accepted, None))
        }
        Command::Submit {
            thread_id,
            prompt,
            after_stop,
        } => {
            if !tx
                .prepare("SELECT 1 FROM threads WHERE id=?")?
                .exists([thread_id])?
            {
                return Ok((*thread_id, Rejected, Some("unknown_thread")));
            }
            if prompt.trim().is_empty() || after_stop.is_some_and(|id| !valid_id(id)) {
                return Ok((*thread_id, Rejected, Some("invalid_input")));
            }
            let waiting = match after_stop {
                Some(id)
                    if !tx
                        .prepare(
                            "SELECT 1 FROM commands WHERE subject=? AND id=? AND stopped_thread=?",
                        )?
                        .exists(params![subject, id, thread_id])? =>
                {
                    Some(*id)
                }
                _ => None,
            };
            enqueue(tx, *thread_id, subject, prompt, waiting, None)
        }
        Command::Continue {
            thread_id,
            continues_from,
            prompt,
        } => {
            if prompt.trim().is_empty() {
                return Ok((*continues_from, Rejected, Some("invalid_input")));
            }
            if !tx.prepare("SELECT 1 FROM runs WHERE thread_id=? AND id=? AND state IN ('succeeded','failed','stopped')")?
                .exists([thread_id,continues_from])? {
                return Ok((*continues_from, Conflict, Some("result_unavailable")));
            }
            enqueue(tx, *thread_id, subject, prompt, None, Some(*continues_from))
        }
        Command::Supplement {
            thread_id,
            run_id,
            expected_revision,
            prompt,
        }
        | Command::Steer {
            thread_id,
            run_id,
            expected_revision,
            prompt,
        } => {
            if prompt.trim().is_empty() {
                return Ok((*run_id, Rejected, Some("invalid_input")));
            }
            if let Some(decision) =
                run_state::check_active(tx, *thread_id, *run_id, *expected_revision)?
            {
                return Ok(decision);
            }
            if matches!(command, Command::Supplement { .. }) {
                tx.execute(
                    "INSERT INTO supplements(subject,command_id,run_id,prompt) VALUES(?,?,?,?)",
                    params![subject, command_id, run_id, prompt],
                )?;
                tx.execute(
                    "UPDATE runs SET control_revision=control_revision+1 WHERE id=?",
                    [run_id],
                )?;
            } else {
                // A replacement is tied to the accepted execution, never to a Session's current occupant.
                let active = tx.query_row(
                    "SELECT start_id,turn_id FROM turns WHERE run_id=? AND settled=0 AND cancel_id IS NULL
                     AND turn_id IS NOT NULL AND stop_reason IS NULL AND released=0",[run_id],
                    |row|Ok((row.get::<_,Uuid>(0)?,row.get::<_,Uuid>(1)?))).optional()?;
                let Some((start, turn)) = active else {
                    return Ok((*run_id, Conflict, Some("turn_changed")));
                };
                cancel_start(tx, *run_id, start, true)?;
                tx.execute("DELETE FROM checkpoints WHERE turn_id=? AND open_id IS NULL",[turn])?;
                // The revision trigger sees a changed plan ID or wait, but not a text-only replacement.
                tx.execute("UPDATE runs SET next_after_turn_id=?,next_prompt=?,state='running',waiting_start_id=NULL,
                    wait_question=NULL,wait_event_id=NULL,wait_deadline_ms=NULL,
                    control_revision=control_revision+(next_after_turn_id IS NOT NULL AND state='running') WHERE id=?",
                    params![turn,prompt,run_id])?;
            }
            Ok((*run_id, Accepted, None))
        }
        Command::Pause {
            thread_id,
            run_id,
            expected_revision,
        }
        | Command::Resume {
            thread_id,
            run_id,
            expected_revision,
        } => run_state::control(
            tx,
            *thread_id,
            *run_id,
            *expected_revision,
            matches!(command, Command::Pause { .. }),
        ),
        Command::Withdraw {
            thread_id, run_id, ..
        } => {
            // Never convert a lost race with claim into a Stop, nor release dependents.
            // A resource-exhausted wait is the only claimed state that may be
            // withdrawn without first inventing a Worker result.
            if !tx
                .prepare(
                    "SELECT 1 FROM runs r WHERE r.thread_id=? AND r.id=? AND (r.state IN ('queued','held') OR
                     (r.state='waiting' AND EXISTS (SELECT 1 FROM turns e WHERE e.run_id=r.id
                      AND e.settled=1 AND e.resource_rejection IS NOT NULL AND e.retry_ms IS NULL
                      AND e.start_id=r.waiting_start_id)))",
                )?
                .exists([thread_id, run_id])?
            {
                return Ok((*run_id, Conflict, Some("not_pending")));
            }
            run_state::settle(tx, *run_id, false, Some(RunState::Stopped))?;
            Ok((*run_id, Accepted, None))
        }
        Command::RetryOpen { thread_id, .. } => {
            // An unknown or mismatched Open may own a Session. Only a definitive
            // not_started receipt lets a new attempt replace the rejected operation.
            if tx.execute("UPDATE threads SET open_error=NULL WHERE id=? AND target IS NULL
                AND open_error='session_open_rejected'", [thread_id])? == 0 {
                return Ok((*thread_id, Conflict, Some("open_not_rejected")));
            }
            ensure!(tx.execute("UPDATE operations SET retired=1 WHERE thread_id=? AND kind='open' AND NOT retired",
                [thread_id])? == 1, "missing rejected Open");
            Ok((*thread_id, Accepted, None))
        }
        Command::ConfirmQueued { thread_id, run_id, .. } => {
            let reason = tx.query_row("SELECT b.reason FROM queue_blocks b JOIN runs r ON r.id=b.run_id
                WHERE r.thread_id=? AND r.id=? AND r.submitted_by=? AND NOT EXISTS
                (SELECT 1 FROM runs p WHERE p.id=r.predecessor AND p.state NOT IN ('failed','stopped','succeeded'))",
                params![thread_id,run_id,subject],
                |r| r.get::<_, String>(0)).optional()?;
            match reason.as_deref() {
                Some("stop_not_accepted") => {
                    // Rejoin behind the current batch, not ahead of a newer foreground Run.
                    let tail = predecessor(tx,*thread_id,None,None)?;
                    tx.execute("UPDATE runs SET seq=(SELECT max(seq)+1 FROM runs),predecessor=?,after_stop=NULL,stop_subject=NULL WHERE id=?",
                        params![tail,run_id])?;
                }
                Some("predecessor_unsuccessful") => {
                    tx.execute("UPDATE runs SET predecessor=NULL WHERE id=?",[run_id])?;
                }
                _ => return Ok((*run_id, Conflict, Some("dependency_changed"))),
            }
            Ok((*run_id, Accepted, None))
        }
        Command::ResumeQueue { thread_id, .. } => {
            let held = tx
                .prepare("SELECT id FROM runs WHERE thread_id=? AND state='held' ORDER BY seq")?
                .query_map([thread_id], |r| r.get::<_, Uuid>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if held.is_empty() {
                return Ok((*thread_id, AlreadyDone, None));
            }
            let mut tail = predecessor(tx, *thread_id, None, None)?;
            for id in held {
                // Removing a member does not satisfy its dependent's original prerequisite.
                tx.execute(
                    "UPDATE runs SET state='queued',seq=(SELECT max(seq)+1 FROM runs),
                    predecessor=CASE WHEN EXISTS(SELECT 1 FROM runs p WHERE p.id=runs.predecessor
                        AND p.state='stopped' AND p.stopping=0) THEN predecessor ELSE ? END
                    WHERE id=?",
                    params![tail, id],
                )?;
                tail = Some(id);
            }
            Ok((*thread_id, Accepted, None))
        }
        Command::Recheck {
            thread_id,
            operation_id,
            ..
        } => {
            let resumed = tx.execute(
                "DELETE FROM rechecks WHERE thread_id=? AND operation_id=? AND next_ms IS NULL",
                [thread_id, operation_id],
            )?;
            if resumed == 0 && tx.execute(
                "UPDATE turn_output SET next_ms=0,failures=0 WHERE start_id=? AND next_ms IS NULL
                 AND final_seq IS NOT cursor AND EXISTS(SELECT 1 FROM turns e JOIN runs r ON r.id=e.run_id
                 WHERE e.start_id=turn_output.start_id AND r.thread_id=?)",params![operation_id,thread_id])? == 0 {
                return Ok((*operation_id, Conflict, Some("not_blocked")));
            }
            Ok((*operation_id, Accepted, None))
        }
        Command::PlanHandoff { .. } => handoff::plan(tx,command),
        Command::AnswerDecision {
            thread_id,
            run_id,
            after_turn_id,
            expected_revision,
            answer,
        } => waits::answer(
            tx,
            *thread_id,
            *run_id,
            *after_turn_id,
            *expected_revision,
            answer,
        ),
        Command::PlanNextTurn {
            thread_id,
            run_id,
            after_turn_id,
            prompt,
        }
        | Command::PlanWait {
            thread_id,
            run_id,
            after_turn_id,
            prompt,
            ..
        } => {
            if prompt.trim().is_empty() || !valid_id(*after_turn_id) {
                return Ok((*run_id, Rejected, Some("invalid_input")));
            }
            let (question, signal) = match command {
                Command::PlanWait {
                    question, signal, ..
                } => {
                    let now = unix_ms()?;
                    if question.trim().is_empty()
                        || question.len() > MAX_PROMPT_BYTES
                        || signal.is_some_and(|s| !valid_id(s.event_id) || s.deadline_ms <= now)
                    {
                        return Ok((*run_id, Rejected, Some("invalid_wait")));
                    }
                    (Some(question), *signal)
                }
                _ => (None, None),
            };
            // The accepted Turn is the compare-and-set version for this one successor.
            let planned = tx.execute(
                "UPDATE runs SET next_after_turn_id=?1,next_prompt=?2,wait_question=?5,wait_event_id=?6,wait_deadline_ms=?7
                 WHERE thread_id=?3 AND id=?4 AND state IN ('running','waiting','pausing') AND stopping=0 AND next_prompt IS NULL
                 AND EXISTS (SELECT 1 FROM turns WHERE run_id=?4 AND turn_id=?1 AND settled=0
                             AND stop_reason IS NULL AND released=0 AND cancel_id IS NULL)",
                params![after_turn_id,prompt,thread_id,run_id,question,signal.map(|s|s.event_id),signal.map(|s|s.deadline_ms)],
            )?;
            if planned == 0 {
                return Ok((*run_id, Conflict, Some("turn_changed")));
            }
            Ok((*run_id, Accepted, None))
        }
        Command::AnswerPermission {
            thread_id,
            key,
            decision,
        } => permissions::answer(tx, *thread_id, subject, key, *decision),
        Command::ReviewAndStop {
            thread_id,
            run_id,
            start_id,
            expected_revision,
            finding,
            evidence,
        } => {
            if *finding == Effects::Unknown || evidence.trim().is_empty() || evidence.len() > 4096 {
                return Ok((*run_id, Rejected, Some("invalid_review")));
            }
            let stopping = tx.query_row("SELECT r.stopping FROM runs r JOIN turns e ON e.run_id=r.id
                WHERE r.thread_id=? AND r.id=? AND r.control_revision=? AND e.start_id=?
                AND e.settled=0 AND e.released AND e.stop_reason IS NOT NULL AND e.effects=json_quote('unknown')",
                params![thread_id,run_id,expected_revision,start_id], |r|r.get::<_,bool>(0)).optional()?;
            let Some(stopping) = stopping else {
                return Ok((*run_id, Conflict, Some("review_unavailable")));
            };
            let review = EffectReview {
                command_id,
                subject: subject.to_owned(),
                reviewed_at_ms: unix_ms()?,
                finding: *finding,
                evidence: evidence.clone(),
            };
            // Never ACK an execution the Worker itself still considers unknown.
            tx.execute(
                "UPDATE turns SET settled=1,resolution=?,effect_review=? WHERE start_id=?",
                params![
                    serde_json::to_string(finding)?,
                    serde_json::to_string(&review)?,
                    start_id
                ],
            )?;
            tx.execute("DELETE FROM rechecks WHERE operation_id=?", [start_id])?;
            if !stopping {
                hold_queue(tx, *thread_id, *run_id)?;
            }
            run_state::settle(tx, *run_id, true, Some(RunState::Stopped))?;
            Ok((*run_id, Accepted, None))
        }
        Command::Stop { thread_id, run_id }
        | Command::StopAndReplace {
            thread_id, run_id, ..
        } => {
            let replacement = match command {
                Command::StopAndReplace { prompt, .. } if prompt.trim().is_empty() => {
                    return Ok((*run_id, Rejected, Some("invalid_input")));
                }
                Command::StopAndReplace { prompt, .. } => Some(prompt),
                _ => None,
            };
            let row: Option<(String, bool, bool)> = tx
                .query_row(
                    "SELECT state,stopping,foreground FROM runs WHERE thread_id=? AND id=?",
                    [thread_id, run_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((state, stopping, active)) = row else {
                return Ok((*run_id, Rejected, Some("unknown_run")));
            };
            let unclaimed_head = state == "queued"
                && tx
                    .prepare(
                        "SELECT 1 FROM runs WHERE id=?1 AND after_stop IS NULL AND NOT EXISTS
                 (SELECT 1 FROM runs other WHERE other.thread_id=?2 AND
                   (other.foreground=1 OR
                    (other.state='queued' AND other.after_stop IS NULL AND other.seq<runs.seq)))",
                    )?
                    .exists([run_id, thread_id])?;
            if replacement.is_some() && (!(active || unclaimed_head) || stopping) {
                return Ok((*run_id, Conflict, Some("not_active")));
            }
            if matches!(state.as_str(), "succeeded" | "failed" | "stopped") {
                return Ok((*run_id, AlreadyDone, None));
            }
            if stopping {
                return Ok((*run_id, Accepted, None));
            }
            if active || unclaimed_head {
                hold_queue(tx, *thread_id, *run_id)?;
            }
            let start = tx
                .query_row(
                    "SELECT start_id FROM turns WHERE run_id=? AND settled=0",
                    [run_id],
                    |row| row.get::<_, Uuid>(0),
                )
                .optional()?;
            if let Some(start) = start {
                cancel_start(tx, *run_id, start, false)?;
            }
            // Between Turns there is no execution to cancel, just an unclaimed plan.
            run_state::settle(
                tx,
                *run_id,
                true,
                start.is_none().then_some(RunState::Stopped),
            )?;
            match replacement {
                Some(prompt) => enqueue(tx, *thread_id, subject, prompt, None, None),
                None => Ok((*run_id, Accepted, None)),
            }
        }
    }
}

pub(super) fn hold_queue(tx: &Transaction<'_>, thread: Uuid, run: Uuid) -> Result<()> {
    tx.execute("UPDATE runs SET state='held' WHERE thread_id=? AND state='queued' AND after_stop IS NULL AND id<>?", [thread,run])?;
    Ok(())
}

pub(super) fn cancel_start(
    tx: &Transaction<'_>,
    run: Uuid,
    start: Uuid,
    superseded: bool,
) -> Result<()> {
    permissions::revoke(tx, start)?;
    tx.execute("DELETE FROM rechecks WHERE operation_id=?", [start])?;
    // Stop supersedes a Steer plan but must not lose its in-flight cancellation receipt.
    if tx
        .prepare("SELECT 1 FROM turns WHERE start_id=? AND cancel_id IS NOT NULL")?
        .exists([start])?
    {
        return Ok(());
    }
    let cancel = new_id()?;
    tx.execute(
        "INSERT INTO operations(id,run_id,kind) VALUES(?,?,'cancel')",
        [cancel, run],
    )?;
    tx.execute(
        "UPDATE turns SET cancel_id=?,superseded=? WHERE start_id=?",
        params![cancel, superseded, start],
    )?;
    Ok(())
}

fn predecessor(
    tx: &Transaction<'_>,
    thread: Uuid,
    waiting: Option<Uuid>,
    subject: Option<&str>,
) -> Result<Option<Uuid>> {
    Ok(tx
        .query_row(
            "SELECT id FROM runs WHERE thread_id=? AND (state='queued' OR foreground=1)
        AND stopping=0 AND after_stop IS ? AND stop_subject IS ? ORDER BY seq DESC LIMIT 1",
            params![thread, waiting, subject],
            |r| r.get(0),
        )
        .optional()?)
}

fn enqueue(
    tx: &Transaction<'_>,
    thread: Uuid,
    subject: &str,
    prompt: &str,
    waiting: Option<Uuid>,
    continues_from: Option<Uuid>,
) -> Result<Decision> {
    let run_id = new_id()?;
    // Only the first item after a Stop is independent of the previous batch.
    let stop_subject = waiting.map(|_| subject);
    let previous = predecessor(tx, thread, waiting, stop_subject)?;
    // Age a newly ready root from submission, not from an idle Thread's creation.
    if previous.is_none() && waiting.is_none() {
        admission::served(tx, thread)?;
    }
    tx.execute(
        "INSERT INTO runs(id,thread_id,prompt,state,after_stop,stop_subject,predecessor,continues_from,submitted_by)
         VALUES(?,?,?,'queued',?,?,?,?,?)",
        params![run_id, thread, prompt, waiting, stop_subject, previous,continues_from,subject],
    )?;
    Ok((run_id, Accepted, None))
}
