use super::*;
use Disposition::{Accepted, Conflict, Rejected};
use StopReason::Completed;

fn plan(thread_id: Uuid, run_id: Uuid, after_turn_id: Uuid, prompt: &str) -> Command {
    Command::PlanNextTurn {
        thread_id,
        run_id,
        after_turn_id,
        prompt: prompt.into(),
    }
}

fn planned() -> (Fixture, Uuid, Uuid, Uuid) {
    let mut f = Fixture::new();
    let run = f.enqueue("A1");
    let start = f.start("A1");
    let turn = id();
    f.observe(start, turn, None, false, false);
    assert_eq!(
        f.send(&plan(f.thread, run, turn, "A2")).disposition,
        Accepted
    );
    (f, run, start, turn)
}

#[test]
fn steer_is_versioned_and_keeps_the_run_until_known_release() -> Result<()> {
    let (mut f, run_id, start, turn) = planned();
    let thread_id = f.thread;
    f.enqueue("B");
    let before = f.store.snapshot(thread_id)?.runs[0].control_revision;
    let steer = Command::Steer {
        thread_id,
        run_id,
        expected_revision: before,
        prompt: "instead".into(),
    };
    let receipt = f.send(&steer);
    assert_eq!(receipt.disposition, Accepted);
    assert!(receipt.control_revision.unwrap() > before);
    assert_eq!(f.send(&steer).reason.as_deref(), Some("run_changed"));
    assert!(
        matches!(f.claim(),Some(Dispatch::Cancel{target_start_id,superseded:true,..}) if target_start_id==start)
    );
    f.observe(start, turn, Some(StopReason::Superseded), false, false);
    assert!(f.claim().is_none());
    f.observe(start, turn, Some(StopReason::Superseded), true, false);
    assert!(f.claim().is_none());
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    f.observe(start, turn, Some(StopReason::Superseded), true, true);
    let next = f.start("instead");
    let s = f.store.snapshot(thread_id)?;
    assert_eq!(s.runs[0].id, run_id);
    assert!(s.runs[0].turns[0].superseded);
    f.observe(next, id(), Some(Completed), true, true);
    f.start("B");
    Ok(())
}

#[test]
fn stop_wins_after_steer_without_another_cancel_or_late_permission() -> Result<()> {
    let (mut f, run_id, start, turn) = planned();
    let thread_id = f.thread;
    let expected_revision = f.store.snapshot(thread_id)?.runs[0].control_revision;
    let steer = Command::Steer {
        thread_id,
        run_id,
        expected_revision,
        prompt: "instead".into(),
    };
    assert_eq!(f.send(&steer).disposition, Accepted);
    let Some(Dispatch::Cancel { operation_id, .. }) = f.claim() else {
        panic!("missing Cancel")
    };
    f.store.sync_permissions(
        f.delivery(),
        start,
        turn,
        &[PermissionRequest {
            id: id(),
            revision: "1".into(),
            expires_at_ms: unix_ms()? + 60000,
            tool_summary: "read".into(),
        }],
    )?;
    assert!(f.store.snapshot(thread_id)?.permissions.is_empty());
    f.send(&Command::Stop { thread_id, run_id });
    assert_eq!(f.send(&steer).disposition, Conflict);
    assert!(f.claim().is_none());
    f.observe(start, turn, Some(Completed), true, true);
    let s = f.store.snapshot(thread_id)?;
    assert_eq!(s.runs[0].cancel_id, Some(operation_id));
    assert_eq!(s.runs[0].state, Stopped);
    assert_eq!(s.runs[0].stop_reason, Some(Completed));
    assert!(f.claim().is_none());
    Ok(())
}

#[test]
fn supplement_follows_one_step_across_busy_or_returns_at_terminal() -> Result<()> {
    let (mut f, run_id, start, turn) = planned();
    let thread_id = f.thread;
    let supplement = |expected_revision, prompt: &str| Command::Supplement {
        thread_id,
        run_id,
        expected_revision,
        prompt: prompt.into(),
    };
    let domain = f.store.domain_id();
    let rev = f.store.snapshot(thread_id)?.runs[0].control_revision;
    let cmd = supplement(rev, "detail");
    let command_id = id();
    let r = f.store.submit(domain, "alice", command_id, &cmd)?;
    assert_eq!(f.store.submit(domain, "alice", command_id, &cmd)?, r);
    assert_eq!(f.send(&cmd).disposition, Conflict);
    assert!(f.claim().is_none());
    f.observe(start, turn, Some(Completed), true, true);
    let attempt = f.start("A2\n\ndetail");
    f.store.observe(
        domain,
        &f.target,
        attempt,
        Evidence::ResourceRejected {
            reason: Resource::Capacity,
            retry_after_ms: None,
        },
    )?;
    let rev = f.store.snapshot(thread_id)?.runs[0].control_revision;
    assert_eq!(f.send(&supplement(rev, "return me")).disposition, Accepted);
    f.store
        .db
        .execute("UPDATE turns SET retry_ms=0 WHERE start_id=?", [attempt])?;
    let retry = f.start("A2\n\ndetail");
    let follow = Command::Continue {
        thread_id,
        continues_from: run_id,
        prompt: "follow".into(),
    };
    assert_eq!(f.send(&follow).disposition, Conflict);
    f.observe(retry, id(), Some(Completed), true, true);
    let linked = f.send(&follow).target_id;
    assert_ne!(linked, run_id);
    let s = f.store.snapshot(thread_id)?;
    let inputs = &s.runs[0].supplements;
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].command_id, command_id);
    assert_eq!(inputs[0].start_id, Some(retry));
    assert!(inputs[1].returned && inputs[1].start_id.is_none());
    assert_eq!(inputs[1].prompt, "return me");
    assert_eq!(s.runs[1].continues_from, Some(run_id));
    f.start("follow");
    Ok(())
}

