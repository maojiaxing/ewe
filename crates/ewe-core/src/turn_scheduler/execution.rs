use super::*;

impl TurnScheduler {
    /// Only after an authenticated NotFound on a Start whose original window has closed.
    /// The cancellation, not absence from the store, is the fence against late delivery.
    pub fn fence_missing_start(
        &mut self,
        thread: Uuid,
        start: Uuid,
        closed: impl FnOnce(Delivery) -> bool,
    ) -> Result<()> {
        self.write(|tx| {
            let row = tx.query_row(
                "SELECT r.id,o.delivery FROM runs r JOIN turns e ON e.run_id=r.id JOIN operations o ON o.id=e.start_id
                 WHERE r.thread_id=? AND e.start_id=? AND NOT e.settled AND e.turn_id IS NULL AND e.cancel_id IS NULL",
                [thread, start], |r| Ok((r.get::<_, Uuid>(0)?, r.get::<_, String>(1)?)),
            ).optional()?;
            if let Some((run, delivery)) = row && closed(serde_json::from_str(&delivery)?) {
                commands::cancel_start(tx, run, start, false)?;
                advance(tx)?;
            }
            Ok(())
        })
    }

    /// Commit the exact delivery before returning it. A missing response can only
    /// lead to a lookup of that Start, not another claim of the same prompt.
    pub fn claim(
        &mut self,
        thread_id: Uuid,
        target: &Target,
        delivery: Delivery,
        allow_start: bool,
    ) -> Result<Option<Dispatch>> {
        self.check_delivery(delivery)?;
        let active_limit = self.active_limit;
        self.write(|tx| {
            let bound = tx.prepare("SELECT 1 FROM threads WHERE id=? AND target=? AND open_error IS NULL")?
                .exists(params![thread_id, serde_json::to_string(target)?])?;
            ensure!(bound, "execution target changed");
            if maintenance::closing(tx, thread_id)? {return Ok(None);}
            let delivery = serde_json::to_string(&delivery)?;
            let cancel = tx.query_row(
                "SELECT c.id,e.start_id,e.superseded,r.stopping FROM runs r JOIN turns e ON e.run_id=r.id
                 JOIN operations c ON c.id=e.cancel_id
                 WHERE r.thread_id=? AND e.settled=0 AND c.delivery IS NULL", [thread_id],
                |r| Ok((r.get::<_,Uuid>(0)?,r.get::<_,Uuid>(1)?,r.get::<_,bool>(2)?,r.get::<_,bool>(3)?))).optional()?;
            if let Some((operation_id, target_start_id, superseded, stopping)) = cancel {
                tx.execute("UPDATE operations SET delivery=? WHERE id=?", params![delivery,operation_id])?;
                return Ok(Some(Dispatch::Cancel {
                    operation_id, target_start_id,
                    superseded: superseded && !stopping,
                    timed_out: !superseded && !stopping,
                }));
            }
            // A successor keeps the foreground slot. It is not a new queue item.
            let Some(admission::Candidate {run: run_id, first, retry, blocked: None}) = admission::candidate(tx,thread_id,active_limit)? else { return Ok(None); };
            if !first && tx.prepare("SELECT 1 FROM pending_rotations WHERE run_id=?")?.exists([run_id])? {
                return Ok(None);
            }
            ensure!(allow_start, "Worker cannot admit this Start");
            let (mut prompt, attempt) = tx.query_row(
                "SELECT coalesce(e.prompt,r.next_prompt,r.prompt),coalesce(e.attempt+1,0)
                 FROM runs r LEFT JOIN turns e ON e.start_id=? WHERE r.id=?", params![retry,run_id],
                |r| Ok((r.get::<_,String>(0)?,r.get::<_,u32>(1)?)))?;
            let start_id = new_id()?;
            // A resource retry reuses the already assembled input, not newly arrived supplements.
            if !first && retry.is_none() {
                let mut inputs = tx.prepare("SELECT prompt FROM supplements WHERE run_id=? AND start_id IS NULL ORDER BY seq")?;
                for input in inputs.query_map([run_id],|row|row.get::<_,String>(0))? {
                    prompt.push_str("\n\n");
                    prompt.push_str(&input?);
                }
            }
            tx.execute("UPDATE runs SET state='running',foreground=1,waiting_start_id=NULL,next_after_turn_id=NULL,next_prompt=NULL WHERE id=?", [run_id])?;
            if first {
                let policy = &target.spec.policy;
                let now = unix_ms()?;
                let deadline = policy.max_run_ms.map(|ms| now.saturating_add(ms));
                tx.execute("UPDATE runs SET tokens_remaining=?,deadline_ms=? WHERE id=?",
                    params![policy.max_run_tokens,deadline,run_id])?;
                queue_changed(tx, thread_id)?;
            }
            tx.execute("INSERT INTO operations(id,run_id,kind,delivery) VALUES(?,?,'start',?)",
                params![start_id,run_id,delivery])?;
            tx.execute("INSERT INTO turns(run_id,start_id,prompt,attempt) VALUES(?,?,?,?)",params![run_id,start_id,prompt,attempt])?;
            if !first {
                tx.execute("UPDATE checkpoints SET resume_start=? WHERE run_id=? AND to_session=? AND resume_start IS ?",
                    params![start_id,run_id,target.session_id,retry])?;
                tx.execute("UPDATE supplements SET start_id=? WHERE run_id=? AND start_id IS ?",
                    params![start_id,run_id,retry])?;
            }
            admission::served(tx, thread_id)?;
            advance(tx)?;
            Ok(Some(Dispatch::Start { start_id, prompt }))
        })
    }

