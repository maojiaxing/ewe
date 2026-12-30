use super::*;
use RunState::*;

mod admission_limits;
mod budget;
mod crash;
mod handoff;
mod permissions;
mod queue;
mod turns;
mod wait_cases;

fn id() -> Uuid {
    new_id().unwrap()
}

struct Fixture {
    store: TurnScheduler,
    dir: tempfile::TempDir,
    target: Target,
    thread: Uuid,
}

impl Fixture {
    fn new() -> Self {
        Self::in_dir(tempfile::tempdir().unwrap())
    }

    fn in_dir(dir: tempfile::TempDir) -> Self {
        Self::with_policy(dir, SessionPolicy::default())
    }

    fn with_policy(dir: tempfile::TempDir, policy: SessionPolicy) -> Self {
        let mut store = TurnScheduler::open(&dir.path().join("scheduler.db")).unwrap();
        let spec = SessionSpec {
            machine_id: "local".into(),
            worker_store_id: id(),
            profile_id: "test".into(),
            cwd: "/test".into(),
            context_fingerprint: "read_only".into(),
            policy,
        };
        let target = Target {
            spec: spec.clone(),
            session_id: id(),
            binding_generation: 1,
        };
        let thread = store
            .submit(
                store.domain_id(),
                "alice",
                id(),
                &Command::CreateThread { spec },
            )
            .unwrap()
            .target_id;
        Self {
            dir,
            store,
            target,
            thread,
        }
    }

    fn send(&mut self, cmd: &Command) -> Receipt {
        self.store
            .submit(self.store.domain_id(), "alice", id(), cmd)
            .unwrap()
    }

    fn enqueue(&mut self, text: &str) -> Uuid {
        self.send(&Command::Submit {
            thread_id: self.thread,
            prompt: text.into(),
            after_stop: None,
        })
        .target_id
    }

    fn delivery(&self) -> Delivery {
        Delivery {
            domain_id: self.store.domain_id(),
            runtime_id: self.store.runtime_id(),
            control_generation: 7,
            window_id: id(),
        }
    }

    fn claim(&mut self) -> Option<Dispatch> {
        match self
            .store
            .session_step(self.thread, &self.target.spec, self.delivery(), true)
            .unwrap()
        {
            SessionStep::Open(id) => self
                .store
                .record_open(
                    self.store.domain_id(),
                    id,
                    &self.target.spec,
                    Ok((self.target.session_id, self.target.binding_generation)),
                )
                .unwrap(),
            SessionStep::Bound(_) => (),
            SessionStep::Idle => return None,
            _ => panic!("unexpected session state"),
        }
        self.store
            .claim(self.thread, &self.target, self.delivery(), true)
            .unwrap()
    }

    fn start(&mut self, text: &str) -> Uuid {
        let Some(Dispatch::Start { start_id, prompt }) = self.claim() else {
            panic!("expected Start")
        };
        assert_eq!(prompt, text);
        start_id
    }

    fn observe(
        &mut self,
        start: Uuid,
        turn: Uuid,
        reason: Option<StopReason>,
        released: bool,
        known: bool,
    ) {
        self.store
            .observe(
                self.store.domain_id(),
                &self.target,
                start,
                Evidence::Execution {
                    turn_id: turn,
                    last_seq: 0,
                    input_ack: None,
                    usage: None,
                    stop_reason: reason,
                    released,
                    effects: if known {
                        Effects::None
                    } else {
                        Effects::Unknown
                    },
                },
            )
            .unwrap();
    }

    fn states(&self) -> Vec<RunState> {
        self.store
            .snapshot(self.thread)
            .unwrap()
            .runs
            .iter()
            .map(|r| r.state)
            .collect()
    }
}

fn finished_with_pending_output() -> Result<(Fixture, Uuid)> {
    let mut f = Fixture::new();
    f.enqueue("output");
    let start = f.start("output");
    f.store.observe(
        f.store.domain_id(),
        &f.target,
        start,
        Evidence::Execution {
            turn_id: id(),
            last_seq: 1,
            input_ack: None,
            usage: None,
            stop_reason: Some(StopReason::Completed),
            released: true,
            effects: Effects::None,
        },
    )?;
    Ok((f, start))
}

fn output_fixture(cursor: u64) -> Result<(Fixture, Uuid, Uuid)> {
    let mut f = Fixture::new();
    f.enqueue("A");
    let start = f.start("A");
    let turn = id();
    f.observe(start, turn, None, false, false);
    if cursor > 0 {
        assert!(f.store.append_output(start, 0, cursor, "local", false)?);
    }
    Ok((f, start, turn))
}

