use super::*;
use PermissionDecision::{Allow, Deny};
use ewe_core::turn_scheduler::{Disposition as CommandResult, PermissionKey, PermissionState::*};

struct Waiting {
    path: std::path::PathBuf,
    server: Arc<Server>,
    _peer: SessionHandle,
    runtime: AgentRuntime,
    domain: Uuid,
    thread: Uuid,
    key: PermissionKey,
}

async fn waiting() -> anyhow::Result<Waiting> {
    let path = std::env::temp_dir().join(format!("ewe-approval-{}.db", id()));
    let store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let authorized = spec.clone();
    let grants = server.clone();
    let runtime = AgentRuntime::spawn(store, control, move |_, subject| {
        (subject.is_none()
            || (subject == Some("alice") && grants.allow_answers.load(Ordering::SeqCst)))
        .then(|| authorized.clone())
    })?;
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
    let snapshot = wait_for(&runtime, thread, |s| s.runs[0].turn_id.is_some()).await?;
    let start = snapshot.runs[0].start_id.unwrap();
    {
        let mut worker = server.worker.lock().unwrap();
        assert!(worker.prompt(&start.to_string()));
        worker.ask(&id(), "1");
        worker.ask(&id(), "4");
    }
    runtime.operation_changed(domain, start).await?;
    let snapshot = wait_for(&runtime, thread, |s| s.permissions.len() == 2).await?;
    assert_eq!(snapshot.runs[0].state, RunState::Waiting);
    assert!(snapshot.runs[0].waiting_for.is_some());
    assert!(
        snapshot
            .permissions
            .iter()
            .all(|p| p.state == Pending && p.decision.is_none())
    );
    let key = snapshot.permissions.into_iter().next().unwrap().key;
    Ok(Waiting {
        path,
        server,
        _peer: peer,
        runtime,
        domain,
        thread,
        key,
    })
}

fn answer(thread_id: Uuid, key: &PermissionKey, decision: PermissionDecision) -> Command {
    Command::AnswerPermission {
        thread_id,
        key: key.clone(),
        decision,
    }
}

fn replies(server: &Server) -> usize {
    server
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m.as_str() == "agent.exec.permission_reply")
        .count()
}

