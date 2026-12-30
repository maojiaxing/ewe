use super::*;
use crate::sheepcote::exec_v1::runtime::AgentRuntime;
use ewe_core::turn_scheduler::Snapshot;
use tokio::time::timeout;

mod permissions;

#[tokio::test]
async fn single_slot_opens_and_starts_in_submission_order_under_backlog() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("ewe-single-slot-{}", id()));
    std::fs::create_dir(&dir)?;
    let mut store = TurnScheduler::open(&dir.join("scheduler.db"))?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let mut threads = Vec::new();
    for _ in 0..12 {
        threads.push(
            store
                .submit(
                    domain,
                    "user",
                    new_id()?,
                    &Command::CreateThread { spec: spec.clone() },
                )?
                .target_id,
        );
    }
    threads.reverse();
    for (i, &thread_id) in threads.iter().enumerate() {
        store.submit(
            domain,
            "user",
            new_id()?,
            &Command::Submit {
                thread_id,
                prompt: format!("root {i}"),
                after_stop: None,
            },
        )?;
    }
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(spec.clone()))?;
    let first = wait_for(&runtime, threads[0], |s| s.runs[0].turn_id.is_some()).await?;
    let start = first.runs[0].start_id.unwrap();
    let second = runtime.snapshot(threads[1]).await?;
    assert_eq!(second.blocked_reason.as_deref(), Some("worker_capacity"));
    assert!(second.runs[0].turns.is_empty());
    {
        let mut worker = server.worker.lock().unwrap();
        let key = start.to_string();
        assert!(worker.prompt(&key));
        worker.finish(&key);
        worker.release(&key);
        worker.binding.session_id = id();
    }
    runtime.operation_changed(domain, start).await?;
    let second = wait_for(&runtime, threads[1], |s| s.runs[0].turn_id.is_some()).await?;
    wait_for(&runtime, threads[0], |_| {
        server
            .worker
            .lock()
            .unwrap()
            .acknowledgements(&start.to_string())
            == 1
    })
    .await?;
    {
        let mut worker = server.worker.lock().unwrap();
        assert!(worker.prompt(&second.runs[0].start_id.unwrap().to_string()));
        assert_eq!(worker.prompt_texts, ["root 0", "root 1"]);
    }
    runtime.shutdown().await?;
    let calls = server.calls.lock().unwrap();
    assert_eq!(
        calls.iter().filter(|s| s.ends_with("session_open")).count(),
        2
    );
    assert_eq!(calls.iter().filter(|s| s.ends_with("start")).count(), 2);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn expired_plan_wait_requires_a_current_authorized_answer() -> anyhow::Result<()> {
    use ewe_core::turn_scheduler::{DecisionAnswer, Disposition, WaitSignal};
    let path = std::env::temp_dir().join(format!("ewe-wait-{}.db", id()));
    let mut store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let (thread_id, run_id) = open_for_start(&mut store, &control, &spec).await?;
    let authorized = Arc::new(AtomicBool::new(true));
    let grant = authorized.clone();
    let runtime = AgentRuntime::spawn(store, control, move |_, subject| {
        (subject.is_none() || (subject == Some("user") && grant.load(Ordering::SeqCst)))
            .then(|| spec.clone())
    })?;
    let s = wait_for(&runtime, thread_id, |s| s.runs[0].turn_id.is_some()).await?;
    let start = s.runs[0].start_id.unwrap();
    let after_turn_id = s.runs[0].turn_id.unwrap();
    let event_id = new_id()?;
    let plan = Command::PlanWait {
        thread_id,
        run_id,
        after_turn_id,
        prompt: "confirmed".into(),
        question: "Proceed?".into(),
        signal: Some(WaitSignal {
            event_id,
            deadline_ms: unix_ms()? + 500,
        }),
    };
    assert_eq!(
        runtime
            .submit(domain, "user", new_id()?, &plan)
            .await?
            .disposition,
        Disposition::Accepted
    );
    {
        let mut worker = server.worker.lock().unwrap();
        let key = start.to_string();
        assert!(worker.prompt(&key));
        worker.finish(&key);
        worker.release(&key);
    }
    runtime.operation_changed(domain, start).await?;
    let s = wait_for(&runtime, thread_id, |s| {
        s.runs[0].waiting_for == Some(RunWait::Decision { start_id: start })
    })
    .await?;
    assert!(
        !runtime
            .signal_wait(domain, thread_id, run_id, after_turn_id, event_id)
            .await?
    );
    let answer = Command::AnswerDecision {
        thread_id,
        run_id,
        after_turn_id,
        expected_revision: s.runs[0].control_revision,
        answer: DecisionAnswer::Confirm,
    };
    let key = new_id()?;
    assert!(runtime.submit(domain, "other", key, &answer).await.is_err());
    assert!(runtime.receipt(domain, "other", key).await?.is_none());
    let other_window = new_id()?;
    let (a, b) = tokio::join!(
        runtime.submit(domain, "user", key, &answer),
        runtime.submit(domain, "user", other_window, &answer)
    );
    let (a, b) = (a?, b?);
    let (receipt, loser) = if a.disposition == Disposition::Accepted {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(receipt.disposition, Disposition::Accepted);
    assert_eq!(loser.disposition, Disposition::Conflict);
    let key = receipt.command_id;
    let s = wait_for(&runtime, thread_id, |s| {
        s.runs[0].turns.len() == 2 && s.runs[0].turn_id.is_some()
    })
    .await?;
    authorized.store(false, Ordering::SeqCst);
    assert!(runtime.submit(domain, "user", key, &answer).await.is_err());
    authorized.store(true, Ordering::SeqCst);
    assert_eq!(runtime.submit(domain, "user", key, &answer).await?, receipt);
    assert_eq!(
        runtime
            .submit(domain, "user", new_id()?, &answer)
            .await?
            .disposition,
        Disposition::Conflict
    );
    {
        let mut worker = server.worker.lock().unwrap();
        assert!(worker.prompt(&s.runs[0].start_id.unwrap().to_string()));
        assert_eq!(worker.prompt_texts, ["A", "confirmed"]);
    }
    runtime.shutdown().await?;
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn lost_busy_receipt_is_queried_before_a_fresh_start() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-busy-{}.db", id()));
    let mut store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let (thread, _) = open_for_start(&mut store, &control, &spec).await?;
    server.worker.lock().unwrap().reject_start = Some(Reason::Capacity);
    server.lose_start.store(true, Ordering::SeqCst);
    server.release_response.notify_one();
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(spec.clone()))?;
    let snapshot = wait_for(&runtime, thread, |s| s.runs[0].turn_id.is_some()).await?;
    let turns = &snapshot.runs[0].turns;
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].resource_rejection, Some(Resource::Capacity));
    assert!(
        server
            .queries
            .lock()
            .unwrap()
            .contains(&turns[0].start_id.to_string())
    );
    assert_ne!(turns[0].start_id, turns[1].start_id);
    {
        let mut worker = server.worker.lock().unwrap();
        assert!(worker.prompt(&turns[1].start_id.to_string()));
        assert_eq!(worker.prompt_texts, ["A"]);
    }
    runtime.shutdown().await?;
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn stop_during_open_recovers_lost_close_cancel_and_ack_without_redelivery()
-> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-close-{}.db", id()));
    let store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    server.hold_open.store(true, Ordering::SeqCst);
    server.lose_cleanup.store(true, Ordering::SeqCst);
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let grant = spec.clone();
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(grant.clone()))?;
    let thread = runtime
        .submit(domain, "user", new_id()?, &Command::CreateThread { spec })
        .await?
        .target_id;
    let submit = |prompt: &str| Command::Submit {
        thread_id: thread,
        prompt: prompt.into(),
        after_stop: None,
    };
    let a = runtime
        .submit(domain, "user", new_id()?, &submit("A"))
        .await?
        .target_id;
    timeout(Duration::from_secs(3), server.opening.notified()).await?;
    let stop = |run_id| Command::Stop {
        thread_id: thread,
        run_id,
    };
    runtime.submit(domain, "user", new_id()?, &stop(a)).await?;
    let b = runtime
        .submit(domain, "user", new_id()?, &submit("B"))
        .await?
        .target_id;
    server.release_response.notify_one();
    let s = wait_for(&runtime, thread, |s| s.runs[1].turn_id.is_some()).await?;
    assert!(s.runs[0].turns.is_empty());
    let start = s.runs[1].start_id.unwrap();
    assert!(server.worker.lock().unwrap().prompt(&start.to_string()));
    runtime.submit(domain, "user", new_id()?, &stop(b)).await?;
    let s = wait_for(&runtime, thread, |s| {
        s.runs[1].cancel_id.is_some()
            && server
                .queries
                .lock()
                .unwrap()
                .contains(&s.runs[1].cancel_id.unwrap().to_string())
    })
    .await?;
    assert_eq!(s.runs[1].state, RunState::Settling);
    {
        let mut w = server.worker.lock().unwrap();
        w.finish(&start.to_string());
        w.release(&start.to_string());
    }
    runtime.operation_changed(domain, start).await?;
    // Two opens, close, cancel and Start. ACKs never require another ACK.
    wait_for(&runtime, thread, |s| {
        s.runs[1].state == RunState::Stopped
            && server
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.ends_with(".ack"))
                .count()
                == 5
    })
    .await?;
    runtime.shutdown().await?;
    let store = TurnScheduler::open(&path)?;
    assert!(store.pending_maintenance()?.is_empty());
    let calls = server.calls.lock().unwrap();
    let writes: Vec<_> = calls
        .iter()
        .map(|s| s.trim_start_matches("agent.exec."))
        .filter(|m| matches!(*m, "session_open" | "session_close" | "start" | "cancel"))
        .collect();
    assert_eq!(
        writes,
        [
            "session_open",
            "session_close",
            "session_open",
            "start",
            "cancel"
        ]
    );
    drop(store);
    std::fs::remove_file(path)?;
    Ok(())
}