fn emergency_acks(f: &mut Fixture, start: Uuid) -> Result<[Uuid; 2]> {
    let scope = WatchScope {
        domain_id: f.store.domain_id(),
        worker_store_id: f.target.spec.worker_store_id,
        owner: "local".into(),
    };
    f.store.begin_runtime(&scope)?;
    let cancel = id();
    f.store.record_worker_inventory(
        &scope,
        1,
        &WorkerInventory {
            emergency_cancels: vec![EmergencyCancel {
                operation_id: cancel,
                target_start_id: start,
                disposition: CancelDisposition::Requested,
            }],
            ..Default::default()
        },
    )?;
    let ack = |target| {
        f.store.db.query_row(
            "SELECT id FROM operations WHERE kind='ack' AND target_id=?",
            [target],
            |r| r.get::<_, Uuid>(0),
        )
    };
    Ok([ack(start)?, ack(cancel)?])
}

fn finish_output(turn_id: Uuid, reason: StopReason, last_seq: u64) -> Evidence {
    Evidence::Execution {
        turn_id,
        last_seq,
        input_ack: Some(true),
        usage: None,
        stop_reason: Some(reason),
        released: true,
        effects: Effects::Confirmed,
    }
}

#[test]
fn interrupted_output_needs_a_fresh_equal_cursor_attach_even_at_zero() -> Result<()> {
    for (cursor, truncated) in [(0, true), (1, true), (0, false), (1, false)] {
        let (mut f, start, turn) = output_fixture(cursor)?;
        let domain = f.store.domain_id();
        f.store.check_output_tail(start, cursor, false)?; // pre-receipt is not proof
        f.store.observe(
            domain,
            &f.target,
            start,
            finish_output(turn, StopReason::Interrupted, cursor),
        )?;
        let acks = emergency_acks(&mut f, start)?;
        drop(f.store);
        f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
        let reader = f.store.pending_outputs()?.pop().unwrap();
        assert_eq!(
            (reader.start_id, reader.after, reader.check_tail),
            (start, cursor, true)
        );
        for ack in acks {
            assert!(!f.store.claim_maintenance(ack, f.delivery())?);
        }
        f.store.check_output_tail(start, cursor, truncated)?;
        drop(f.store);
        f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
        let snapshot = f.store.snapshot(f.thread)?;
        let output = snapshot.runs[0].turns[0].output.as_ref().unwrap();
        assert_eq!(output.text, if cursor == 0 { "" } else { "local" });
        assert_eq!((output.truncated, output.blocked), (truncated, truncated));
        assert_eq!(output.final_seq, (!truncated).then(|| cursor.to_string()));
        assert_eq!(output.recovery_seq, truncated.then(|| cursor.to_string()));
        assert!(f.store.pending_outputs()?.is_empty());
        if truncated {
            let receipt = f.send(&Command::Recheck {
                thread_id: f.thread,
                operation_id: start,
                expected_revision: snapshot.queue_revision,
            });
            assert_eq!(receipt.disposition, Disposition::Accepted);
            let retry = f.store.pending_outputs()?.pop().unwrap();
            assert!(retry.check_tail && retry.after == cursor && retry.start_id == start);
            f.store.check_output_tail(start, cursor, true)?;
        }
        let pending = f.store.pending_maintenance()?;
        for ack in acks {
            assert_eq!(pending.iter().any(|m| m.operation_id == ack), !truncated);
            assert_eq!(f.store.claim_maintenance(ack, f.delivery())?, !truncated);
        }
        assert!(f.claim().is_none());
    }
    Ok(())
}

#[test]
fn interrupted_output_regression_preserves_text_and_only_expedites_live_probes() -> Result<()> {
    let (mut f, start, turn) = output_fixture(2)?;
    let domain = f.store.domain_id();
    f.store.output_gap(start, 2)?;
    assert!(f.store.recheck(f.thread)?.is_none());
    assert!(f.store.reserve_recheck(f.thread, start, 1000)?);
    let probe = f.store.recheck(f.thread)?.unwrap();
    f.store.output_gap(start, 2)?;
    let due = f.store.recheck(f.thread)?.unwrap();
    assert_eq!(
        (due.operation_id, due.next_ms, due.attempts),
        (start, Some(0), 1)
    );
    assert!(
        !f.store
            .reserve_recheck(f.thread, start, probe.deadline_ms)?
    );
    f.store.output_gap(start, 2)?;
    assert!(f.store.recheck(f.thread)?.unwrap().next_ms.is_none());
    let rejected = f.store.observe(
        domain,
        &f.target,
        start,
        finish_output(turn, StopReason::Completed, 1),
    );
    assert!(
        rejected
            .unwrap_err()
            .to_string()
            .contains("cursor regressed")
    );
    assert_eq!(f.store.active_start(f.thread)?, Some(start));
    f.store.observe(
        domain,
        &f.target,
        start,
        finish_output(turn, StopReason::Interrupted, 1),
    )?;
    f.store.output_gap(start, 2)?;
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    let snapshot = f.store.snapshot(f.thread)?;
    let run = &snapshot.runs[0];
    assert!(run.released && run.stop_reason == Some(StopReason::Interrupted));
    let output = run.turns[0].output.as_ref().unwrap();
    assert_eq!(
        (
            &*output.cursor,
            &*output.text,
            output.recovery_seq.as_deref()
        ),
        ("2", "local", Some("1"))
    );
    assert!(output.final_seq.is_none() && output.truncated && output.blocked);
    assert!(f.store.recheck(f.thread)?.is_none() && f.store.pending_outputs()?.is_empty());
    assert!(
        !f.store
            .pending_maintenance()?
            .iter()
            .any(|m| matches!(m.kind, MaintenanceKind::Ack(target) if target == start))
    );
    assert!(f.claim().is_none());
    Ok(())
}

