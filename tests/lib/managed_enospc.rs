//! Opt-in Linux I/O error injection, not a full filesystem test.
use super::*;
use std::path::{Path, PathBuf};

#[test]
#[ignore = "requires cc and dynamically linked pwrite64"]
fn submit_rollback_and_retry() -> Result<()> {
    run(Case::SubmitFull)
}

#[test]
#[ignore = "requires cc and dynamically linked pwrite64"]
fn stop_rollback_and_emergency_cancel() -> Result<()> {
    run(Case::StopFull)
}

#[test]
#[ignore = "requires cc and dynamically linked pwrite64"]
fn worker_cancel_preserves_local_stop() -> Result<()> {
    run(Case::WorkerFull)
}

#[test]
#[ignore = "requires cc and dynamically linked pwrite64"]
fn both_stores_leave_stop_unconfirmed() -> Result<()> {
    run(Case::BothFull)
}

pub(super) fn fixture(dir: &Path) -> Result<PathBuf> {
    fs::write(dir.join("fault.c"), include_bytes!("managed_enospc.c"))?;
    let status = process::Command::new("/usr/bin/cc")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("TMPDIR", dir)
        .current_dir(dir)
        .args([
            "-shared", "-fPIC", "-Wall", "-Werror", "fault.c", "-o", "fault.so", "-ldl",
        ])
        .status()?;
    ensure!(status.success(), "could not compile ENOSPC fixture");
    Ok(dir.join("fault.so"))
}