#[tokio::test]
async fn stop_overtakes_approval_inspection_and_a_late_snapshot_cannot_reopen_it()
-> anyhow::Result<()> {
    let Waiting {
        path,
        server,
        runtime,
        domain,
        thread,
        key,
        _peer,
    } = waiting().await?;
    server.hold_inspect.store(true, Ordering::SeqCst);
    let cmd = answer(thread, &key, Allow);
    let accepted = runtime.submit(domain, "alice", new_id()?, &cmd).await?;
    assert_eq!(accepted.disposition, CommandResult::Accepted);
    timeout(Duration::from_secs(2), server.inspecting.notified()).await?;
    runtime
        .submit(
            domain,
            "alice",
            new_id()?,
            &Command::Stop {
                thread_id: thread,
                run_id: key.run_id,
            },
        )
        .await?;
    timeout(Duration::from_secs(2), server.cancelled.notified()).await?;
    assert!(
        runtime
            .snapshot(thread)
            .await?
            .permissions
            .iter()
            .all(|p| p.state == Revoked)
    );
    server.release_response.notify_one();
    let start = key.start_id.to_string();
    {
        let mut w = server.worker.lock().unwrap();
        w.finish(&start);
        w.release(&start);
    }
    runtime.operation_changed(domain, key.start_id).await?;
    let snapshot = wait_for(&runtime, thread, |s| s.runs[0].state == RunState::Stopped).await?;
    assert!(snapshot.permissions.iter().all(|p| p.state == Revoked));
    assert_eq!(
        runtime
            .submit(domain, "alice", new_id()?, &cmd)
            .await?
            .disposition,
        CommandResult::Conflict
    );
    assert_eq!(replies(&server), 0);
    runtime.shutdown().await?;
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn competing_windows_lost_reply_and_stop_reconcile_the_original_operation_after_restart()
-> anyhow::Result<()> {
    let Waiting {
        path,
        server,
        runtime,
        domain,
        thread,
        key,
        _peer,
    } = waiting().await?;
    server.lose_reply.store(true, Ordering::SeqCst);
    let approve = answer(thread, &key, Allow);
    let reject = answer(thread, &key, Deny);
    let (first, second) = tokio::join!(
        runtime.submit(domain, "alice", new_id()?, &approve),
        runtime.submit(domain, "alice", new_id()?, &reject),
    );
    let (first, second) = (first?, second?);
    let (winner, loser, cmd, expected) = if first.disposition == CommandResult::Accepted {
        (first, second, approve, Allowed)
    } else {
        (second, first, reject, Denied)
    };
    assert_eq!(winner.disposition, CommandResult::Accepted);
    assert_eq!(loser.disposition, CommandResult::Conflict);
    assert_eq!(
        runtime
            .submit(domain, "alice", winner.command_id, &cmd)
            .await?,
        winner
    );
    timeout(Duration::from_secs(2), server.replying.notified()).await?;
    let snapshot = runtime.snapshot(thread).await?;
    assert_eq!(snapshot.permissions[0].state, Unconfirmed);
    let operation = snapshot.permissions[0].operation_id.unwrap();
    runtime
        .submit(
            domain,
            "alice",
            new_id()?,
            &Command::Stop {
                thread_id: thread,
                run_id: key.run_id,
            },
        )
        .await?;
    timeout(Duration::from_secs(2), server.cancelled.notified()).await?;
    let start = key.start_id.to_string();
    {
        let mut w = server.worker.lock().unwrap();
        w.finish(&start);
        w.release(&start);
    }
    runtime.operation_changed(domain, key.start_id).await?;
    let snapshot = wait_for(&runtime, thread, |s| s.runs[0].state == RunState::Stopped).await?;
    assert_eq!(snapshot.permissions[0].state, Unconfirmed);
    assert_eq!(snapshot.permissions[1].state, Revoked);
    let (drained, _) =
        tokio::join!(biased; runtime.shutdown(), async { server.release_response.notify_one() });
    drained?;
    assert!(
        !server
            .queries
            .lock()
            .unwrap()
            .contains(&operation.to_string())
    );

    let store = TurnScheduler::open(&path)?;
    let (client, _peer2) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    assert_ne!(control.delivery.control_generation, key.control_generation);
    let runtime = AgentRuntime::spawn(store, control, |_, _| None)?;
    let snapshot = wait_for(&runtime, thread, |s| s.permissions[0].state == expected).await?;
    assert_eq!(snapshot.runs[0].state, RunState::Stopped);
    assert!(snapshot.permissions[0].recheck.is_none());
    assert_eq!(
        runtime.receipt(domain, "alice", winner.command_id).await?,
        Some(winner)
    );
    runtime.shutdown().await?;
    assert_eq!(
        server
            .queries
            .lock()
            .unwrap()
            .iter()
            .filter(|id| **id == operation.to_string())
            .count(),
        1
    );
    assert_eq!(replies(&server), 1);
    assert_eq!(server.worker.lock().unwrap().prompt_texts, ["A"]);
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn reinspection_and_subject_authorization_gate_each_tool() -> anyhow::Result<()> {
    let Waiting {
        path,
        server,
        runtime,
        domain,
        thread,
        key,
        _peer,
    } = waiting().await?;
    server.worker.lock().unwrap().pending[0].revision = "invalid".into();
    runtime
        .submit(domain, "alice", new_id()?, &answer(thread, &key, Allow))
        .await?;
    wait_for(&runtime, thread, |s| {
        s.blocked_reason.as_deref() == Some("receipt_unknown")
    })
    .await?;
    assert_eq!(replies(&server), 0);
    server.worker.lock().unwrap().pending[0].revision = "2".into();
    runtime.operation_changed(domain, key.start_id).await?;
    let snapshot = wait_for(&runtime, thread, |s| s.permissions.len() == 3).await?;
    assert_eq!(snapshot.permissions[0].state, Revoked);
    assert_eq!(snapshot.permissions[2].key.permission_revision, "2");
    let cmd = answer(thread, &snapshot.permissions[1].key, Allow);
    let command_id = new_id()?;
    assert!(
        runtime
            .submit(domain, "other", command_id, &cmd)
            .await
            .is_err()
    );
    assert!(
        runtime
            .receipt(domain, "other", command_id)
            .await?
            .is_none()
    );
    server.hold_inspect.store(true, Ordering::SeqCst);
    runtime.submit(domain, "alice", command_id, &cmd).await?;
    timeout(Duration::from_secs(2), server.inspecting.notified()).await?;
    server.allow_answers.store(false, Ordering::SeqCst);
    assert!(
        runtime
            .submit(domain, "alice", command_id, &cmd)
            .await
            .is_err()
    );
    server.release_response.notify_one();
    wait_for(&runtime, thread, |s| s.permissions[1].state == Revoked).await?;
    server.allow_answers.store(true, Ordering::SeqCst);
    assert_eq!(replies(&server), 0);
    runtime
        .submit(
            domain,
            "alice",
            new_id()?,
            &answer(thread, &snapshot.permissions[2].key, Deny),
        )
        .await?;
    wait_for(&runtime, thread, |s| s.permissions[2].state == Denied).await?;
    assert_eq!(replies(&server), 1);
    assert_eq!(server.worker.lock().unwrap().pending.len(), 1);
    runtime.shutdown().await?;
    std::fs::remove_file(path)?;
    Ok(())
}