#[test]
fn interrupted_output_v13_claimed_ack_is_query_only_and_cannot_unlock_its_peer() -> Result<()> {
    let (mut f, start, turn) = output_fixture(0)?;
    f.observe(start, turn, Some(StopReason::Interrupted), true, true);
    let [pending, claimed] = emergency_acks(&mut f, start)?;
    // v13 accepted equal last_seq as final without checking for a lost tail.
    f.store.db.execute_batch(
        "UPDATE turn_output SET final_seq=recovery_seq;
        ALTER TABLE turn_output DROP COLUMN recovery_seq; PRAGMA user_version=13;",
    )?;
    assert!(f.store.claim_maintenance(claimed, f.delivery())?);
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    let jobs = f.store.pending_maintenance()?;
    assert!(jobs.iter().any(|m| m.operation_id == claimed && m.query));
    assert!(!jobs.iter().any(|m| m.operation_id == pending));
    assert!(!f.store.claim_maintenance(claimed, f.delivery())?);
    f.store.check_output_tail(start, 0, true)?;
    assert!(!f.store.claim_maintenance(pending, f.delivery())?);
    Ok(())
}

#[test]
fn output_exhaustion_is_local_and_recheck_only_resumes_the_reader() -> Result<()> {
    let (mut f, start) = finished_with_pending_output()?;
    for attempt in 0..6 {
        assert!(!f.store.append_output(start, 0, 2, "past end", false)?);
        f.store.output_disconnected(start, 10_000)?;
        let pending = f.store.pending_outputs()?;
        if attempt < 5 {
            assert_eq!(pending[0].next_ms, 10_000 + (250 << attempt));
        } else {
            assert!(pending.is_empty());
        }
    }
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    let snap = f.store.snapshot(f.thread)?;
    let output = snap.runs[0].turns[0].output.as_ref().unwrap();
    assert!(output.blocked && output.text.is_empty());
    assert!(
        !f.store
            .pending_maintenance()?
            .iter()
            .any(|job| matches!(job.kind, MaintenanceKind::Ack(target) if target == start))
    );
    f.enqueue("B");
    let b = f.start("B");
    let revision = f.store.snapshot(f.thread)?.queue_revision;
    let receipt = f.send(&Command::Recheck {
        thread_id: f.thread,
        operation_id: start,
        expected_revision: revision,
    });
    assert_eq!(receipt.disposition, Disposition::Accepted);
    let reader = f.store.pending_outputs()?.pop().unwrap();
    assert_eq!(
        (reader.start_id, reader.after, reader.next_ms),
        (start, 0, 0)
    );
    assert!(f.store.append_output(start, 0, 1, "recovered", false)?);
    assert!(f.store.pending_outputs()?.is_empty());
    assert_eq!(f.store.active_start(f.thread)?, Some(b));
    assert!(f.claim().is_none());
    Ok(())
}

#[test]
fn final_output_is_required_before_ack_and_truncation_is_persisted() -> Result<()> {
    let (mut f, start) = finished_with_pending_output()?;
    let before = f.store.pending_maintenance()?;
    assert!(
        !before
            .iter()
            .any(|job| matches!(&job.kind, MaintenanceKind::Ack(target) if *target == start))
    );
    assert!(f.store.append_output(start, 0, 1, "text", true)?);
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    let snapshot = f.store.snapshot(f.thread)?;
    let output = snapshot.runs[0].turns[0].output.as_ref().unwrap();
    assert!(output.truncated);
    assert_eq!(output.text, "text");
    let jobs = f.store.pending_maintenance()?;
    assert!(
        jobs.iter()
            .any(|job| matches!(&job.kind, MaintenanceKind::Ack(target) if *target == start))
    );
    Ok(())
}