async fn fail_commit(
    runtime: &AgentRuntime,
    domain: Uuid,
    id: Uuid,
    command: &Command,
) -> Result<()> {
    // Match the command receipt inside the WAL frame, not the next driver write.
    fs::write("wal.arm", format!(r#""commandId":"{id}""#))?;
    let error = runtime
        .submit(domain, "user", id, command)
        .await
        .unwrap_err();
    ensure!(
        fs::exists("wal.hit")?,
        "target WAL frame was never rejected"
    );
    ensure!(
        error
            .chain()
            .any(|e| e.to_string().starts_with("Error code 13:")),
        "expected SQLITE_FULL: {error:#}"
    );
    assert!(runtime.receipt(domain, "user", id).await?.is_none());
    runtime.subscribe().wait_for(Option::is_none).await?;
    Ok(())
}

pub(super) async fn admission(
    worker: &Sheepcote,
    runtime: AgentRuntime,
    spec: &SessionSpec,
    thread: Uuid,
    id: Uuid,
    draft: &Command,
) -> Result<(TurnScheduler, Control)> {
    let before = runtime.snapshot(thread).await?;
    let domain = before.domain_id;
    fail_commit(&runtime, domain, id, draft).await?;
    assert!(runtime.submit(domain, "user", id, draft).await.is_err());
    assert!(runtime.shutdown().await.is_err());
    fs::remove_file("wal.hit")?;
    let (store, control) = reopen(worker, spec, domain).await?;
    assert!(store.receipt(domain, "user", id)?.is_none());
    let after = store.snapshot(thread)?;
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.queue_revision, before.queue_revision);
    assert!(after.runs.is_empty() && store.active_start(thread)?.is_none());
    assert!(store.pending_threads()?.is_empty());
    assert!(
        inventory(worker, control_scope(&store, spec, "2"))
            .await?
            .is_empty()
    );
    assert!(!fs::exists("trace")?);
    Ok((store, control))
}

pub(super) async fn fail_stop(
    runtime: &AgentRuntime,
    running: &Snapshot,
    id: Uuid,
    stop: &Command,
) -> Result<()> {
    let domain = running.domain_id;
    let thread = running.thread_id;
    let a = &running.runs[0];
    let start = a.start_id.unwrap();
    fail_commit(runtime, domain, id, stop).await?;
    let denied = runtime
        .emergency_stop(domain, "other", thread, a.id, start)
        .await
        .unwrap_err();
    assert_eq!(denied.to_string(), "emergency stop not authorized");
    assert!(
        runtime
            .emergency_stop(domain, "user", thread, a.id, new_id()?)
            .await
            .is_err()
    );
    Ok(())
}

pub(super) async fn worker_cancel(
    worker: &Arc<Sheepcote>,
    (mut child, case): (Child, Case),
    mut store: TurnScheduler,
    control: Control,
    thread: Uuid,
    spec: &SessionSpec,
    spawn: impl Fn(TurnScheduler, Control) -> Result<AgentRuntime>,
) -> Result<()> {
    let domain = store.domain_id();
    let previous = store.runtime_id();
    let both = case == Case::BothFull;
    if !both {
        // Drive this grant manually so the correlated Cancel error is observable.
        store.begin_runtime(&WatchScope {
            domain_id: domain,
            worker_store_id: spec.worker_store_id,
            owner: "default".into(),
        })?;
    }
    let submit = |text: &str| Command::Submit {
        thread_id: thread,
        prompt: text.into(),
        after_stop: None,
    };
    let a = store.submit(domain, "user", new_id()?, &submit("A"))?;
    assert_eq!(a.disposition, Disposition::Accepted);
    for _ in ["open", "start"] {
        let step = control.plan(&mut store, thread, spec)?.unwrap();
        control.record(&mut store, control.execute(step).await.unwrap())?;
    }
    let running = store.snapshot(thread)?;
    assert_eq!(running.runs[0].id, a.target_id);
    assert_eq!(running.runs[0].state, RunState::Running);
    let start = running.runs[0].start_id.unwrap();
    let turn = running.runs[0].turn_id.unwrap();
    let scope = control_scope(&store, spec, "1");
    loop {
        let op = worker
            .rpc_call(
                "agent.exec.get_operation",
                json!({"scope":scope, "operation_id":start}),
            )
            .await?;
        assert_eq!(op["operation_id"], start.to_string());
        assert_eq!(op["status"], "accepted");
        let state = &op["execution"];
        assert_eq!(state["turn_id"], turn.to_string());
        assert_eq!(state["released"], false);
        assert_eq!(state["cancel_requested"], false);
        if state["input_ack"] == true {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let plan = Command::PlanNextTurn {
        thread_id: thread,
        run_id: a.target_id,
        after_turn_id: turn,
        prompt: "A2".into(),
    };
    assert_eq!(
        store.submit(domain, "user", new_id()?, &plan)?.disposition,
        Disposition::Accepted
    );
    let b = store.submit(domain, "user", new_id()?, &submit("B"))?;
    assert_eq!(b.disposition, Disposition::Accepted);
    let stop = Command::Stop {
        thread_id: thread,
        run_id: a.target_id,
    };
    let id = new_id()?;
    // Only the new Cancel receipt carries this target field, not the Start.
    fs::write("redb.arm", format!(r#""target_start_id":"{start}""#))?;
    let (receipt, cancel) = if both {
        let runtime = spawn(store, control)?;
        fail_stop(&runtime, &running, id, &stop).await?;
        assert!(!fs::exists("redb.hit")?);
        let error = runtime
            .emergency_stop(domain, "user", thread, a.target_id, start)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "emergency stop unconfirmed; reconcile before resuming"
        );
        assert!(fs::exists("redb.hit")?, "emergency Cancel did not hit redb");
        assert!(!runtime.snapshot(thread).await?.runs[0].released);
        assert!(runtime.shutdown().await.is_err());
        fs::remove_file("wal.hit")?;
        (None, None)
    } else {
        let receipt = store.submit(domain, "user", id, &stop)?;
        assert_eq!(receipt.disposition, Disposition::Accepted);
        let cancel = store.snapshot(thread)?.runs[0].cancel_id.unwrap();
        let step = control.plan(&mut store, thread, spec)?.unwrap();
        let error = control
            .execute(step)
            .await
            .err()
            .context("Cancel unexpectedly committed")?;
        assert!(fs::exists("redb.hit")?, "ordinary Cancel did not hit redb");
        assert_eq!(error.reason, Reason::StorageUnavailable);
        assert_eq!(error.outcome, Outcome::Unknown);
        assert_eq!(error.operation_id, Some(cancel.to_string()));
        assert_eq!(error.target_start_id, Some(start.to_string()));
        drop(control);
        drop(store);
        (Some(receipt), Some(cancel))
    };
    // redb refuses subsequent I/O after an error. Reopen it in a new Worker.
    let ready = kill_first(worker, &mut child).await?;
    verify_trace(case)?;
    fs::remove_file("redb.hit")?;
    restart_worker(worker, ready).await?;
    let (store, control) = reopen(worker, spec, domain).await?;
    assert_ne!(store.runtime_id(), previous);
    assert_eq!(store.receipt(domain, "user", id)?, receipt);
    let prior = store.snapshot(thread)?;
    assert_eq!(prior.runs[0].cancel_id, cancel);
    assert_eq!(prior.runs[0].stopping, !both);
    assert!(!prior.runs[0].released);
    assert_eq!(prior.runs[0].next_prompt.as_deref(), both.then_some("A2"));
    assert_eq!(
        prior.runs[1].state,
        if both {
            RunState::Queued
        } else {
            RunState::Held
        }
    );
    let current = control_scope(&store, spec, "2");
    let items = inventory(worker, current.clone()).await?;
    assert!(
        !items
            .iter()
            .any(|r| r["value"]["target_start_id"] == start.to_string()
                || cancel.is_some_and(|id| r["operation_id"] == id.to_string()))
    );
    let op = items
        .iter()
        .find(|r| r["operation_id"] == start.to_string())
        .context("lost Start")?;
    assert_eq!(op["status"], "accepted");
    let state = &op["execution"];
    assert_eq!(state["start_id"], start.to_string());
    assert_eq!(state["turn_id"], turn.to_string());
    assert_eq!(state["input_ack"], true);
    assert_eq!(state["cancel_requested"], false);
    assert!(state["cancel_reason"].is_null());
    assert_eq!(state["stop_reason"], "interrupted");
    assert_eq!(state["released"], true);
    assert_eq!(state["effects"], "unknown");
    let runtime = spawn(store, control)?;
    assert_eq!(
        runtime
            .submit(domain, "user", a.command_id, &submit("A"))
            .await?,
        a
    );
    let done = wait_for(&runtime, thread, 0, |r, _| r.released).await?;
    let [run, queued] = done.runs.as_slice() else {
        anyhow::bail!("unexpected replay")
    };
    assert_eq!(run.id, a.target_id);
    assert_eq!(run.start_id, Some(start));
    assert_eq!(run.turn_id, Some(turn));
    assert_eq!(run.cancel_id, cancel);
    assert_eq!(run.stopping, !both);
    assert!(run.next_prompt.is_none() && run.turns.len() == 1);
    check_interrupted(worker, current, &done, start).await?;
    assert_eq!(queued.id, b.target_id);
    assert_eq!(queued.state, RunState::Held);
    assert!(queued.turns.is_empty() && queued.start_id.is_none());
    runtime.shutdown().await
}
