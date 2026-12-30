use super::*;
use Disposition::{Accepted, Conflict};
use StopReason::Completed;

fn plan(signal: Option<WaitSignal>) -> (Fixture, Uuid, Uuid, Uuid) {
    let mut f = Fixture::new();
    let run_id = f.enqueue("A");
    let start = f.start("A");
    let turn = id();
    f.observe(start, turn, None, false, false);
    let receipt = f.send(&Command::PlanWait {
        thread_id: f.thread,
        run_id,
        after_turn_id: turn,
        prompt: "next".into(),
        question: "Proceed?".into(),
        signal,
    });
    assert_eq!(receipt.disposition, Accepted);
    (f, run_id, start, turn)
}

fn answer(f: &Fixture, choice: DecisionAnswer) -> Command {
    let s = f.store.snapshot(f.thread).unwrap();
    let run = &s.runs[0];
    Command::AnswerDecision {
        thread_id: f.thread,
        run_id: run.id,
        after_turn_id: run.turn_id.unwrap(),
        expected_revision: run.control_revision,
        answer: choice,
    }
}

#[test]
fn only_the_current_decision_can_advance_one_settled_step() -> Result<()> {
    let (mut f, run_id, start, turn) = plan(None);
    f.enqueue("later");
    let thread_id = f.thread;
    f.observe(start, turn, Some(Completed), true, false);
    assert_eq!(
        f.send(&answer(&f, DecisionAnswer::Confirm)).disposition,
        Conflict
    );
    assert!(f.claim().is_none());
    f.observe(start, turn, Some(Completed), true, true);
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    let snap = f.store.snapshot(thread_id)?;
    let run = &snap.runs[0];
    assert_eq!(run.waiting_for, Some(RunWait::Decision { start_id: start }));
    assert_eq!(run.decision_question.as_deref(), Some("Proceed?"));
    assert!(f.store.pending_threads()?.is_empty());
    let stale = answer(&f, DecisionAnswer::Confirm);
    f.send(&Command::Supplement {
        thread_id,
        run_id,
        expected_revision: run.control_revision,
        prompt: "detail".into(),
    });
    assert_eq!(f.send(&stale).disposition, Conflict);
    let revise = answer(
        &f,
        DecisionAnswer::Revise {
            prompt: "rework".into(),
        },
    );
    let reject = answer(&f, DecisionAnswer::Reject);
    let key = id();
    let domain = f.store.domain_id();
    let accepted = f.store.submit(domain, "alice", key, &revise)?;
    assert_eq!(accepted.disposition, Accepted);
    assert_eq!(
        f.store.submit(domain, "bob", id(), &reject)?.disposition,
        Conflict
    );
    let next = f.start("rework\n\ndetail");
    assert_eq!(f.store.submit(domain, "alice", key, &revise)?, accepted);
    assert!(f.claim().is_none());
    f.observe(next, id(), Some(Completed), true, true);
    f.start("later");
    Ok(())
}

#[test]
fn event_timeout_escalates_without_resuming_or_expiring_the_new_plan() -> Result<()> {
    let signal = WaitSignal {
        event_id: id(),
        deadline_ms: unix_ms()? + 60_000,
    };
    let (mut f, run_id, start, turn) = plan(Some(signal));
    let thread_id = f.thread;
    let domain = f.store.domain_id();
    f.enqueue("queued");
    f.observe(start, turn, Some(Completed), true, true);
    assert!(
        matches!(f.store.snapshot(thread_id)?.runs[0].waiting_for,Some(RunWait::External{event_id,..}) if event_id==signal.event_id)
    );
    let old = answer(&f, DecisionAnswer::Confirm);
    assert_eq!(f.send(&old).disposition, Conflict);
    assert!(
        !f.store
            .signal_wait(domain, thread_id, run_id, id(), signal.event_id)?
    );
    assert_eq!(f.store.expire_waits(0)?, Some(signal.deadline_ms));
    assert_eq!(f.store.expire_waits(signal.deadline_ms)?, None);
    assert!(
        !f.store
            .signal_wait(domain, thread_id, run_id, turn, signal.event_id)?
    );
    assert_eq!(f.send(&old).disposition, Conflict);
    assert!(f.claim().is_none());
    assert_eq!(
        f.send(&answer(&f, DecisionAnswer::Reject)).disposition,
        Accepted
    );
    assert_eq!(f.states(), [Stopped, Held]);
    let s = f.store.snapshot(thread_id)?;
    assert_eq!(s.runs[0].stop_reason, Some(Completed));
    assert!(s.runs[0].cancel_id.is_none() && s.runs[0].decision_question.is_none());
    Ok(())
}