#[test]
fn conflicting_final_cursor_cannot_authorize_an_early_ack() -> Result<()> {
    let mut f = Fixture::new();
    f.enqueue("output");
    let start = f.start("output");
    let turn = id();
    f.observe(start, turn, Some(StopReason::Completed), false, true);
    let conflicting = Evidence::Execution {
        turn_id: turn,
        last_seq: 1,
        input_ack: None,
        usage: None,
        stop_reason: Some(StopReason::Completed),
        released: true,
        effects: Effects::None,
    };
    assert!(
        f.store
            .observe(f.store.domain_id(), &f.target, start, conflicting)
            .is_err()
    );
    assert_eq!(f.store.active_start(f.thread)?, Some(start));
    assert!(
        !f.store
            .pending_maintenance()?
            .iter()
            .any(|job| matches!(job.kind, MaintenanceKind::Ack(target) if target == start))
    );
    Ok(())
}

#[test]
fn claimed_ack_is_requeried_after_reopen() -> Result<()> {
    let mut f = Fixture::new();
    f.enqueue("cleanup");
    let start = f.start("cleanup");
    f.observe(start, id(), Some(StopReason::Completed), true, true);
    let job = f
        .store
        .pending_maintenance()?
        .into_iter()
        .find(|job| matches!(job.kind, MaintenanceKind::Ack(target) if target == start))
        .unwrap();
    assert!(!job.query);
    assert!(f.store.claim_maintenance(job.operation_id, f.delivery())?);
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    let recovered = f
        .store
        .pending_maintenance()?
        .into_iter()
        .find(|pending| pending.operation_id == job.operation_id)
        .unwrap();
    assert!(matches!(recovered.kind, MaintenanceKind::Ack(target) if target == start));
    assert!(recovered.query);
    assert!(!f.store.claim_maintenance(job.operation_id, f.delivery())?);
    Ok(())
}

#[test]
fn stop_holds_old_queue_and_waits_for_release_without_replaying_a() {
    let mut f = Fixture::new();
    let a = f.enqueue("A");
    let start = f.start("A");
    f.enqueue("old");
    let stop = Command::Stop {
        thread_id: f.thread,
        run_id: a,
    };
    f.send(&stop);
    f.enqueue("B");
    f.enqueue("C");
    for _ in 0..4 {
        f.send(&stop);
    }
    assert_eq!(f.states(), [Settling, Held, Queued, Queued]);
    assert!(
        matches!(f.claim(), Some(Dispatch::Cancel { target_start_id, .. }) if target_start_id == start)
    );
    assert!(f.claim().is_none());
    let turn = id();
    f.observe(start, turn, Some(StopReason::Completed), false, true);
    assert!(f.claim().is_none());
    f.observe(start, turn, None, true, false);
    let b = f.start("B");
    assert_eq!(f.send(&stop).disposition, Disposition::AlreadyDone);
    f.observe(start, turn, Some(StopReason::Completed), true, true);
    assert!(f.claim().is_none());
    assert_eq!(f.states(), [Stopped, Held, Running, Queued]);
    assert_eq!(
        f.store.snapshot(f.thread).unwrap().runs[0].stop_reason,
        Some(StopReason::Completed)
    );
    f.observe(b, id(), Some(StopReason::Completed), true, true);
    f.start("C");
}

#[test]
fn unclaimed_stop_holds_the_old_batch_without_a_cancel_rpc() {
    let mut f = Fixture::new();
    let a = f.enqueue("A");
    f.enqueue("old");
    f.send(&Command::Stop {
        thread_id: f.thread,
        run_id: a,
    });
    f.enqueue("B");
    f.start("B");
    assert_eq!(f.states(), [Stopped, Held, Running]);
    let snapshot = f.store.snapshot(f.thread).unwrap();
    assert!(snapshot.runs[0].start_id.is_none() && snapshot.runs[0].cancel_id.is_none());
}

#[test]
fn unknown_effects_and_failed_predecessors_block_the_next_prompt() {
    let mut f = Fixture::new();
    f.enqueue("A");
    f.enqueue("B");
    let start = f.start("A");
    let turn = id();
    f.observe(start, turn, None, true, true);
    assert!(f.claim().is_none());
    f.observe(start, turn, Some(StopReason::Failed), false, false);
    f.observe(start, turn, None, false, true);
    assert_eq!(f.states(), [Settling, Queued]);
    assert!(f.claim().is_none());
    f.observe(start, turn, Some(StopReason::Failed), true, true);
    assert_eq!(f.states(), [Failed, Queued]);
    assert!(f.claim().is_none());
}