#[test]
fn resource_rejection_retries_the_same_prompt_with_fresh_starts_and_exhausts_safely() -> Result<()>
{
    let mut f = Fixture::new();
    let run = f.enqueue("same prompt");
    let mut starts = Vec::new();
    for attempt in 0..4 {
        let start = f.start("same prompt");
        starts.push(start);
        let snapshot = f.store.snapshot(f.thread)?;
        assert_eq!(snapshot.runs[0].turns.last().unwrap().attempt, attempt);
        let before = unix_ms()?;
        f.store.observe(
            f.store.domain_id(),
            &f.target,
            start,
            Evidence::ResourceRejected {
                reason: Resource::Capacity,
                retry_after_ms: None,
            },
        )?;
        assert!(f.store.active_start(f.thread)?.is_none());
        if attempt < 3 {
            let due = f.store.pending_threads()?[0].retry_ms.unwrap();
            let delay = 500 << attempt;
            assert!((before + delay..=unix_ms()? + delay).contains(&due));
            f.store
                .db
                .execute("UPDATE turns SET retry_ms=0 WHERE start_id=?", [start])?;
        }
    }
    assert!(starts.windows(2).all(|pair| pair[0] != pair[1]));
    assert_eq!(f.store.snapshot(f.thread)?.runs[0].turns.len(), 4);
    assert_eq!(
        f.store.snapshot(f.thread)?.runs[0].waiting_for,
        Some(RunWait::Resource {
            start_id: starts[3],
            reason: Resource::Capacity,
            retry_ms: None,
        })
    );
    assert!(f.claim().is_none());
    assert!(f.store.pending_threads()?.is_empty());

    f.store.observe(
        f.store.domain_id(),
        &f.target,
        starts[0],
        Evidence::NotStarted,
    )?;
    assert!(f.claim().is_none());

    let revision = f.store.snapshot(f.thread)?.queue_revision;
    let withdrawn = f.send(&Command::Withdraw {
        thread_id: f.thread,
        run_id: run,
        expected_revision: revision,
    });
    assert_eq!(withdrawn.disposition, Disposition::Accepted);
    assert_eq!(f.states(), [Stopped]);
    Ok(())
}

#[test]
fn resource_wait_honors_pause_stop_and_restart_without_replaying_an_old_start() -> Result<()> {
    let mut f = Fixture::new();
    let run = f.enqueue("wait");
    let first = f.start("wait");
    f.store.observe(
        f.store.domain_id(),
        &f.target,
        first,
        Evidence::ResourceRejected {
            reason: Resource::SessionBusy,
            retry_after_ms: Some(60_000),
        },
    )?;
    assert!(f.claim().is_none());
    let waiting = f.store.snapshot(f.thread)?;
    let pause = f.send(&Command::Pause {
        thread_id: f.thread,
        run_id: run,
        expected_revision: waiting.runs[0].control_revision,
    });
    assert_eq!(pause.disposition, Disposition::Accepted);
    assert_eq!(f.states(), [Paused]);
    f.store
        .db
        .execute("UPDATE turns SET retry_ms=0 WHERE start_id=?", [first])?;
    assert!(f.store.pending_threads()?.is_empty());
    assert!(f.claim().is_none());
    let paused = f.store.snapshot(f.thread)?;
    assert_eq!(
        f.send(&Command::Resume {
            thread_id: f.thread,
            run_id: run,
            expected_revision: paused.runs[0].control_revision,
        })
        .disposition,
        Disposition::Accepted
    );
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    assert_eq!(f.store.pending_threads()?[0].retry_ms, Some(0));
    let second = f.start("wait");
    assert_ne!(first, second);
    assert_eq!(f.store.snapshot(f.thread)?.runs[0].turns[1].prompt, "wait");

    f.store.observe(
        f.store.domain_id(),
        &f.target,
        second,
        Evidence::ResourceRejected {
            reason: Resource::WorkspaceBusy,
            retry_after_ms: Some(60_000),
        },
    )?;
    f.send(&Command::Stop {
        thread_id: f.thread,
        run_id: run,
    });
    assert_eq!(f.states(), [Stopped]);
    assert!(f.claim().is_none());
    assert!(f.store.pending_threads()?.is_empty());
    Ok(())
}

