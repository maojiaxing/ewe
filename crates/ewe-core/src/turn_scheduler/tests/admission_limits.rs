use super::*;
use Disposition::{Accepted, Rejected};

#[test]
fn queue_limit_is_atomic_even_for_stop_and_replace() -> Result<()> {
    let mut f = Fixture::new();
    let thread_id = f.thread;
    let domain = f.store.domain_id();
    let prompt = "a".repeat(MAX_PROMPT_BYTES);
    let run_id = f.enqueue(&prompt);
    let start = f.start(&prompt);
    for _ in 1..MAX_QUEUE_BYTES / MAX_PROMPT_BYTES {
        f.enqueue(&prompt);
    }
    let revision = f.store.revision()?;
    let key = id();
    let replace = Command::StopAndReplace {
        thread_id,
        run_id,
        prompt: "B".into(),
    };
    let denied = f.store.submit(domain, "alice", key, &replace)?;
    assert_eq!(denied.disposition, Rejected);
    assert_eq!(denied.reason.as_deref(), Some("queue_full"));
    assert_eq!(f.store.revision()?, revision);
    let snap = f.store.snapshot(thread_id)?;
    assert!(!snap.runs[0].stopping && snap.runs[0].cancel_id.is_none());
    assert!(snap.runs[1..].iter().all(|r| r.state == Queued));
    assert_eq!(
        f.send(&Command::Stop { thread_id, run_id }).disposition,
        Accepted
    );
    assert!(
        matches!(f.claim(),Some(Dispatch::Cancel{target_start_id,..}) if target_start_id==start)
    );
    let next = Command::Submit {
        thread_id,
        prompt: "B".into(),
        after_stop: None,
    };
    assert_eq!(f.send(&next).reason.as_deref(), Some("queue_full"));
    f.observe(start, id(), Some(StopReason::Cancelled), true, true);
    assert_eq!(f.send(&next).disposition, Accepted);
    assert_eq!(f.store.submit(domain, "alice", key, &replace)?, denied);
    f.start("B");
    Ok(())
}

#[test]
fn pending_plan_uses_one_queue_item_and_rejection_keeps_its_revision() -> Result<()> {
    let mut f = Fixture::new();
    let thread_id = f.thread;
    let run_id = f.enqueue("first");
    let start = f.start("first");
    let turn = id();
    f.observe(start, turn, None, false, false);
    for _ in 2..MAX_QUEUE_ITEMS {
        assert_eq!(
            f.send(&Command::Submit {
                thread_id,
                prompt: "é".into(),
                after_stop: None
            })
            .disposition,
            Accepted
        );
    }
    let plan = f.send(&Command::PlanWait {
        thread_id,
        run_id,
        after_turn_id: turn,
        prompt: "next".into(),
        question: "继续？".into(),
        signal: None,
    });
    assert_eq!(plan.disposition, Accepted);
    let expected_revision = plan.control_revision.unwrap();
    let extra = f.send(&Command::Supplement {
        thread_id,
        run_id,
        expected_revision,
        prompt: "one more".into(),
    });
    assert_eq!(extra.reason.as_deref(), Some("queue_full"));
    assert_eq!(extra.control_revision, Some(expected_revision));
    assert_eq!(f.store.revision()?, plan.revision);
    assert_eq!(
        f.send(&Command::Stop { thread_id, run_id }).disposition,
        Accepted
    );
    assert!(
        matches!(f.claim(),Some(Dispatch::Cancel {target_start_id,..}) if target_start_id==start)
    );
    Ok(())
}

#[test]
fn input_limit_includes_utf8_separators_and_steer_replacement() -> Result<()> {
    let mut f = Fixture::new();
    let thread_id = f.thread;
    let run_id = f.enqueue("A");
    let start = f.start("A");
    let turn = id();
    f.observe(start, turn, None, false, false);
    let prompt = "a".repeat(MAX_PROMPT_BYTES - 3);
    let plan = f.send(&Command::PlanNextTurn {
        thread_id,
        run_id,
        after_turn_id: turn,
        prompt: prompt.clone(),
    });
    let supplement = |text: &str| Command::Supplement {
        thread_id,
        run_id,
        expected_revision: plan.control_revision.unwrap(),
        prompt: text.into(),
    };
    assert_eq!(
        f.send(&supplement("é")).reason.as_deref(),
        Some("prompt_too_large")
    );
    let accepted = f.send(&supplement("b"));
    assert_eq!(accepted.disposition, Accepted);
    let steer = f.send(&Command::Steer {
        thread_id,
        run_id,
        expected_revision: accepted.control_revision.unwrap(),
        prompt: format!("{prompt}c"),
    });
    assert_eq!(steer.reason.as_deref(), Some("prompt_too_large"));
    assert!(f.claim().is_none());
    f.observe(start, turn, Some(StopReason::Completed), true, true);
    f.start(&format!("{prompt}\n\nb"));
    Ok(())
}