#[test]
fn out_of_order_submit_depends_on_the_exact_accepted_stop() {
    let mut f = Fixture::new();
    let a = f.enqueue("A");
    let start = f.start("A");
    let stop_id = id();
    f.send(&Command::Submit {
        thread_id: f.thread,
        prompt: "B".into(),
        after_stop: Some(stop_id),
    });
    let cmd = Command::Stop {
        thread_id: f.thread,
        run_id: a,
    };
    let domain = f.store.domain_id();
    f.store.submit(domain, "alice", stop_id, &cmd).unwrap();
    assert!(matches!(f.claim(), Some(Dispatch::Cancel { .. })));
    f.store
        .observe(domain, &f.target, start, Evidence::NotStarted)
        .unwrap();
    f.start("B");
    assert_eq!(f.states(), [Stopped, Running]);

    let mut f = Fixture::new();
    let a = f.enqueue("A");
    let start = f.start("A");
    f.send(&Command::Submit {
        thread_id: f.thread,
        prompt: "B".into(),
        after_stop: Some(stop_id),
    });
    f.observe(start, id(), Some(StopReason::Completed), true, true);
    assert!(f.claim().is_none());
    let cmd = Command::Stop {
        thread_id: f.thread,
        run_id: a,
    };
    assert_eq!(
        f.store
            .submit(f.store.domain_id(), "alice", stop_id, &cmd)
            .unwrap()
            .disposition,
        Disposition::AlreadyDone
    );
    assert!(f.claim().is_none());
}

#[test]
fn stop_and_replace_is_atomic_and_terminal_stop_cannot_append() {
    let mut f = Fixture::new();
    let a = f.enqueue("A");
    let start = f.start("A");
    let cmd = Command::StopAndReplace {
        thread_id: f.thread,
        run_id: a,
        prompt: "B".into(),
    };
    let key = id();
    let domain = f.store.domain_id();
    let receipt = f.store.submit(domain, "alice", key, &cmd).unwrap();
    assert_eq!(receipt, f.store.submit(domain, "alice", key, &cmd).unwrap());
    f.store
        .observe(domain, &f.target, start, Evidence::NotStarted)
        .unwrap();
    assert_eq!(f.send(&cmd).disposition, Disposition::Conflict);
    assert_eq!(f.states(), [Stopped, Queued]);
    f.start("B");
}

#[test]
fn durable_claim_and_scoped_receipt_survive_reopen_without_a_second_writer() {
    let mut f = Fixture::new();
    let file = f.dir.path().join("scheduler.db");
    assert!(TurnScheduler::open(&file).is_err());
    let delivery = f.delivery();
    let cmd = Command::Submit {
        thread_id: f.thread,
        prompt: "A".into(),
        after_stop: None,
    };
    let key = id();
    let domain = f.store.domain_id();
    let receipt = f.store.submit(domain, "alice", key, &cmd).unwrap();
    let start = f.start("A");
    drop(f.store);
    f.store = TurnScheduler::open(&file).unwrap();
    assert_eq!(domain, f.store.domain_id());
    assert_ne!(delivery.runtime_id, f.store.runtime_id());
    assert!(f.store.claim(f.thread, &f.target, delivery, true).is_err());
    assert_eq!(receipt, f.store.submit(domain, "alice", key, &cmd).unwrap());
    assert_eq!(
        Some(receipt),
        f.store.receipt(domain, "alice", key).unwrap()
    );
    assert!(f.store.receipt(domain, "bob", key).unwrap().is_none());
    let different = Command::Submit {
        thread_id: f.thread,
        prompt: "different".into(),
        after_stop: None,
    };
    assert_eq!(
        f.store
            .submit(domain, "alice", key, &different)
            .unwrap()
            .disposition,
        Disposition::Conflict
    );
    assert!(f.claim().is_none());
    assert_eq!(
        f.store.snapshot(f.thread).unwrap().runs[0].start_id,
        Some(start)
    );
    drop(f.store);
    std::fs::remove_file(&file).unwrap();
    let mut reset = TurnScheduler::open(&file).unwrap();
    assert_ne!(reset.domain_id(), domain);
    assert!(reset.submit(domain, "alice", key, &cmd).is_err());
    assert_eq!(
        reset
            .submit(reset.domain_id(), "alice", key, &cmd)
            .unwrap()
            .disposition,
        Disposition::Rejected
    );
}