#[test]
fn early_event_does_not_answer_a_tool_or_bypass_pause() -> Result<()> {
    for early in [true, false] {
        let signal = WaitSignal {
            event_id: id(),
            deadline_ms: unix_ms()? + 60_000,
        };
        let (mut f, run_id, start, turn) = plan(Some(signal));
        let thread_id = f.thread;
        let domain = f.store.domain_id();
        let notify = |f: &mut Fixture| {
            f.store
                .signal_wait(domain, thread_id, run_id, turn, signal.event_id)
        };
        f.store.sync_permissions(
            f.delivery(),
            start,
            turn,
            &[PermissionRequest {
                id: id(),
                revision: "1".into(),
                expires_at_ms: signal.deadline_ms,
                tool_summary: "read".into(),
            }],
        )?;
        if early {
            assert!(notify(&mut f)?);
            assert_eq!(
                f.store.snapshot(thread_id)?.runs[0].waiting_for,
                Some(RunWait::ToolPermission { start_id: start })
            );
        }
        let expected_revision = f.store.snapshot(thread_id)?.runs[0].control_revision;
        f.send(&Command::Pause {
            thread_id,
            run_id,
            expected_revision,
        });
        f.observe(start, turn, Some(Completed), true, true);
        assert_eq!(f.states(), [Paused]);
        if !early {
            assert!(notify(&mut f)?);
        }
        assert!(!notify(&mut f)?);
        assert!(f.claim().is_none());
        let expected_revision = f.store.snapshot(thread_id)?.runs[0].control_revision;
        f.send(&Command::Resume {
            thread_id,
            run_id,
            expected_revision,
        });
        f.start("next");
    }
    Ok(())
}

#[test]
fn dirty_restart_pauses_an_expired_wait_until_resume_and_a_new_answer() -> Result<()> {
    let signal = WaitSignal {
        event_id: id(),
        deadline_ms: unix_ms()? + 60_000,
    };
    let (mut f, run_id, start, turn) = plan(Some(signal));
    let thread_id = f.thread;
    let scope = WatchScope {
        domain_id: f.store.domain_id(),
        worker_store_id: f.target.spec.worker_store_id,
        owner: "alice".into(),
    };
    f.store.begin_runtime(&scope)?;
    f.observe(start, turn, Some(Completed), true, true);
    let old = answer(&f, DecisionAnswer::Confirm);
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    f.store.begin_runtime(&scope)?;
    let before = f.store.snapshot(thread_id)?.runs[0].control_revision;
    assert_eq!(f.store.expire_waits(signal.deadline_ms)?, None);
    let s = f.store.snapshot(thread_id)?;
    let r = &s.runs[0];
    assert_eq!(r.state, Paused);
    assert_eq!(r.waiting_for, Some(RunWait::Decision { start_id: start }));
    assert!(
        !f.store
            .signal_wait(scope.domain_id, thread_id, run_id, turn, signal.event_id)?
    );
    assert_eq!(
        f.send(&answer(&f, DecisionAnswer::Confirm)).disposition,
        Conflict
    );
    assert_eq!(
        f.send(&Command::Resume {
            thread_id,
            run_id,
            expected_revision: before
        })
        .disposition,
        Conflict
    );
    assert_eq!(
        f.send(&Command::Resume {
            thread_id,
            run_id,
            expected_revision: r.control_revision
        })
        .disposition,
        Accepted
    );
    assert_eq!(f.states(), [Waiting]);
    assert_eq!(f.send(&old).disposition, Conflict);
    assert!(f.claim().is_none());
    assert_eq!(
        f.send(&answer(&f, DecisionAnswer::Confirm)).disposition,
        Accepted
    );
    f.start("next");
    Ok(())
}

#[test]
fn steer_removes_the_old_signal_and_deadline() -> Result<()> {
    let signal = WaitSignal {
        event_id: id(),
        deadline_ms: unix_ms()? + 60_000,
    };
    let (mut f, run_id, start, turn) = plan(Some(signal));
    let thread_id = f.thread;
    let expected_revision = f.store.snapshot(thread_id)?.runs[0].control_revision;
    assert_eq!(
        f.send(&Command::Steer {
            thread_id,
            run_id,
            expected_revision,
            prompt: "instead".into()
        })
        .disposition,
        Accepted
    );
    assert!(!f.store.signal_wait(
        f.store.domain_id(),
        thread_id,
        run_id,
        turn,
        signal.event_id
    )?);
    assert_eq!(f.store.expire_waits(0)?, None);
    assert!(
        matches!(f.claim(),Some(Dispatch::Cancel {target_start_id,..}) if target_start_id==start)
    );
    f.observe(start, turn, Some(StopReason::Superseded), true, true);
    f.start("instead");
    Ok(())
}

#[test]
fn stop_invalidates_wait_before_or_after_release() -> Result<()> {
    for released in [false, true] {
        let (mut f, run_id, start, turn) = plan(None);
        if released {
            f.observe(start, turn, Some(Completed), true, true);
        }
        let yes = answer(&f, DecisionAnswer::Confirm);
        f.send(&Command::Stop {
            thread_id: f.thread,
            run_id,
        });
        f.observe(start, turn, Some(Completed), true, true);
        assert_eq!(f.send(&yes).disposition, Conflict);
        assert_eq!(f.states(), [Stopped]);
        assert!(f.claim().is_none());
    }
    Ok(())
}