#[test]
fn waiting_pause_only_allows_deny_and_resume_preserves_the_planned_turn() -> Result<()> {
    let mut f = Fixture::new();
    let run = f.enqueue("A1");
    let start = f.start("A1");
    let turn = id();
    f.observe(start, turn, None, false, false);
    let permission = PermissionRequest {
        id: id(),
        revision: "1".into(),
        expires_at_ms: unix_ms()? + 60_000,
        tool_summary: "Read".into(),
    };
    f.store
        .sync_permissions(f.delivery(), start, turn, std::slice::from_ref(&permission))?;
    let waiting = f.store.snapshot(f.thread)?;
    assert_eq!(waiting.runs[0].state, Waiting);
    assert_eq!(
        waiting.runs[0].waiting_for,
        Some(RunWait::ToolPermission { start_id: start })
    );

    assert_eq!(
        f.send(&plan(f.thread, run, turn, "A2")).disposition,
        Accepted
    );
    let before_pause = f.store.snapshot(f.thread)?.runs[0].control_revision;
    let pause = f.send(&Command::Pause {
        thread_id: f.thread,
        run_id: run,
        expected_revision: before_pause,
    });
    assert_eq!(pause.disposition, Accepted);
    let pausing = f.store.snapshot(f.thread)?.runs[0].control_revision;
    assert_eq!(pause.control_revision, Some(pausing));
    assert_eq!(f.states(), [Pausing]);
    assert_eq!(
        f.send(&Command::Resume {
            thread_id: f.thread,
            run_id: run,
            expected_revision: before_pause,
        })
        .reason
        .as_deref(),
        Some("run_changed")
    );

    let key = f.store.snapshot(f.thread)?.permissions[0].key.clone();
    assert_eq!(
        f.send(&Command::AnswerPermission {
            thread_id: f.thread,
            key: key.clone(),
            decision: PermissionDecision::Allow,
        })
        .disposition,
        Conflict
    );
    assert_eq!(
        f.send(&Command::AnswerPermission {
            thread_id: f.thread,
            key,
            decision: PermissionDecision::Deny,
        })
        .disposition,
        Accepted
    );
    let operation = f.store.awaiting_answer(start)?.unwrap();
    assert!(
        f.store
            .claim_permission(f.delivery(), operation, |_, _, _| true)?
            .is_some()
    );
    f.store.record_reply(
        f.store.domain_id(),
        operation,
        Some((permission.id, PermissionDecision::Deny)),
    )?;
    f.observe(start, turn, Some(Completed), true, true);
    let paused = f.store.snapshot(f.thread)?;
    assert_eq!(paused.runs[0].state, Paused);
    assert_eq!(paused.runs[0].waiting_for, None);
    assert!(paused.runs[0].turns[0].settled);
    assert!(paused.runs[0].turns[0].cancel_id.is_none());

    let resume = f.send(&Command::Resume {
        thread_id: f.thread,
        run_id: run,
        expected_revision: paused.runs[0].control_revision,
    });
    assert_eq!(resume.disposition, Accepted);
    let running = f.store.snapshot(f.thread)?;
    assert_eq!(running.runs[0].state, Running);
    assert_eq!(
        resume.control_revision,
        Some(running.runs[0].control_revision)
    );
    let second = f.start("A2");
    assert_ne!(second, start);
    f.observe(second, id(), Some(Completed), true, true);
    assert_eq!(f.states(), [Succeeded]);
    Ok(())
}

#[test]
fn pause_between_turns_does_not_create_cancel_and_terminal_resume_conflicts() -> Result<()> {
    let (mut f, run, start, turn) = planned();
    f.observe(start, turn, Some(Completed), true, true);
    let gap = f.store.snapshot(f.thread)?;
    assert_eq!(gap.runs[0].state, Running);
    assert!(gap.runs[0].turns[0].settled);
    assert_eq!(gap.runs[0].next_prompt.as_deref(), Some("A2"));

    let pause = f.send(&Command::Pause {
        thread_id: f.thread,
        run_id: run,
        expected_revision: gap.runs[0].control_revision,
    });
    assert_eq!(pause.disposition, Accepted);
    let paused = f.store.snapshot(f.thread)?;
    assert_eq!(paused.runs[0].state, Paused);
    assert!(paused.runs[0].turns[0].cancel_id.is_none());
    assert!(f.claim().is_none());

    f.send(&Command::Resume {
        thread_id: f.thread,
        run_id: run,
        expected_revision: paused.runs[0].control_revision,
    });
    let second = f.start("A2");
    f.observe(second, id(), Some(Completed), true, true);
    let terminal = f.store.snapshot(f.thread)?;
    assert_eq!(terminal.runs[0].state, Succeeded);
    let resume = f.send(&Command::Resume {
        thread_id: f.thread,
        run_id: run,
        expected_revision: terminal.runs[0].control_revision,
    });
    assert_eq!(resume.disposition, Conflict);
    assert_eq!(resume.reason.as_deref(), Some("invalid_run_state"));
    Ok(())
}