#[cfg(unix)]
#[test]
fn replacing_the_directory_freezes_the_live_writer() {
    let mut f = Fixture::new();
    f.enqueue("A");
    let moved = f.dir.path().with_extension("moved");
    std::fs::rename(f.dir.path(), &moved).unwrap();
    let claim = f.store.claim(f.thread, &f.target, f.delivery(), true);
    std::fs::rename(&moved, f.dir.path()).unwrap();
    assert!(claim.is_err());
    assert!(
        f.store
            .claim(f.thread, &f.target, f.delivery(), true)
            .is_err()
    );
    assert_eq!(f.states(), [Queued]);
}

#[test]
fn restored_queue_appends_after_the_new_batch_and_checks_the_displayed_version() {
    let mut f = Fixture::new();
    let a = f.enqueue("A");
    let start = f.start("A");
    let old = f.enqueue("old");
    f.enqueue("older follow-up");
    f.send(&Command::Stop {
        thread_id: f.thread,
        run_id: a,
    });
    let stale = f.store.snapshot(f.thread).unwrap().queue_revision;
    f.enqueue("B");
    let c = f.enqueue("C");
    assert_eq!(
        f.send(&Command::ResumeQueue {
            thread_id: f.thread,
            expected_revision: stale
        })
        .disposition,
        Disposition::Conflict
    );
    let current = f.store.snapshot(f.thread).unwrap().queue_revision;
    let resume = Command::ResumeQueue {
        thread_id: f.thread,
        expected_revision: current,
    };
    let id = id();
    let domain = f.store.domain_id();
    let accepted = f.store.submit(domain, "alice", id, &resume).unwrap();
    assert_eq!(accepted.disposition, Disposition::Accepted);
    assert_eq!(
        accepted,
        f.store.submit(domain, "alice", id, &resume).unwrap()
    );
    let snapshot = f.store.snapshot(f.thread).unwrap();
    assert_eq!(snapshot.runs[3].predecessor, Some(c));
    assert_eq!(snapshot.runs[4].predecessor, Some(old));
    f.store
        .observe(domain, &f.target, start, Evidence::NotStarted)
        .unwrap();
    for text in ["B", "C", "old", "older follow-up"] {
        let start = f.start(text);
        f.observe(
            start,
            new_id().unwrap(),
            Some(StopReason::Completed),
            true,
            true,
        );
    }
}

#[test]
fn withdrawal_never_stops_a_claimed_run_or_implies_predecessor_success() {
    let mut f = Fixture::new();
    let a = f.enqueue("A");
    let b = f.enqueue("B");
    f.enqueue("depends on B");
    let thread_id = f.thread;
    let withdraw = |run_id, expected_revision| Command::Withdraw {
        thread_id,
        run_id,
        expected_revision,
    };
    let stale = f.store.snapshot(thread_id).unwrap().queue_revision;
    let start = f.start("A");
    assert_eq!(
        f.send(&withdraw(a, stale)).disposition,
        Disposition::Conflict
    );
    let now = f.store.snapshot(thread_id).unwrap().queue_revision;
    assert_eq!(
        f.send(&withdraw(a, now)).reason.as_deref(),
        Some("not_pending")
    );
    assert_eq!(f.send(&withdraw(b, now)).disposition, Disposition::Accepted);
    assert!(f.claim().is_none());
    f.observe(start, id(), Some(StopReason::Completed), true, true);
    assert_eq!(f.states(), [Succeeded, Stopped, Queued]);
    assert!(f.claim().is_none());
    assert!(f.store.pending_threads().unwrap().is_empty());
}

#[test]
fn opening_a_p0_store_keeps_its_domain_and_queue() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("p0.db");
    let domain = id();
    let thread = id();
    let run = id();
    let db = Connection::open(&path).unwrap();
    db.execute_batch(include_str!("schema.sql")).unwrap();
    db.execute("INSERT INTO domain(singleton,id) VALUES(1,?)", [domain])
        .unwrap();
    db.execute("INSERT INTO threads(id,spec) VALUES(?,'{}')", [thread])
        .unwrap();
    db.execute(
        "INSERT INTO runs(id,thread_id,prompt,state) VALUES(?,?,'A','queued')",
        [run, thread],
    )
    .unwrap();
    drop(db);
    let store = TurnScheduler::open(&path).unwrap();
    assert_eq!(store.domain_id(), domain);
    let snapshot = store.snapshot(thread).unwrap();
    assert_eq!(snapshot.runs[0].id, run);
    assert_eq!(snapshot.queue_revision, 0);
    assert!(snapshot.recheck.is_none());
}