pub(super) async fn wait_for(
    runtime: &AgentRuntime,
    thread: Uuid,
    done: impl Fn(&Snapshot) -> bool,
) -> anyhow::Result<Snapshot> {
    let mut revisions = runtime.subscribe();
    timeout(Duration::from_secs(4), async {
        loop {
            let snapshot = runtime.snapshot(thread).await?;
            if done(&snapshot) {
                return Ok(snapshot);
            }
            revisions.changed().await?;
        }
    })
    .await?
}

#[tokio::test]
async fn stop_overtakes_lost_start_then_restart_waits_for_release_and_authorization()
-> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-runtime-{}.db", id()));
    let store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    server.lose_start.store(true, Ordering::SeqCst);
    let (client, _peer) = connect(&server);
    let mut control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    control.deadlines.renew = Instant::now();
    let authorized = spec.clone();
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(authorized.clone()))?;
    let thread = runtime
        .submit(
            domain,
            "alice",
            new_id()?,
            &Command::CreateThread { spec: spec.clone() },
        )
        .await?
        .target_id;
    let submit = |text: &str, after_stop| Command::Submit {
        thread_id: thread,
        prompt: text.into(),
        after_stop,
    };
    let a = runtime
        .submit(domain, "alice", new_id()?, &submit("A", None))
        .await?
        .target_id;
    timeout(Duration::from_secs(2), server.started.notified()).await?;
    let start = runtime.snapshot(thread).await?.runs[0]
        .start_id
        .unwrap()
        .to_string();
    assert!(server.worker.lock().unwrap().prompt(&start));
    let stop = new_id()?;
    runtime
        .submit(
            domain,
            "alice",
            stop,
            &Command::Stop {
                thread_id: thread,
                run_id: a,
            },
        )
        .await?;
    let b = runtime
        .submit(domain, "alice", new_id()?, &submit("B", Some(stop)))
        .await?;
    timeout(Duration::from_secs(2), server.cancelled.notified()).await?;
    server.worker.lock().unwrap().finish(&start);
    server.wrong_access.store(true, Ordering::SeqCst);
    server.release_response.notify_one();
    let mismatch = wait_for(&runtime, thread, |s| {
        s.blocked_reason.as_deref() == Some("receipt_mismatch")
    })
    .await?;
    assert!(mismatch.runs[0].turn_id.is_none());
    assert!(mismatch.runs[1].start_id.is_none());
    server.wrong_access.store(false, Ordering::SeqCst);
    runtime.operation_changed(domain, start.parse()?).await?;
    let snapshot = wait_for(&runtime, thread, |s| s.runs[0].stop_reason.is_some()).await?;
    assert_eq!(snapshot.runs[0].state, RunState::Settling);
    assert!(!snapshot.runs[0].released);
    assert_eq!(snapshot.runs[1].state, RunState::Queued);
    runtime.shutdown().await?;

    let store = TurnScheduler::open(&path)?;
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let allowed = Arc::new(AtomicBool::new(false));
    let grant = allowed.clone();
    let runtime = AgentRuntime::spawn(store, control, move |_, _| {
        grant.load(Ordering::SeqCst).then(|| spec.clone())
    })?;
    assert_eq!(
        runtime.receipt(domain, "alice", b.command_id).await?,
        Some(b)
    );
    server.worker.lock().unwrap().release(&start);
    let snapshot = wait_for(&runtime, thread, |s| {
        s.blocked_reason.as_deref() == Some("authorization_changed")
    })
    .await?;
    assert_eq!(snapshot.runs[0].state, RunState::Stopped);
    assert!(snapshot.runs[1].start_id.is_none());
    allowed.store(true, Ordering::SeqCst);
    runtime.wake();
    let snapshot = wait_for(&runtime, thread, |s| s.runs[1].turn_id.is_some()).await?;
    let start = snapshot.runs[1].start_id.unwrap().to_string();
    {
        let mut worker = server.worker.lock().unwrap();
        assert!(worker.prompt(&start));
        assert_eq!(worker.prompt_texts, ["A", "B"]);
        worker.finish(&start);
        worker.release(&start);
    }
    runtime.operation_changed(domain, start.parse()?).await?;
    let snapshot = wait_for(&runtime, thread, |s| s.runs[1].state == RunState::Succeeded).await?;
    assert!(snapshot.recheck.is_none());
    runtime.shutdown().await?;
    let calls = server.calls.lock().unwrap();
    let count = |method: &str| calls.iter().filter(|s| s.as_str() == method).count();
    assert_eq!(count("agent.exec.control_renew"), 1);
    assert_eq!(count("agent.exec.control_release"), 2);
    assert_eq!(count("agent.exec.session_open"), 1);
    assert_eq!(count("agent.exec.start"), 2);
    assert_eq!(count("agent.exec.cancel"), 1);
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn successor_rechecks_grants_and_keeps_the_foreground_across_restart() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-turns-{}.db", id()));
    let store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let allowed = Arc::new(AtomicBool::new(true));
    let grant = allowed.clone();
    let authorized = spec.clone();
    let runtime = AgentRuntime::spawn(store, control, move |_, _| {
        grant.load(Ordering::SeqCst).then(|| authorized.clone())
    })?;
    let thread = runtime
        .submit(
            domain,
            "alice",
            new_id()?,
            &Command::CreateThread { spec: spec.clone() },
        )
        .await?
        .target_id;
    let submit = |text: &str| Command::Submit {
        thread_id: thread,
        prompt: text.into(),
        after_stop: None,
    };
    let run = runtime
        .submit(domain, "alice", new_id()?, &submit("A1"))
        .await?
        .target_id;
    runtime
        .submit(domain, "alice", new_id()?, &submit("B"))
        .await?;
    let snapshot = wait_for(&runtime, thread, |s| s.runs[0].turn_id.is_some()).await?;
    let first = &snapshot.runs[0].turns[0];
    let plan = Command::PlanNextTurn {
        thread_id: thread,
        run_id: run,
        after_turn_id: first.turn_id.unwrap(),
        prompt: "A2".into(),
    };
    let receipt = runtime.submit(domain, "alice", new_id()?, &plan).await?;
    let finish = |start: Uuid| {
        let id = start.to_string();
        let mut w = server.worker.lock().unwrap();
        assert!(w.prompt(&id));
        w.finish(&id);
        w.release(&id);
    };
    allowed.store(false, Ordering::SeqCst);
    finish(first.start_id);
    runtime.operation_changed(domain, first.start_id).await?;
    let blocked = wait_for(&runtime, thread, |s| {
        s.blocked_reason.as_deref() == Some("authorization_changed")
    })
    .await?;
    assert!(blocked.runs[0].turns[0].settled);
    assert_eq!(blocked.runs[0].state, RunState::Running);
    assert_eq!(blocked.runs[0].turns.len(), 1);
    assert_eq!(blocked.runs[1].state, RunState::Queued);
    runtime.shutdown().await?;

    let store = TurnScheduler::open(&path)?;
    let (client, _peer2) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(spec.clone()))?;
    let snapshot = wait_for(&runtime, thread, |s| {
        s.runs[0].turns.len() == 2 && s.runs[0].turn_id.is_some()
    })
    .await?;
    assert_eq!(
        runtime
            .submit(domain, "alice", receipt.command_id, &plan)
            .await?,
        receipt
    );
    let second = &snapshot.runs[0].turns[1];
    assert_ne!(first.turn_id, second.turn_id);
    assert_eq!(snapshot.runs[0].id, run);
    finish(second.start_id);
    runtime.operation_changed(domain, second.start_id).await?;
    let snapshot = wait_for(&runtime, thread, |s| s.runs[1].turn_id.is_some()).await?;
    assert_eq!(snapshot.runs[0].state, RunState::Succeeded);
    let b = snapshot.runs[1].start_id.unwrap();
    finish(b);
    runtime.operation_changed(domain, b).await?;
    wait_for(&runtime, thread, |s| s.runs[1].state == RunState::Succeeded).await?;
    runtime.shutdown().await?;
    assert_eq!(
        server.worker.lock().unwrap().prompt_texts,
        ["A1", "A2", "B"]
    );
    let calls = server.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|m| *m == "agent.exec.session_open")
            .count(),
        1
    );
    assert_eq!(calls.iter().filter(|m| *m == "agent.exec.start").count(), 3);
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn steer_cancels_by_start_with_superseded_and_waits_for_release() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-steer-{}.db", id()));
    let mut store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let (thread, run) = open_for_start(&mut store, &control, &spec).await?;
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(spec.clone()))?;
    let s = wait_for(&runtime, thread, |s| s.runs[0].turn_id.is_some()).await?;
    let first = s.runs[0].start_id.unwrap();
    let key = first.to_string();
    assert!(server.worker.lock().unwrap().prompt(&key));
    let rev = s.runs[0].control_revision;
    let steer = Command::Steer {
        thread_id: thread,
        run_id: run,
        expected_revision: rev,
        prompt: "instead".into(),
    };
    let r = runtime.submit(domain, "user", new_id()?, &steer).await?;
    assert_eq!(r.control_revision, Some(rev + 1));
    assert_eq!(
        runtime
            .submit(domain, "user", new_id()?, &steer)
            .await?
            .reason
            .as_deref(),
        Some("run_changed")
    );
    timeout(Duration::from_secs(2), server.cancelled.notified()).await?;
    {
        let mut w = server.worker.lock().unwrap();
        let e = &w.inspect()["execution"];
        assert_eq!(e["start_id"], key);
        assert_eq!(e["cancel_reason"], "superseded");
        w.finish(&key);
    }
    runtime.operation_changed(domain, first).await?;
    let s = wait_for(&runtime, thread, |s| s.runs[0].stop_reason.is_some()).await?;
    assert_eq!(s.runs[0].turns.len(), 1);
    assert!(!s.runs[0].released);
    server.worker.lock().unwrap().release(&key);
    runtime.operation_changed(domain, first).await?;
    let s = wait_for(&runtime, thread, |s| {
        s.runs[0].turns.len() == 2 && s.runs[0].turn_id.is_some()
    })
    .await?;
    assert_eq!(s.runs[0].id, run);
    let next = s.runs[0].start_id.unwrap();
    {
        let mut w = server.worker.lock().unwrap();
        assert!(w.prompt(&next.to_string()));
        assert_eq!(w.prompt_texts, ["A", "instead"]);
        w.finish(&next.to_string());
        w.release(&next.to_string());
    }
    runtime.operation_changed(domain, next).await?;
    wait_for(&runtime, thread, |s| s.runs[0].state == RunState::Succeeded).await?;
    runtime.shutdown().await?;
    assert_eq!(
        server
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.ends_with("cancel"))
            .count(),
        1
    );
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn pause_blocks_successor_until_resume_without_cancel() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-pause-{}.db", id()));
    let store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let authorized = spec.clone();
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(authorized.clone()))?;
    let thread = runtime
        .submit(
            domain,
            "alice",
            new_id()?,
            &Command::CreateThread { spec: spec.clone() },
        )
        .await?
        .target_id;
    let run = runtime
        .submit(
            domain,
            "alice",
            new_id()?,
            &Command::Submit {
                thread_id: thread,
                prompt: "A1".into(),
                after_stop: None,
            },
        )
        .await?
        .target_id;
    let first_snapshot = wait_for(&runtime, thread, |s| s.runs[0].turn_id.is_some()).await?;
    let first = &first_snapshot.runs[0].turns[0];
    let first_start = first.start_id;
    let first_turn = first.turn_id.unwrap();
    let planned = runtime
        .submit(
            domain,
            "alice",
            new_id()?,
            &Command::PlanNextTurn {
                thread_id: thread,
                run_id: run,
                after_turn_id: first_turn,
                prompt: "A2".into(),
            },
        )
        .await?;
    assert_eq!(
        planned.disposition,
        ewe_core::turn_scheduler::Disposition::Accepted
    );
    let before_pause = runtime.snapshot(thread).await?.runs[0].control_revision;
    let pause = runtime
        .submit(
            domain,
            "alice",
            new_id()?,
            &Command::Pause {
                thread_id: thread,
                run_id: run,
                expected_revision: before_pause,
            },
        )
        .await?;
    assert_eq!(
        pause.disposition,
        ewe_core::turn_scheduler::Disposition::Accepted
    );
    wait_for(&runtime, thread, |s| s.runs[0].state == RunState::Pausing).await?;

    {
        let mut worker = server.worker.lock().unwrap();
        assert!(worker.prompt(&first_start.to_string()));
        worker.finish(&first_start.to_string());
        worker.release(&first_start.to_string());
    }
    runtime.operation_changed(domain, first_start).await?;
    let paused = wait_for(&runtime, thread, |s| s.runs[0].state == RunState::Paused).await?;
    assert_eq!(paused.runs[0].turns.len(), 1);
    assert!(paused.runs[0].turns[0].cancel_id.is_none());
    assert_eq!(server.worker.lock().unwrap().prompt_texts, ["A1"]);
    assert!(
        !server
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "agent.exec.cancel")
    );

    let resume = runtime
        .submit(
            domain,
            "alice",
            new_id()?,
            &Command::Resume {
                thread_id: thread,
                run_id: run,
                expected_revision: paused.runs[0].control_revision,
            },
        )
        .await?;
    assert_eq!(
        resume.disposition,
        ewe_core::turn_scheduler::Disposition::Accepted
    );
    let running = wait_for(&runtime, thread, |s| s.runs[0].turns.len() == 2).await?;
    let second_start = running.runs[0].turns[1].start_id;
    {
        let mut worker = server.worker.lock().unwrap();
        assert!(worker.prompt(&second_start.to_string()));
        worker.finish(&second_start.to_string());
        worker.release(&second_start.to_string());
    }
    runtime.operation_changed(domain, second_start).await?;
    wait_for(&runtime, thread, |s| s.runs[0].state == RunState::Succeeded).await?;
    runtime.shutdown().await?;
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn control_loss_notifies_subscribers_and_stops_acceptance() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-disconnect-{}.db", id()));
    let store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client.clone(), "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let runtime = AgentRuntime::spawn(store, control, |_, _| None)?;
    let mut changes = runtime.subscribe();
    client.close();
    runtime.wake();
    timeout(Duration::from_secs(2), changes.wait_for(Option::is_none)).await??;
    let id = new_id()?;
    assert!(
        runtime
            .submit(domain, "alice", id, &Command::CreateThread { spec })
            .await
            .is_err()
    );
    assert!(runtime.receipt(domain, "alice", id).await?.is_none());
    assert!(runtime.shutdown().await.is_err());
    std::fs::remove_file(path)?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn dirty_restart_reconciles_start_across_storage_cuts() -> anyhow::Result<()> {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Cut {
        BeforeSend,
        Worker(StorageFault),
        BeforeRecord,
        AfterRecord,
    }
    for cut in [
        Cut::BeforeSend,
        Cut::Worker(StorageFault::BeforeWrite),
        Cut::Worker(StorageFault::AfterWrite),
        Cut::BeforeRecord,
        Cut::AfterRecord,
    ] {
        let dir = std::env::temp_dir().join(format!("ewe-start-cut-{}", id()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("scheduler.db");
        let mut store = TurnScheduler::open(&path)?;
        let domain = store.domain_id();
        let (spec, server) = fixture(domain);
        let (client, peer) = connect(&server);
        let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
            .await
            .unwrap();
        store.begin_controlled_runtime(&control.watch_scope().unwrap(), control.delivery, false)?;
        let (thread, _) = open_for_start(&mut store, &control, &spec).await?;
        store.submit(
            domain,
            "user",
            new_id()?,
            &Command::Submit {
                thread_id: thread,
                prompt: "B".into(),
                after_stop: None,
            },
        )?;
        let step = control.plan(&mut store, thread, &spec)?.unwrap();
        let start = store.active_start(thread)?.unwrap();
        let key = start.to_string();
        match cut {
            Cut::BeforeSend => drop(step),
            Cut::Worker(fault) => {
                *server.storage_fault.lock().unwrap() = Some(fault);
                let error = control.execute(step).await.err().expect("ambiguous Start");
                assert_eq!(error.reason, Reason::StorageUnavailable);
                assert_eq!(error.outcome, Outcome::Unknown);
                assert_eq!(error.operation_id.as_deref(), Some(key.as_str()));
            }
            Cut::BeforeRecord => {
                let decision = control.execute(step).await.unwrap();
                let moved = dir.with_extension("moved");
                std::fs::rename(&dir, &moved)?;
                assert!(control.record(&mut store, decision).is_err());
                std::fs::rename(moved, &dir)?;
            }
            Cut::AfterRecord => control.record(&mut store, control.execute(step).await.unwrap())?,
        }
        // Lose the controller without clearing the dirty marker.
        peer.close();
        drop(control);
        drop(store);
        let accepted = !matches!(
            cut,
            Cut::BeforeSend | Cut::Worker(StorageFault::BeforeWrite)
        );
        if accepted {
            let mut worker = server.worker.lock().unwrap();
            assert!(worker.prompt(&key));
            worker.interrupt(&key);
            worker.release(&key);
        }
        let store = TurnScheduler::open(&path)?;
        let prior = store.snapshot(thread)?;
        assert_eq!(prior.runs[0].turn_id.is_some(), cut == Cut::AfterRecord);
        assert!(!prior.runs[0].released);
        let (client, _peer) = connect(&server);
        let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
            .await
            .unwrap();
        let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(spec.clone()))?;
        let s = wait_for(&runtime, thread, |s| {
            s.blocked_reason.as_deref() == Some("effects_unknown")
                || s.runs[0].state == RunState::Failed
        })
        .await?;
        let a = &s.runs[0];
        assert_eq!(a.turns.len(), 1, "{cut:?}");
        assert_eq!(a.start_id, Some(start));
        assert_eq!(a.turn_id.is_some(), accepted);
        assert_eq!(a.released, accepted);
        assert_eq!(a.turns[0].settled, !accepted);
        if accepted {
            assert_eq!(a.stop_reason, Some(StopReason::Interrupted));
            assert_eq!(a.effects, Some(Effects::Unknown));
            assert_eq!(s.blocked_reason.as_deref(), Some("effects_unknown"));
        } else {
            assert!(a.stop_reason.is_none() && a.cancel_id.is_some());
        }
        assert_eq!(s.runs[1].state, RunState::Held);
        runtime.shutdown().await?;
        assert!(server.queries.lock().unwrap().contains(&key));
        let calls = server.calls.lock().unwrap();
        let count = |method: &str| calls.iter().filter(|s| s.as_str() == method).count();
        assert_eq!(
            count("agent.exec.start"),
            usize::from(cut != Cut::BeforeSend)
        );
        assert_eq!(count("agent.exec.cancel"), usize::from(!accepted));
        let worker = server.worker.lock().unwrap();
        assert_eq!(worker.prompt_texts.len(), usize::from(accepted));
        if accepted {
            assert_eq!(worker.acknowledgements(&key), 0);
        }
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn missing_start_needs_a_closed_window_and_a_worker_fence() -> anyhow::Result<()> {
    for case in ["renewed", "expired", "reacquired", "missing_session"] {
        let path = std::env::temp_dir().join(format!("ewe-window-{}.db", id()));
        let mut store = TurnScheduler::open(&path)?;
        let domain = store.domain_id();
        let (spec, server) = fixture(domain);
        let (client, _peer) = connect(&server);
        let mut control = Control::acquire(client, "local", "test", domain, store.runtime_id())
            .await
            .unwrap();
        let (thread, _) = open_for_start(&mut store, &control, &spec).await?;
        let old = control.delivery;
        let start_step = control.plan(&mut store, thread, &spec)?.unwrap();
        let start = store.active_start(thread)?.unwrap();
        if case == "missing_session" {
            // The Start reached the Worker but we lost its reply. Only inspection fails.
            drop(control.execute(start_step).await.unwrap());
            server.fail_inspect.store(true, Ordering::SeqCst);
        }
        control.renew().await.unwrap();
        let end = control.windows[&old.window_id];
        assert!(!control.window_closed(old, end - Duration::from_nanos(1)));
        assert!(control.window_closed(old, end));
        assert!(!control.window_closed(control.delivery, Instant::now()));
        let (client, _next_peer) = connect(&server);
        if case == "reacquired" {
            control.release().await.unwrap();
            drop(store);
            store = TurnScheduler::open(&path)?;
            control = Control::acquire(client, "local", "test", domain, store.runtime_id())
                .await
                .unwrap();
            assert!(control.window_closed(old, Instant::now()));
        } else if case != "renewed" {
            control.windows.insert(old.window_id, Instant::now());
        }
        let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(spec.clone()))?;
        let fence = matches!(case, "expired" | "reacquired");
        let s = wait_for(&runtime, thread, |s| match case {
            "renewed" => s.blocked_reason.as_deref() == Some("receipt_unknown"),
            "missing_session" => s.runs[0].turn_id.is_some(),
            _ => s.runs[0].state == RunState::Failed,
        })
        .await?;
        let t = &s.runs[0].turns[0];
        assert_eq!(t.start_id, start);
        assert_eq!(t.settled, fence);
        assert_eq!(t.cancel_id.is_some(), fence);
        assert!(!t.released && t.stop_reason.is_none());
        runtime.shutdown().await?;
        let calls = server.calls.lock().unwrap();
        assert_eq!(
            calls.iter().filter(|m| m.ends_with(".start")).count(),
            usize::from(case == "missing_session")
        );
        assert_eq!(
            calls.iter().filter(|m| m.ends_with(".cancel")).count(),
            usize::from(fence)
        );
        if case == "missing_session" {
            assert!(
                calls
                    .iter()
                    .filter(|m| m.ends_with(".inspect_session"))
                    .count()
                    >= 2
            );
        }
        let mut worker = server.worker.lock().unwrap();
        assert!(worker.prompt_texts.is_empty());
        if fence {
            assert!(t.turn_id.is_none());
            let scope = worker.scope.clone();
            let receipt = worker
                .call(Request::GetOperation(GetOperation {
                    scope,
                    operation_id: start.to_string(),
                }))
                .unwrap();
            assert!(matches!(
                receipt.status,
                Status::Prevented {
                    reason: Some(CancelReason::Timeout),
                    ..
                }
            ));
        }
        std::fs::remove_file(path)?;
    }
    Ok(())
}

#[tokio::test]
async fn review_rechecks_the_principal_even_for_a_duplicate_command() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-review-{}.db", id()));
    let mut store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let (thread_id, run_id) = open_for_start(&mut store, &control, &spec).await?;
    let allowed = Arc::new(AtomicBool::new(true));
    let grant = allowed.clone();
    let runtime = AgentRuntime::spawn(store, control, move |_, subject| {
        (subject.is_none() || (subject == Some("reviewer") && grant.load(Ordering::SeqCst)))
            .then(|| spec.clone())
    })?;
    let s = wait_for(&runtime, thread_id, |s| s.runs[0].turn_id.is_some()).await?;
    let start_id = s.runs[0].start_id.unwrap();
    let key = start_id.to_string();
    {
        let mut worker = server.worker.lock().unwrap();
        assert!(worker.prompt(&key));
        worker.interrupt(&key);
        worker.release(&key);
    }
    runtime.operation_changed(domain, start_id).await?;
    let s = wait_for(&runtime, thread_id, |s| {
        s.blocked_reason.as_deref() == Some("effects_unknown")
    })
    .await?;
    let command = Command::ReviewAndStop {
        thread_id,
        run_id,
        start_id,
        expected_revision: s.runs[0].control_revision,
        finding: Effects::None,
        evidence: "checked the workspace".into(),
    };
    let id = new_id()?;
    assert!(runtime.submit(domain, "other", id, &command).await.is_err());
    let receipt = runtime.submit(domain, "reviewer", id, &command).await?;
    assert_eq!(
        receipt.disposition,
        ewe_core::turn_scheduler::Disposition::Accepted
    );
    allowed.store(false, Ordering::SeqCst);
    assert!(
        runtime
            .submit(domain, "reviewer", id, &command)
            .await
            .is_err()
    );
    assert_eq!(
        runtime.snapshot(thread_id).await?.runs[0].state,
        RunState::Stopped
    );
    runtime.shutdown().await?;
    assert_eq!(server.worker.lock().unwrap().acknowledgements(&key), 0);
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn missing_capabilities_or_changed_grants_block_before_open() -> anyhow::Result<()> {
    use ewe_core::turn_scheduler::SessionAccess;
    for (case, reason) in [
        ("replay", "worker_unsupported"),
        ("workspace_exclusion", "worker_unsupported"),
        ("mcp", "mcp_unavailable"),
        ("context", "authorization_changed"),
        ("access", "authorization_changed"),
    ] {
        let path = std::env::temp_dir().join(format!("ewe-unsupported-{}.db", id()));
        let store = TurnScheduler::open(&path)?;
        let domain = store.domain_id();
        let (mut spec, server) = fixture(domain);
        if case != "replay" {
            spec.policy.access = SessionAccess::Workspace;
        }
        if case == "mcp" {
            spec.policy.mcp_names.push("probe".into());
        }
        let mut authorized = spec.clone();
        match case {
            "context" => authorized.context_fingerprint = "rotated".into(),
            "access" => authorized.policy.access = SessionAccess::ReadOnly,
            "mcp" => (),
            _ => server
                .worker
                .lock()
                .unwrap()
                .capabilities
                .features
                .retain(|f| f != case),
        }
        let (client, _peer) = connect(&server);
        let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
            .await
            .unwrap();
        let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(authorized.clone()))?;
        let thread = runtime
            .submit(domain, "alice", new_id()?, &Command::CreateThread { spec })
            .await?
            .target_id;
        runtime
            .submit(
                domain,
                "alice",
                new_id()?,
                &Command::Submit {
                    thread_id: thread,
                    prompt: "A".into(),
                    after_stop: None,
                },
            )
            .await?;
        let snapshot = wait_for(&runtime, thread, |s| s.blocked_reason.is_some()).await?;
        assert_eq!(snapshot.blocked_reason.as_deref(), Some(reason));
        assert_eq!(snapshot.runs[0].state, RunState::Queued);
        runtime.shutdown().await?;
        assert!(
            !server
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.ends_with("session_open") || s.ends_with("start"))
        );
        std::fs::remove_file(path)?;
    }
    Ok(())
}