#[test]
fn a_run_keeps_the_foreground_until_its_last_turn_settles() -> Result<()> {
    let mut f = Fixture::new();
    let thread = f.thread;
    let domain = f.store.domain_id();
    let run = f.enqueue("A1");
    let other = f.enqueue("B");
    let start = f.start("A1");
    let turn = id();
    let cmd = plan(thread, run, turn, "A2");
    assert_eq!(f.send(&cmd).disposition, Conflict);
    f.observe(start, turn, None, false, false);
    assert_eq!(
        f.send(&plan(thread, other, turn, "A2")).disposition,
        Conflict
    );
    assert_eq!(f.send(&plan(thread, run, turn, " ")).disposition, Rejected);
    let queue = f.store.snapshot(thread)?.queue_revision;
    let accepted = f.send(&cmd);
    assert_eq!(accepted.disposition, Accepted);
    assert_eq!(
        f.send(&plan(thread, run, turn, "racing plan")).disposition,
        Conflict
    );
    assert!(f.store.reserve_recheck(thread, start, 1)?);
    f.observe(start, turn, Some(Completed), false, true);
    assert_eq!(f.states(), [Running, Queued]);
    assert!(f.claim().is_none());
    let snapshot = f.store.snapshot(thread)?;
    assert!(!snapshot.runs[0].turns[0].settled);
    assert_eq!(snapshot.runs[0].next_after_turn_id, Some(turn));
    f.observe(start, turn, None, true, false);
    assert!(f.store.recheck(thread)?.is_none());
    assert!(f.store.active_start(thread)?.is_none());
    assert!(!f.store.pending_threads()?[0].recovering);
    assert!(
        f.store
            .claim(thread, &f.target, f.delivery(), false)
            .is_err()
    );
    let second = f.start("A2");
    assert_ne!(second, start);
    assert!(
        f.store
            .observe(
                domain,
                &f.target,
                second,
                Evidence::Execution {
                    turn_id: turn,
                    last_seq: 0,
                    input_ack: None,
                    usage: None,
                    stop_reason: None,
                    released: false,
                    effects: Effects::Unknown,
                }
            )
            .is_err()
    );
    let turn2 = id();
    f.observe(second, turn2, None, false, false);
    assert_eq!(
        f.store.submit(domain, "alice", accepted.command_id, &cmd)?,
        accepted
    );
    assert_eq!(f.send(&cmd).disposition, Conflict);
    assert_eq!(
        f.send(&plan(thread, run, turn2, "A3")).disposition,
        Accepted
    );
    assert_eq!(f.store.snapshot(thread)?.queue_revision, queue);
    f.observe(second, turn2, Some(Completed), true, false);
    assert!(f.claim().is_none());
    f.observe(second, turn2, None, true, true);
    assert!(f.claim().is_none());
    f.store.observe(
        domain,
        &f.target,
        second,
        Evidence::Execution {
            turn_id: turn2,
            last_seq: 0,
            input_ack: None,
            usage: None,
            stop_reason: Some(Completed),
            released: true,
            effects: Effects::Confirmed,
        },
    )?;
    let third = f.start("A3");
    assert!(f.store.reserve_recheck(thread, third, 1000)?);
    let revision = f.store.revision()?;
    f.observe(start, turn, Some(Completed), true, true);
    assert_eq!(f.store.revision()?, revision);
    assert_eq!(f.store.recheck(thread)?.unwrap().operation_id, third);
    assert!(f.store.reserve_recheck(thread, second, 2000).is_err());
    assert!(f.claim().is_none());
    f.observe(third, id(), Some(Completed), true, true);
    let snapshot = f.store.snapshot(thread)?;
    let a = &snapshot.runs[0];
    assert_eq!(a.id, run);
    assert_eq!(a.prompt, "A1");
    assert_eq!(a.state, Succeeded);
    assert!(a.next_prompt.is_none());
    assert_eq!(
        a.turns
            .iter()
            .map(|t| t.prompt.as_str())
            .collect::<Vec<_>>(),
        ["A1", "A2", "A3"]
    );
    assert!(
        a.turns
            .iter()
            .all(|t| t.released && t.settled && t.stop_reason == Some(Completed))
    );
    assert_eq!(a.turns[0].effects, Some(Effects::None));
    assert_eq!(a.turns[1].effects, Some(Effects::Confirmed));
    assert_eq!(snapshot.runs[1].predecessor, Some(run));
    f.start("B");
    Ok(())
}

fn review(thread_id: Uuid, run_id: Uuid, start_id: Uuid, expected_revision: i64) -> Command {
    Command::ReviewAndStop {
        thread_id,
        run_id,
        start_id,
        expected_revision,
        finding: Effects::Confirmed,
        evidence: "verified the workspace change".into(),
    }
}