#[test]
fn held_withdrawal_does_not_allow_a_dependent_to_bypass_the_missing_result() {
    let mut f = Fixture::new();
    let a = f.enqueue("A");
    let b = f.enqueue("B");
    f.enqueue("needs B");
    f.send(&Command::Stop {
        thread_id: f.thread,
        run_id: a,
    });
    let snapshot = f.store.snapshot(f.thread).unwrap();
    f.send(&Command::Withdraw {
        thread_id: f.thread,
        run_id: b,
        expected_revision: snapshot.queue_revision,
    });
    let snapshot = f.store.snapshot(f.thread).unwrap();
    f.send(&Command::ResumeQueue {
        thread_id: f.thread,
        expected_revision: snapshot.queue_revision,
    });
    assert_eq!(f.states(), [Stopped, Stopped, Queued]);
    assert!(f.claim().is_none());
}

#[test]
fn watch_checkpoint_is_scoped_and_commits_only_a_recheck_hint() {
    let mut f = Fixture::new();
    f.enqueue("A");
    let start = f.start("A");
    assert!(f.store.reserve_recheck(f.thread, start, 1000).unwrap());
    let scope = WatchScope {
        domain_id: f.store.domain_id(),
        worker_store_id: f.target.spec.worker_store_id,
        owner: "local".into(),
    };
    let revision = f.store.revision().unwrap();
    let other = WatchScope {
        worker_store_id: id(),
        owner: scope.owner.clone(),
        ..scope
    };
    f.store.record_watch(&other, 9, &[start]).unwrap();
    assert_eq!(f.store.watch_cursor(&scope).unwrap(), None);
    f.store.record_watch(&scope, 0, &[]).unwrap();
    assert_eq!(f.store.revision().unwrap(), revision);
    f.store.record_watch(&scope, 1, &[start]).unwrap();
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db")).unwrap();
    assert_eq!(f.store.watch_cursor(&scope).unwrap(), Some(1));
    assert_eq!(f.store.revision().unwrap(), revision + 1);
    let check = f.store.recheck(f.thread).unwrap().unwrap();
    assert_eq!((check.attempts, check.next_ms), (1, Some(0)));
    assert_eq!(f.store.active_start(f.thread).unwrap(), Some(start));
    assert!(f.store.record_watch(&scope, 0, &[]).is_err());
    assert!(
        f.store
            .watch_cursor(&WatchScope {
                domain_id: id(),
                owner: scope.owner.clone(),
                ..scope
            })
            .is_err()
    );
    assert_eq!(
        f.store
            .watch_cursor(&WatchScope {
                owner: "other".into(),
                ..scope
            })
            .unwrap(),
        None
    );
}

#[test]
fn probe_deadline_survives_restart_and_never_releases_or_replays() {
    let mut f = Fixture::new();
    let a = f.enqueue("A");
    let start = f.start("A");
    let thread = f.thread;
    assert!(f.store.reserve_recheck(thread, start, 1000).unwrap());
    assert!(!f.store.reserve_recheck(thread, start, 1249).unwrap());
    assert!(f.store.reserve_recheck(thread, start, 1250).unwrap());
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db")).unwrap();
    let wait = f.store.recheck(thread).unwrap().unwrap();
    assert_eq!(
        (wait.operation_id, wait.attempts, wait.next_ms),
        (start, 2, Some(1750))
    );
    let domain = f.store.domain_id();
    assert!(!f.store.expedite_recheck(domain, id()).unwrap());
    assert!(f.store.expedite_recheck(domain, start).unwrap());
    assert!(!f.store.expedite_recheck(domain, start).unwrap());
    assert!(f.store.reserve_recheck(thread, start, 1251).unwrap());
    let refreshed = f.store.recheck(thread).unwrap().unwrap();
    assert_eq!(
        (refreshed.attempts, refreshed.deadline_ms),
        (3, wait.deadline_ms)
    );
    assert!(
        !f.store
            .reserve_recheck(thread, start, wait.deadline_ms)
            .unwrap()
    );
    assert!(!f.store.expedite_recheck(domain, start).unwrap());
    let snapshot = f.store.snapshot(thread).unwrap();
    assert_eq!(snapshot.blocked_reason.as_deref(), Some("recheck_required"));
    assert!(f.claim().is_none());
    assert_eq!(f.states(), [Running]);
    let retry = |operation_id| Command::Recheck {
        thread_id: thread,
        operation_id,
        expected_revision: snapshot.queue_revision,
    };
    assert_eq!(f.send(&retry(id())).disposition, Disposition::Conflict);
    assert_eq!(f.send(&retry(start)).disposition, Disposition::Accepted);
    assert!(
        f.store
            .reserve_recheck(thread, start, wait.deadline_ms)
            .unwrap()
    );
    assert!(
        !f.store
            .reserve_recheck(thread, start, wait.deadline_ms * 2)
            .unwrap()
    );
    assert_eq!(f.send(&retry(start)).disposition, Disposition::Conflict);
    f.send(&Command::Stop {
        thread_id: thread,
        run_id: a,
    });
    assert!(f.store.recheck(thread).unwrap().is_none());
    assert!(f.store.pending_threads().unwrap()[0].cancel_due);
    assert!(
        matches!(f.claim(), Some(Dispatch::Cancel { target_start_id, .. }) if target_start_id == start)
    );
    assert!(
        f.store
            .reserve_recheck(thread, start, wait.deadline_ms * 2)
            .unwrap()
    );
    f.observe(start, id(), Some(StopReason::Cancelled), true, true);
    assert!(f.store.recheck(thread).unwrap().is_none());
}