#[test]
fn root_start_budget_counts_busy_and_survives_reopen() -> Result<()> {
    let mut f = Fixture::new();
    let thread_id = f.thread;
    let run_id = f.enqueue("A");
    let busy = f.start("A");
    f.store.observe(
        f.store.domain_id(),
        &f.target,
        busy,
        Evidence::ResourceRejected {
            reason: Resource::Capacity,
            retry_after_ms: None,
        },
    )?;
    f.store
        .db
        .execute("UPDATE turns SET retry_ms=0 WHERE start_id=?", [busy])?;
    for n in 2..=MAX_ROOT_STARTS {
        let start = f.start("A");
        let turn = id();
        f.observe(start, turn, None, false, false);
        if n == MAX_ROOT_STARTS {
            drop(f.store);
            f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
            let snap = f.store.snapshot(thread_id)?;
            assert_eq!(snap.runs[0].starts_remaining, 0);
            let steer = f.send(&Command::Steer {
                thread_id,
                run_id,
                expected_revision: snap.runs[0].control_revision,
                prompt: "more".into(),
            });
            assert_eq!(steer.reason.as_deref(), Some("start_budget_exhausted"));
            assert!(f.claim().is_none());
        }
        let plan = f.send(&Command::PlanNextTurn {
            thread_id,
            run_id,
            after_turn_id: turn,
            prompt: "A".into(),
        });
        assert_eq!(
            plan.disposition,
            if n == MAX_ROOT_STARTS {
                Rejected
            } else {
                Accepted
            }
        );
        f.observe(start, turn, Some(StopReason::Completed), true, true);
    }
    assert_eq!(f.states(), [Succeeded]);
    assert!(f.claim().is_none());
    Ok(())
}

fn new_root(f: &mut Fixture, user: &str) -> Result<Uuid> {
    f.thread = f
        .send(&Command::CreateThread {
            spec: f.target.spec.clone(),
        })
        .target_id;
    f.target.session_id = id();
    let receipt = f.store.submit(
        f.store.domain_id(),
        user,
        id(),
        &Command::Submit {
            thread_id: f.thread,
            prompt: user.into(),
            after_stop: None,
        },
    )?;
    assert_eq!(receipt.disposition, Accepted);
    Ok(receipt.target_id)
}

#[test]
fn capacity_reserves_unconfirmed_starts_without_blocking_control() -> Result<()> {
    let mut f = Fixture::new();
    let run = f.enqueue("alice");
    let start = f.start("alice");
    let first = (f.thread, f.target.clone());
    for _ in 1..MAX_SUBJECT_STARTS {
        new_root(&mut f, "alice")?;
        f.start("alice");
    }
    new_root(&mut f, "alice")?;
    let waiting = (f.thread, f.target.clone());
    assert!(f.claim().is_none());
    assert_eq!(
        f.store.snapshot(f.thread)?.blocked_reason.as_deref(),
        Some("subject_capacity")
    );
    for _ in MAX_SUBJECT_STARTS..MAX_ACTIVE_STARTS {
        new_root(&mut f, "bob")?;
        f.start("bob");
    }
    new_root(&mut f, "carol")?;
    assert!(f.claim().is_none());
    assert_eq!(
        f.store.snapshot(f.thread)?.blocked_reason.as_deref(),
        Some("worker_capacity")
    );
    (f.thread, f.target) = first;
    f.send(&Command::Stop {
        thread_id: f.thread,
        run_id: run,
    });
    assert!(f.store.pending_threads()?[0].cancel_due);
    assert!(
        matches!(f.claim(),Some(Dispatch::Cancel{target_start_id,..}) if target_start_id==start)
    );
    let turn = id();
    f.observe(start, turn, Some(StopReason::Cancelled), true, false);
    assert_eq!(
        f.store.snapshot(waiting.0)?.blocked_reason.as_deref(),
        Some("worker_capacity")
    );
    f.observe(start, turn, Some(StopReason::Cancelled), true, true);
    (f.thread, f.target) = waiting;
    f.start("alice");
    Ok(())
}

#[test]
fn single_slot_waits_for_known_release_without_spending_another_roots_budget() -> Result<()> {
    let mut f = Fixture::new();
    let scope = WatchScope {
        domain_id: f.store.domain_id(),
        worker_store_id: f.target.spec.worker_store_id,
        owner: "alice".into(),
    };
    f.store
        .begin_controlled_runtime(&scope, f.delivery(), false)?;
    f.enqueue("A");
    let start = f.start("A");
    let a = f.target.clone();
    new_root(&mut f, "bob")?;
    let turn = id();
    for effects in [Effects::Unknown, Effects::None] {
        let s = f.store.snapshot(f.thread)?;
        assert_eq!(s.blocked_reason.as_deref(), Some("worker_capacity"));
        assert_eq!(s.runs[0].starts_remaining, MAX_ROOT_STARTS);
        assert!(f.claim().is_none());
        f.store.observe(
            scope.domain_id,
            &a,
            start,
            Evidence::Execution {
                turn_id: turn,
                stop_reason: Some(StopReason::Completed),
                released: true,
                effects,
                last_seq: 0,
                input_ack: None,
                usage: None,
            },
        )?;
    }
    f.start("bob");
    Ok(())
}

#[test]
fn older_roots_rotate_ahead_of_a_busy_recovery_loop_even_after_restart() -> Result<()> {
    let mut f = Fixture::new();
    let first = f.thread;
    f.enqueue("A");
    let a = f.start("A");
    new_root(&mut f, "bob")?;
    let second = f.thread;
    let order = |f: &Fixture| -> Result<Vec<Uuid>> {
        Ok(f.store
            .pending_threads()?
            .into_iter()
            .map(|p| p.thread_id)
            .collect())
    };
    assert_eq!(order(&f)?, [first, second]);
    assert!(f.store.reserve_recheck(first, a, unix_ms()?)?);
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    assert_eq!(order(&f)?, [second, first]);
    f.start("bob");
    assert_eq!(order(&f)?, [first, second]);
    Ok(())
}