#[test]
fn review_requires_newly_released_unknown_and_never_resumes_the_plan() -> Result<()> {
    let (mut f, run, start, turn) = planned();
    let thread = f.thread;
    let domain = f.store.domain_id();
    f.enqueue("depends on A");
    f.observe(start, turn, Some(Completed), false, false);
    let stale = review(
        thread,
        run,
        start,
        f.store.snapshot(thread)?.runs[0].control_revision,
    );
    assert_eq!(f.send(&stale).disposition, Conflict);
    f.observe(start, turn, Some(Completed), true, false);
    assert_eq!(f.send(&stale).disposition, Conflict);
    let s = f.store.snapshot(thread)?;
    assert_eq!(s.blocked_reason.as_deref(), Some("effects_unknown"));
    assert_eq!(s.runs[1].predecessor, Some(run));
    assert!(f.claim().is_none());
    let rev = s.runs[0].control_revision;
    let cmd = review(thread, run, start, rev);
    let op = id();
    assert!(f.store.submit(domain, " ", op, &cmd).is_err());
    let mut invalid = review(thread, run, start, rev);
    if let Command::ReviewAndStop { evidence, .. } = &mut invalid {
        evidence.clear();
    }
    assert_eq!(f.send(&invalid).disposition, Rejected);
    f.observe(start, turn, Some(Completed), true, false);
    let receipt = f.store.submit(domain, "alice", op, &cmd)?;
    assert_eq!(receipt.disposition, Accepted);
    assert_eq!(f.send(&cmd).disposition, Conflict);
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    assert_eq!(f.store.submit(domain, "alice", op, &cmd)?, receipt);
    f.observe(start, turn, Some(Completed), true, true);
    let s = f.store.snapshot(thread)?;
    assert_eq!(f.states(), [Stopped, Held]);
    assert!(s.blocked_reason.is_none() && s.runs[0].next_prompt.is_none());
    assert_eq!(s.runs[0].effects, Some(Effects::Unknown));
    let t = &s.runs[0].turns[0];
    assert!(t.settled && t.released);
    assert_eq!(t.effects, Some(Effects::Unknown));
    assert_eq!(t.stop_reason, Some(Completed));
    let finding = t.effect_review.as_ref().unwrap();
    assert_eq!(finding.command_id, op);
    assert_eq!(finding.subject, "alice");
    assert_eq!(finding.finding, Effects::Confirmed);
    assert_eq!(finding.evidence, "verified the workspace change");
    assert!(
        !f.store
            .db
            .prepare("SELECT 1 FROM operations WHERE kind='ack' AND target_id=?")?
            .exists([start])?
    );
    assert!(f.claim().is_none());
    Ok(())
}

#[test]
fn review_cannot_override_known_effects_or_hold_the_post_stop_batch() -> Result<()> {
    let (mut f, run, start, turn) = planned();
    let thread = f.thread;
    f.enqueue("old");
    let stop = f.send(&Command::Stop {
        thread_id: thread,
        run_id: run,
    });
    f.send(&Command::Submit {
        thread_id: thread,
        prompt: "new".into(),
        after_stop: Some(stop.command_id),
    });
    f.observe(start, turn, Some(StopReason::Cancelled), true, false);
    let rev = f.store.snapshot(thread)?.runs[0].control_revision;
    assert_eq!(
        f.send(&review(thread, run, start, rev)).disposition,
        Accepted
    );
    assert_eq!(f.states(), [Stopped, Held, Queued]);
    let new = f.start("new");
    f.observe(new, id(), Some(Completed), true, true);
    let s = f.store.snapshot(thread)?;
    let b = &s.runs[2];
    assert_eq!(
        f.send(&review(thread, b.id, new, b.control_revision))
            .disposition,
        Conflict
    );
    assert_eq!(f.states(), [Stopped, Held, Succeeded]);
    Ok(())
}

#[test]
fn manual_review_never_unlocks_an_emergency_ack() -> Result<()> {
    let (mut f, run, start, turn) = planned();
    let scope = WatchScope {
        domain_id: f.store.domain_id(),
        worker_store_id: f.target.spec.worker_store_id,
        owner: "local".into(),
    };
    f.store.begin_runtime(&scope)?;
    let cancel = id();
    let inventory = WorkerInventory {
        emergency_cancels: vec![EmergencyCancel {
            operation_id: cancel,
            target_start_id: start,
            disposition: CancelDisposition::Requested,
        }],
        ..Default::default()
    };
    f.store.record_worker_inventory(&scope, 1, &inventory)?;
    f.observe(start, turn, Some(StopReason::Cancelled), true, false);
    let rev = f.store.snapshot(f.thread)?.runs[0].control_revision;
    assert_eq!(
        f.send(&review(f.thread, run, start, rev)).disposition,
        Accepted
    );
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    f.store.begin_runtime(&scope)?;
    f.store.record_worker_inventory(&scope, 2, &inventory)?;
    let ack: Uuid = f.store.db.query_row(
        "SELECT id FROM operations WHERE kind='ack' AND target_id=?",
        [cancel],
        |r| r.get(0),
    )?;
    assert!(
        !f.store
            .pending_maintenance()?
            .iter()
            .any(|m| m.operation_id == ack)
    );
    assert!(!f.store.claim_maintenance(ack, f.delivery())?);
    assert_eq!(f.states(), [Stopped]);
    Ok(())
}