#[test]
fn upgrading_a_legacy_queue_preserves_domain_and_rejects_stale_or_skipped_grants() -> Result<()> {
    let f = Fixture::new();
    let path = f.dir.path().join("legacy.db");
    let db = Connection::open(&path)?;
    db.execute_batch(include_str!("schema.sql"))?;
    let domain = id();
    let run = id();
    db.execute("INSERT INTO domain(singleton,id) VALUES(1,?)", [domain])?;
    db.execute(
        "INSERT INTO threads(id,spec) VALUES(?,?)",
        params![f.thread, serde_json::to_string(&f.target.spec)?],
    )?;
    db.execute(
        "INSERT INTO runs(id,thread_id,prompt,state) VALUES(?,?,'legacy','queued')",
        [run, f.thread],
    )?;
    drop(db);
    let mut store = TurnScheduler::open(&path)?;
    let scope = WatchScope {
        domain_id: domain,
        worker_store_id: f.target.spec.worker_store_id,
        owner: "alice".into(),
    };
    let mut grant = Delivery {
        domain_id: domain,
        runtime_id: store.runtime_id(),
        ..f.delivery()
    };
    store.begin_controlled_runtime(&scope, grant, false)?;
    store.finish_runtime()?;
    drop(store);
    #[cfg(unix)]
    {
        let clone = f.dir.path().join("clone.db");
        std::fs::copy(&path, &clone)?;
        assert!(TurnScheduler::open(&clone).is_err());
    }
    let mut store = TurnScheduler::open(&path)?;
    grant.runtime_id = store.runtime_id();
    assert!(store.begin_runtime(&scope).is_err());
    for generation in [6, 7, 9] {
        grant.control_generation = generation;
        assert!(
            store
                .begin_controlled_runtime(&scope, grant, false)
                .is_err()
        );
    }
    grant.control_generation = 8;
    store.begin_controlled_runtime(&scope, grant, false)?;
    assert_eq!(store.domain_id(), domain);
    let s = store.snapshot(f.thread)?;
    assert_eq!((s.runs[0].id, s.runs[0].state), (run, Queued));
    let stale = Delivery {
        control_generation: 7,
        ..grant
    };
    assert!(
        store
            .session_step(f.thread, &f.target.spec, stale, true)
            .is_err()
    );
    assert!(matches!(
        store.session_step(f.thread, &f.target.spec, grant, true)?,
        SessionStep::Open(_)
    ));
    Ok(())
}

#[test]
fn refuse_unrecognized_store_target_drift_and_partial_commit() {
    let mut f = Fixture::new();
    let file = f.dir.path().join("bad.db");
    std::fs::write(&file, b"not a scheduler").unwrap();
    assert!(TurnScheduler::open(&file).is_err());
    assert_eq!(std::fs::read(&file).unwrap(), b"not a scheduler");
    let a = f.enqueue("A");
    let mut drift = f.target.clone();
    drift.spec.context_fingerprint = "new grants".into();
    assert!(f.store.claim(f.thread, &drift, f.delivery(), true).is_err());
    let start = f.start("A");
    assert!(
        f.store
            .observe(f.store.domain_id(), &drift, start, Evidence::NotStarted)
            .is_err()
    );
    f.store.db.execute_batch("CREATE TEMP TRIGGER disk_full BEFORE INSERT ON commands BEGIN SELECT RAISE(ABORT,'disk full'); END;").unwrap();
    let cmd = Command::StopAndReplace {
        thread_id: f.thread,
        run_id: a,
        prompt: "B".into(),
    };
    let key = id();
    assert!(
        f.store
            .submit(f.store.domain_id(), "alice", key, &cmd)
            .is_err()
    );
    assert!(
        f.store
            .receipt(f.store.domain_id(), "alice", key)
            .unwrap()
            .is_none()
    );
    assert_eq!(f.states(), [Running]);
    assert!(
        f.store
            .claim(f.thread, &f.target, f.delivery(), true)
            .is_err()
    );
}
