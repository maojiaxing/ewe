use super::*;

fn planned() -> Result<(Fixture, Uuid, Uuid, Uuid)> {
    let mut f = Fixture::with_policy(
        tempfile::tempdir()?,
        SessionPolicy {
            max_run_tokens: Some(20),
            max_run_ms: Some(60_000),
            ..Default::default()
        },
    );
    let run_id = f.enqueue("A");
    let start = f.start("A");
    let turn = id();
    f.observe(start, turn, None, false, false);
    let plan = f.send(&Command::PlanNextTurn {
        thread_id: f.thread,
        run_id,
        after_turn_id: turn,
        prompt: "A2".into(),
    });
    assert_eq!(plan.disposition, Disposition::Accepted);
    Ok((f, run_id, start, turn))
}

fn finished(turn_id: Uuid, tokens: u64, released: bool) -> Evidence {
    Evidence::Execution {
        turn_id,
        stop_reason: Some(StopReason::Completed),
        released,
        effects: Effects::None,
        last_seq: 0,
        input_ack: Some(true),
        usage: Some(TokenUsage {
            input_tokens: tokens,
            output_tokens: 2,
            context_tokens: Some(32),
            context_limit: Some(128),
        }),
    }
}

#[test]
fn cumulative_usage_is_charged_once_across_release_and_restart() -> Result<()> {
    let (mut f, run, start, turn) = planned()?;
    let d = f.store.domain_id();
    let deadline = f.store.snapshot(f.thread)?.runs[0].deadline_ms;
    for _ in 0..2 {
        f.store
            .observe(d, &f.target, start, finished(turn, 8, false))?;
    }
    assert!(
        f.store
            .observe(d, &f.target, start, finished(turn, 7, true))
            .is_err()
    );
    assert!(f.claim().is_none());
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    f.observe(start, turn, Some(StopReason::Completed), true, true);
    let next = f.start("A2");
    let s = f.store.snapshot(f.thread)?;
    assert_eq!(s.runs[0].tokens_remaining, Some(10));
    assert_eq!(s.runs[0].turns[0].usage.unwrap().context_limit, Some(128));
    assert_eq!(s.runs[0].deadline_ms, deadline);
    let t = id();
    f.observe(next, t, None, false, false);
    f.send(&Command::PlanNextTurn {
        thread_id: f.thread,
        run_id: run,
        after_turn_id: t,
        prompt: "A3".into(),
    });
    f.store
        .observe(d, &f.target, next, finished(t, u64::MAX, true))?;
    let r = &f.store.snapshot(f.thread)?.runs[0];
    assert_eq!(r.tokens_remaining, Some(0));
    assert_eq!(r.budget_block.as_deref(), Some("token_budget_exhausted"));
    assert_eq!(r.state, Paused);
    assert_eq!(
        f.send(&Command::Resume {
            thread_id: f.thread,
            run_id: run,
            expected_revision: r.control_revision
        })
        .disposition,
        Disposition::Conflict
    );
    assert!(f.claim().is_none());
    Ok(())
}

#[test]
fn budget_only_v12_upgrades_in_place_with_a_pending_turn() -> Result<()> {
    let (mut f, _, start, turn) = planned()?;
    f.store.db.execute_batch(
        "DROP VIEW dispatchable_maintenance;
        ALTER TABLE turns DROP COLUMN effects;
        ALTER TABLE turns DROP COLUMN effect_review;
        ALTER TABLE turns RENAME COLUMN resolution TO effects;",
    )?;
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    f.observe(start, turn, Some(StopReason::Completed), true, false);
    let s = f.store.snapshot(f.thread)?;
    assert_eq!(s.blocked_reason.as_deref(), Some("effects_unknown"));
    assert_eq!(s.runs[0].tokens_remaining, Some(20));
    assert_eq!(s.runs[0].start_id, Some(start));
    assert!(f.claim().is_none());
    Ok(())
}

#[test]
fn pause_does_not_reset_spend_or_extend_the_deadline() -> Result<()> {
    let (mut f, run_id, start, turn) = planned()?;
    let thread_id = f.thread;
    let rev = f.store.snapshot(thread_id)?.runs[0].control_revision;
    f.send(&Command::Pause {
        thread_id,
        run_id,
        expected_revision: rev,
    });
    f.store.observe(
        f.store.domain_id(),
        &f.target,
        start,
        finished(turn, 8, true),
    )?;
    assert_eq!(f.states(), [Paused]);
    // Simulate a resume racing the runtime's deadline sweep after restart.
    f.store
        .db
        .execute("UPDATE runs SET deadline_ms=1 WHERE id=?", [run_id])?;
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    let r = &f.store.snapshot(thread_id)?.runs[0];
    assert_eq!(r.tokens_remaining, Some(10));
    assert_eq!(r.deadline_ms, Some(1));
    let resume = Command::Resume {
        thread_id,
        run_id,
        expected_revision: r.control_revision,
    };
    assert_eq!(f.send(&resume).reason.as_deref(), Some("budget_blocked"));
    assert_eq!(f.store.expire_budgets(1)?, None);
    assert_eq!(f.states(), [Paused]);
    assert!(f.claim().is_none());
    Ok(())
}

#[test]
fn missing_usage_or_elapsed_time_blocks_only_the_successor() -> Result<()> {
    for timed_out in [false, true] {
        let (mut f, run, start, turn) = planned()?;
        let deadline = f.store.snapshot(f.thread)?.runs[0].deadline_ms.unwrap();
        assert_eq!(f.store.expire_budgets(deadline - 1)?, Some(deadline));
        if timed_out {
            assert_eq!(f.store.expire_budgets(deadline)?, None);
            assert_eq!(f.states(), [Pausing]);
        }
        f.observe(start, turn, Some(StopReason::Completed), true, true);
        let r = &f.store.snapshot(f.thread)?.runs[0];
        assert_eq!(r.state, Paused);
        assert_eq!(
            r.budget_block.as_deref(),
            Some(if timed_out {
                "time_budget_exhausted"
            } else {
                "usage_unavailable"
            })
        );
        assert!(f.claim().is_none());
        f.send(&Command::Stop {
            thread_id: f.thread,
            run_id: run,
        });
        assert_eq!(f.states(), [Stopped]);
    }
    Ok(())
}