#[test]
fn emergency_cancel_ack_waits_for_settlement_and_output_across_restart() -> Result<()> {
    let (mut f, _, start, turn) = planned();
    let scope = WatchScope {
        domain_id: f.store.domain_id(),
        worker_store_id: f.target.spec.worker_store_id,
        owner: "local".into(),
    };
    f.store.begin_runtime(&scope)?;
    let cancel = id();
    let inventory = WorkerInventory {
        operations: vec![start],
        emergency_starts: vec![start],
        emergency_cancels: vec![EmergencyCancel {
            operation_id: cancel,
            target_start_id: start,
            disposition: CancelDisposition::Requested,
        }],
    };
    f.store.record_worker_inventory(&scope, 3, &inventory)?;
    assert_eq!(f.states(), [Settling]);
    let revision = f.store.revision()?;
    f.store.record_worker_inventory(&scope, 3, &inventory)?;
    assert_eq!(f.store.revision()?, revision);
    let ack: Uuid = f.store.db.query_row(
        "SELECT id FROM operations WHERE kind='ack' AND target_id=?",
        [cancel],
        |r| r.get(0),
    )?;
    let blocked = |f: &mut Fixture| -> Result<()> {
        assert!(
            !f.store
                .pending_maintenance()?
                .iter()
                .any(|m| m.operation_id == ack)
        );
        assert!(!f.store.claim_maintenance(ack, f.delivery())?);
        Ok(())
    };
    blocked(&mut f)?;
    for effects in [Effects::Unknown, Effects::Confirmed] {
        f.store.observe(
            scope.domain_id,
            &f.target,
            start,
            Evidence::Execution {
                turn_id: turn,
                stop_reason: Some(StopReason::Cancelled),
                released: true,
                effects,
                last_seq: 1,
                input_ack: None,
                usage: None,
            },
        )?;
        blocked(&mut f)?;
    }
    assert_eq!(f.states(), [Stopped]);
    assert!(f.store.append_output(start, 0, 1, "last", false)?);
    assert!(f.store.claim_maintenance(ack, f.delivery())?);
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    f.store.begin_runtime(&scope)?;
    f.store.record_worker_inventory(&scope, 4, &inventory)?;
    let pending = f
        .store
        .pending_maintenance()?
        .into_iter()
        .filter(|job| matches!(job.kind, MaintenanceKind::Ack(target) if target == cancel))
        .map(|job| (job.operation_id, job.query))
        .collect::<Vec<_>>();
    assert_eq!(pending, [(ack, true)]);
    assert!(!f.store.claim_maintenance(ack, f.delivery())?);
    f.store
        .record_maintenance(scope.domain_id, ack, MaintenanceResult::Acknowledged)?;
    f.enqueue("B");
    let b = f.start("B");
    f.store.record_worker_inventory(&scope, 5, &inventory)?;
    assert_eq!(f.states(), [Stopped, Running]);
    assert_eq!(f.store.active_start(f.thread)?, Some(b));
    blocked(&mut f)?;
    Ok(())
}

#[test]
fn conflicting_inventory_rolls_back_emergency_import_and_cursor() -> Result<()> {
    let (mut f, _, start, _) = planned();
    let scope = WatchScope {
        domain_id: f.store.domain_id(),
        worker_store_id: f.target.spec.worker_store_id,
        owner: "local".into(),
    };
    f.store.begin_runtime(&scope)?;
    f.store.record_watch(&scope, 7, &[])?;
    let open: Uuid =
        f.store
            .db
            .query_row("SELECT id FROM operations WHERE kind='open'", [], |r| {
                r.get(0)
            })?;
    let cancel = EmergencyCancel {
        operation_id: id(),
        target_start_id: start,
        disposition: CancelDisposition::Requested,
    };
    let mut inventory = WorkerInventory {
        operations: vec![open, start, id()],
        emergency_cancels: vec![cancel],
        ..Default::default()
    };
    assert!(
        f.store
            .record_worker_inventory(&scope, 8, &inventory)
            .is_err()
    );
    inventory.operations.pop();
    for conflicting in [
        EmergencyCancel {
            operation_id: open,
            ..cancel
        },
        EmergencyCancel {
            target_start_id: id(),
            ..cancel
        },
        EmergencyCancel {
            disposition: CancelDisposition::Prevented,
            ..cancel
        },
    ] {
        inventory.emergency_cancels.push(conflicting);
        assert!(
            f.store
                .record_worker_inventory(&scope, 8, &inventory)
                .is_err()
        );
        inventory.emergency_cancels.pop();
    }
    assert_eq!(f.store.watch_cursor(&scope)?, Some(7));
    assert_eq!(f.states(), [Running]);
    assert!(
        !f.store
            .db
            .prepare("SELECT 1 FROM operations WHERE id=?1 OR target_id=?1")?
            .exists([cancel.operation_id])?
    );
    f.store.record_worker_inventory(&scope, 8, &inventory)?;
    assert_eq!(f.store.watch_cursor(&scope)?, Some(8));
    assert_eq!(f.states(), [Settling]);
    Ok(())
}

#[test]
fn emergency_inventory_is_bound_to_the_owner_worker_and_current_plan() -> Result<()> {
    let (mut f, run, start, turn) = planned();
    let scope = WatchScope {
        domain_id: f.store.domain_id(),
        worker_store_id: f.target.spec.worker_store_id,
        owner: "local".into(),
    };
    f.store.begin_runtime(&scope)?;
    f.enqueue("old");
    f.observe(start, turn, Some(Completed), true, true);
    for other in [
        WatchScope {
            owner: "other".into(),
            ..scope
        },
        WatchScope {
            worker_store_id: id(),
            owner: scope.owner.clone(),
            ..scope
        },
    ] {
        assert!(f.store.begin_runtime(&other).is_err());
        assert!(f.store.record_inventory(&other, 2, &[], &[start]).is_err());
        assert_eq!(f.store.watch_cursor(&other)?, None);
    }
    let next = f.start("A2");
    f.store.record_inventory(&scope, 3, &[], &[start])?;
    assert_eq!(f.states(), [Running, Queued]);
    let second = id();
    f.observe(next, second, None, false, false);
    assert_eq!(
        f.send(&plan(f.thread, run, second, "A3")).disposition,
        Accepted
    );
    f.observe(next, second, Some(Completed), true, true);
    f.store.record_inventory(&scope, 4, &[], &[next, next])?;
    assert_eq!(f.states(), [Stopped, Held]);
    assert_eq!(
        f.store.snapshot(f.thread)?.runs[0].stop_reason,
        Some(Completed)
    );
    assert!(f.claim().is_none());
    Ok(())
}