    /// Result and release are independent facts about exactly one Start. A late
    /// observation of its settled history must never advance the current Turn.
    pub fn observe(
        &mut self,
        domain: Uuid,
        target: &Target,
        start_id: Uuid,
        evidence: Evidence,
    ) -> Result<()> {
        ensure!(domain == self.domain_id, "wrong domain");
        self.write(|tx| {
            let mut stmt = tx.prepare(
                "SELECT e.settled,e.turn_id,e.stop_reason,e.released,e.effects,r.id,r.stopping,r.next_after_turn_id,t.id,e.superseded,e.cancel_id IS NOT NULL
                 FROM turns e JOIN runs r ON r.id=e.run_id JOIN threads t ON t.id=r.thread_id
                 WHERE e.start_id=? AND t.target=?")?;
            let mut rows = stmt.query(params![start_id,serde_json::to_string(target)?])?;
            let Some(row) = rows.next()? else { anyhow::bail!("unrecognized execution"); };
            if row.get::<_,bool>(0)? { return Ok(()); }
            let prior_turn: Option<Uuid> = row.get(1)?;
            let prior_reason: Option<String> = row.get(2)?;
            let prior_release: bool = row.get(3)?;
            let prior_effects: Option<String> = row.get(4)?;
            let run: Uuid = row.get(5)?;
            let stopping: bool = row.get(6)?;
            let next_after: Option<Uuid> = row.get(7)?;
            let thread: Uuid = row.get(8)?;
            let superseded: bool = row.get(9)?;
            let cancelling: bool = row.get(10)?;
            drop(rows);

            let (settled, concluding, completed) = match evidence {
                Evidence::ResourceRejected { reason, retry_after_ms } if !stopping && !cancelling => {
                    ensure!(prior_turn.is_none(),"cannot retry an accepted Turn");
                    let attempt:u32=tx.query_row("SELECT attempt FROM turns WHERE start_id=?",[start_id],|r|r.get(0))?;
                    let retry = if attempt < 3 && !admission::exhausted(tx, run)? {
                        let delay = i64::try_from(retry_after_ms.filter(|ms| *ms > 0).unwrap_or(500 << attempt))?;
                        Some(unix_ms()?.checked_add(delay).ok_or_else(|| anyhow::anyhow!("resource retry deadline overflow"))?)
                    } else {
                        None
                    };
                    tx.execute("UPDATE turns SET settled=1,resource_rejection=?,retry_ms=? WHERE start_id=?",
                        params![serde_json::to_string(&reason)?,retry,start_id])?;
                    run_state::permission_wait(tx,run,Some(start_id))?;
                    (true,false,false)
                }
                Evidence::NotStarted | Evidence::ResourceRejected{..} => {
                    ensure!(prior_turn.is_none(), "cannot retract an accepted Turn");
                    tx.execute("UPDATE turns SET settled=1 WHERE start_id=?", [start_id])?;
                    (true, true, false)
                }
                Evidence::Execution { turn_id, stop_reason, released, effects, last_seq, input_ack, usage } => {
                    ensure!(valid_id(turn_id) && prior_turn.is_none_or(|id| id == turn_id), "Turn mismatch");
                    if prior_turn.is_none() {
                        ensure!(!tx.prepare("SELECT 1 FROM turns WHERE turn_id=?")?.exists([turn_id])?, "Turn already bound");
                    }
                    let previous: Option<StopReason> = prior_reason.as_deref().map(serde_json::from_str).transpose()?;
                    ensure!(previous.is_none() || stop_reason.is_none() || previous == stop_reason, "conflicting Turn result");
                    // A pre-finish snapshot saying 'none' cannot settle an unknown tool effect.
                    let previous_effects: Option<Effects> = prior_effects.as_deref().map(serde_json::from_str).transpose()?;
                    let final_effects = match (previous_effects,stop_reason) {
                        (None | Some(Effects::Unknown),Some(_)) => Some(effects),
                        _ => previous_effects,
                    };
                    let reason = previous.or(stop_reason);
                    let released = prior_release || released;
                    let mut updated = output::observe(tx, start_id, stop_reason.map(|why| (why, last_seq)), input_ack)?;
                    if let (Some(_), Some(usage)) = (stop_reason, usage) {
                        updated |= budget::record_usage(tx, run, start_id, &usage)?;
                    }
                    if !updated && prior_turn.is_some() && previous == reason && prior_release == released && previous_effects == final_effects {
                        return Ok(());
                    }
                    let settled = reason.is_some() && released && matches!(final_effects, Some(Effects::None | Effects::Confirmed));
                    tx.execute(
                        "UPDATE turns SET turn_id=?,stop_reason=?,released=?,resolution=?,settled=? WHERE start_id=?",
                        params![turn_id, reason.map(|r| serde_json::to_string(&r)).transpose()?, released,
                            final_effects.map(|e| serde_json::to_string(&e)).transpose()?, settled, start_id],
                    )?;
                    // Reaching manual review need not change the Run state or its plan.
                    if !settled && released && reason.is_some() && (!prior_release || previous.is_none()) {
                        tx.execute("UPDATE runs SET control_revision=control_revision+1 WHERE id=?", [run])?;
                    }
                    let completed = reason == Some(StopReason::Completed);
                    let replaced = superseded && matches!(reason,Some(StopReason::Superseded | StopReason::Cancelled));
                    let continuing = (completed || replaced) && next_after == Some(turn_id) && !stopping;
                    if reason.is_some() || released {
                        permissions::revoke(tx, start_id)?;
                        if continuing || reason.is_none() {
                            run_state::permission_wait(tx,run,None)?;
                        }
                    }
                    (settled, stopping || (reason.is_some() && !continuing), completed)
                }
            };
            if concluding {
                let outcome = if stopping { RunState::Stopped } else if completed { RunState::Succeeded } else { RunState::Failed };
                run_state::settle(tx,run,stopping,settled.then_some(outcome))?;
            } else if settled {
                // A tool wait is over. The successor may still need a separate business decision.
                tx.execute("UPDATE runs SET waiting_start_id=?1,state=CASE WHEN state='pausing' THEN state ELSE 'waiting' END
                    WHERE id=?2 AND wait_question IS NOT NULL AND next_after_turn_id=(SELECT turn_id FROM turns WHERE start_id=?1)",
                    params![start_id,run])?;
                if matches!(evidence, Evidence::Execution { .. }) {
                    budget::check_tokens(tx,run,start_id)?;
                }
                run_state::pause_at_boundary(tx,run)?;
            }
            if settled {
                maintenance::ack(tx,start_id)?;
                tx.execute("DELETE FROM rechecks WHERE operation_id=?", [start_id])?;
                if concluding { queue_changed(tx, thread)?; }
            }
            advance(tx)?;
            Ok(())
        })
    }
}