#[test]
fn stop_in_the_gap_discards_the_plan_without_cancelling_history() -> Result<()> {
    let (mut f, run, start, turn) = planned();
    f.enqueue("old");
    f.observe(start, turn, Some(Completed), true, true);
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    assert_eq!(
        f.store.snapshot(f.thread)?.runs[0].next_prompt.as_deref(),
        Some("A2")
    );
    assert!(!f.store.pending_threads()?[0].recovering);
    let stop = Command::StopAndReplace {
        thread_id: f.thread,
        run_id: run,
        prompt: "B".into(),
    };
    assert_eq!(f.send(&stop).disposition, Accepted);
    assert_eq!(f.states(), [Stopped, Held, Queued]);
    let snapshot = f.store.snapshot(f.thread)?;
    assert!(snapshot.runs[0].next_prompt.is_none());
    assert!(snapshot.runs[0].turns[0].cancel_id.is_none());
    assert_eq!(
        f.send(&plan(f.thread, run, turn, "late")).disposition,
        Conflict
    );
    f.start("B");
    Ok(())
}

#[test]
fn restart_recovers_only_the_current_turn_and_stop_targets_its_start() -> Result<()> {
    let (mut f, run, start, turn) = planned();
    let thread = f.thread;
    let permission = PermissionRequest {
        id: id(),
        revision: "1".into(),
        expires_at_ms: unix_ms()? + 60_000,
        tool_summary: "Read".into(),
    };
    let pending = std::slice::from_ref(&permission);
    f.store
        .sync_permissions(f.delivery(), start, turn, pending)?;
    f.observe(start, turn, Some(Completed), true, true);
    let second = f.start("A2");
    assert!(f.store.reserve_recheck(thread, second, 1)?);
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    assert!(f.store.pending_threads()?[0].recovering);
    assert_eq!(f.store.active_start(thread)?, Some(second));
    assert_eq!(f.store.recheck(thread)?.unwrap().operation_id, second);
    assert!(f.claim().is_none());
    let turn2 = id();
    f.observe(second, turn2, None, false, false);
    assert_eq!(
        f.send(&plan(thread, run, turn2, "A3")).disposition,
        Accepted
    );
    f.send(&Command::Stop {
        thread_id: thread,
        run_id: run,
    });
    assert!(
        matches!(f.claim(),Some(Dispatch::Cancel{target_start_id,..}) if target_start_id==second)
    );
    f.observe(start, turn, Some(Completed), true, true);
    assert_eq!(f.states(), [Settling]);
    f.observe(second, turn2, Some(StopReason::Cancelled), true, true);
    assert_eq!(f.states(), [Stopped]);
    assert!(f.store.pending_threads()?.is_empty());
    let snapshot = f.store.snapshot(thread)?;
    let turns = &snapshot.runs[0].turns;
    assert!(turns[0].cancel_id.is_none() && turns[1].cancel_id.is_some());
    assert_eq!(snapshot.permissions[0].key.turn_id, turn);
    assert_eq!(snapshot.permissions[0].state, PermissionState::Revoked);
    Ok(())
}

#[test]
fn late_inspection_and_reply_only_touch_the_originating_turn() -> Result<()> {
    let (mut f, _, start, turn) = planned();
    let thread = f.thread;
    let items = [PermissionRequest {
        id: id(),
        revision: "1".into(),
        expires_at_ms: unix_ms()? + 60_000,
        tool_summary: "Read".into(),
    }];
    f.store
        .sync_permissions(f.delivery(), start, turn, &items)?;
    let key = f.store.snapshot(thread)?.permissions.remove(0).key;
    let answer = Command::AnswerPermission {
        thread_id: thread,
        key,
        decision: PermissionDecision::Deny,
    };
    assert_eq!(f.send(&answer).disposition, Accepted);
    let op = f.store.awaiting_answer(start)?.unwrap();
    assert!(
        f.store
            .claim_permission(f.delivery(), op, |_, _, _| true)?
            .is_some()
    );
    f.observe(start, turn, Some(Completed), true, true);
    let second = f.start("A2");
    let turn2 = id();
    f.observe(second, turn2, None, false, false);
    let current = [PermissionRequest {
        id: id(),
        revision: "1".into(),
        expires_at_ms: unix_ms()? + 60_000,
        tool_summary: "Inspect".into(),
    }];
    f.store
        .sync_permissions(f.delivery(), second, turn2, &current)?;
    f.store
        .sync_permissions(f.delivery(), start, turn, &current)?;
    f.store.record_reply(
        f.store.domain_id(),
        op,
        Some((items[0].id, PermissionDecision::Deny)),
    )?;
    let snapshot = f.store.snapshot(thread)?;
    assert_eq!(snapshot.permissions.len(), 2);
    assert_eq!(snapshot.permissions[0].key.turn_id, turn);
    assert_eq!(snapshot.permissions[0].state, PermissionState::Denied);
    assert_eq!(snapshot.permissions[1].key.turn_id, turn2);
    assert_eq!(snapshot.permissions[1].state, PermissionState::Pending);
    assert_eq!(f.store.active_start(thread)?, Some(second));
    Ok(())
}

#[test]
fn v4_upgrade_keeps_terminal_history_pending_cancel_and_permission_probe() -> Result<()> {
    let f = Fixture::new();
    assert!(
        serde_json::to_value(&f.target.spec)?
            .get("policy")
            .is_none()
    );
    let path = f.dir.path().join("v4.db");
    let db = Connection::open(&path)?;
    db.execute_batch(include_str!("../schema.sql"))?;
    db.execute_batch(include_str!("../recovery.sql"))?;
    db.execute_batch(include_str!("../permissions.sql"))?;
    let domain = f.store.domain_id();
    db.execute("INSERT INTO domain(singleton,id) VALUES(1,?)", [domain])?;
    db.execute(
        "INSERT INTO threads(id,spec,session_id,target) VALUES(?,?,?,?)",
        params![
            f.thread,
            serde_json::to_string(&f.target.spec)?,
            f.target.session_id,
            serde_json::to_string(&f.target)?
        ],
    )?;
    let (a, b, first, second, turn1, turn2) = (id(), id(), id(), id(), id(), id());
    let (op, cancel, permission) = (id(), id(), id());
    db.execute(
        "INSERT INTO runs(id,thread_id,prompt,state,turn_id,stop_reason,released,effects)
        VALUES(?,?,'A','succeeded',?,json_quote('completed'),1,json_quote('confirmed'))",
        [a, f.thread, turn1],
    )?;
    db.execute("INSERT INTO runs(id,thread_id,prompt,state,turn_id,stopping) VALUES(?,?,'B','settling',?,1)",[b,f.thread,turn2])?;
    for (run, operation, kind) in [
        (a, first, "start"),
        (b, second, "start"),
        (a, op, "permission"),
    ] {
        db.execute(
            "INSERT INTO operations(id,run_id,kind,delivery) VALUES(?,?,?,?)",
            params![operation, run, kind, serde_json::to_string(&f.delivery())?],
        )?;
    }
    db.execute("INSERT INTO permissions(start_id,permission_id,revision,expires_at_ms,tool_summary,state,decision,operation_id)
        VALUES(?,?,'1',1,'read','unconfirmed','deny',?)",[first,permission,op])?;
    db.execute("INSERT INTO rechecks VALUES(?,?,2,500,900)", [f.thread, op])?;
    db.execute(
        "INSERT INTO operations(id,run_id,kind) VALUES(?,?,'cancel')",
        [cancel, b],
    )?;
    drop(db);
    let mut store = TurnScheduler::open(&path)?;
    let snapshot = store.snapshot(f.thread)?;
    assert_eq!(
        store
            .db
            .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
        14
    );
    assert!(snapshot.runs[0].deadline_ms.is_none() && snapshot.runs[0].tokens_remaining.is_none());
    let past = &snapshot.runs[0].turns[0];
    assert!(past.usage.is_none() && past.effect_review.is_none());
    assert_eq!(past.turn_id, Some(turn1));
    assert!(past.settled && past.released && past.effects == Some(Effects::Confirmed));
    assert_eq!(snapshot.permissions[0].key.turn_id, turn1);
    assert_eq!(
        snapshot.permissions[0].recheck.as_ref().unwrap().attempts,
        2
    );
    assert_eq!(store.active_start(f.thread)?, Some(second));
    let delivery = Delivery {
        runtime_id: store.runtime_id(),
        ..f.delivery()
    };
    assert!(
        matches!(store.claim(f.thread,&f.target,delivery,false)?, Some(Dispatch::Cancel{operation_id,target_start_id,..})
        if operation_id==cancel && target_start_id==second)
    );
    assert!(!store.db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    Ok(())
}

#[test]
fn failed_or_unaccepted_turn_does_not_run_a_successor() -> Result<()> {
    let (mut f, _, start, turn) = planned();
    f.enqueue("B");
    f.observe(start, turn, Some(StopReason::Failed), false, true);
    assert_eq!(f.states(), [Settling, Queued]);
    f.observe(start, turn, None, true, false);
    assert_eq!(f.states(), [Failed, Queued]);
    assert!(f.claim().is_none());
    assert!(f.store.snapshot(f.thread)?.runs[0].next_prompt.is_none());

    let (mut f, _, start, turn) = planned();
    f.observe(start, turn, Some(Completed), true, true);
    let second = f.start("A2");
    f.store
        .observe(f.store.domain_id(), &f.target, second, Evidence::NotStarted)?;
    let snapshot = f.store.snapshot(f.thread)?;
    let run = &snapshot.runs[0];
    assert_eq!(run.state, Failed);
    assert_eq!(run.turns[0].turn_id, Some(turn));
    assert!(run.turns[1].settled && run.turns[1].turn_id.is_none() && !run.turns[1].released);
    Ok(())
}
