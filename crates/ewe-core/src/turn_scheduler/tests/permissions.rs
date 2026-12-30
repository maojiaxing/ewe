use super::*;
use PermissionDecision::{Allow, Deny};
use PermissionState::*;

fn request() -> PermissionRequest {
    PermissionRequest {
        id: id(),
        revision: "1".into(),
        expires_at_ms: unix_ms().unwrap() + 60_000,
        tool_summary: "Read metadata".into(),
    }
}

fn waiting(items: &[PermissionRequest]) -> (Fixture, PermissionKey) {
    let mut f = Fixture::new();
    f.enqueue("A");
    let start = f.start("A");
    let turn = id();
    f.observe(start, turn, None, false, true);
    f.store
        .sync_permissions(f.delivery(), start, turn, items)
        .unwrap();
    let mut snapshot = f.store.snapshot(f.thread).unwrap();
    assert_eq!(snapshot.runs[0].state, RunState::Waiting);
    assert!(snapshot.runs[0].waiting_for.is_some());
    let key = snapshot.permissions.remove(0).key;
    (f, key)
}

fn answer(thread_id: Uuid, key: &PermissionKey, decision: PermissionDecision) -> Command {
    Command::AnswerPermission {
        thread_id,
        key: key.clone(),
        decision,
    }
}

#[test]
fn only_the_exact_displayed_call_can_be_answered_once() -> Result<()> {
    let (mut f, key) = waiting(&[request()]);
    let domain = f.store.domain_id();
    let thread = f.thread;
    let queue = f.store.snapshot(thread)?.queue_revision;
    let cmd = answer(thread, &key, Allow);
    assert!(f.store.submit(id(), "alice", id(), &cmd).is_err());
    assert_eq!(
        f.send(&answer(id(), &key, Allow)).disposition,
        Disposition::Conflict
    );
    for field in 0..6 {
        let mut bad = key.clone();
        match field {
            0 => bad.run_id = id(),
            1 => bad.start_id = id(),
            2 => bad.turn_id = id(),
            3 => bad.permission_id = id(),
            4 => bad.permission_revision = "2".into(),
            _ => bad.control_generation = u64::MAX,
        }
        assert_eq!(
            f.send(&answer(thread, &bad, Allow)).disposition,
            Disposition::Conflict
        );
    }
    let receipt = f.send(&cmd);
    assert_eq!(receipt.disposition, Disposition::Accepted);
    assert_eq!(
        f.store.submit(domain, "alice", receipt.command_id, &cmd)?,
        receipt
    );
    let other = answer(thread, &key, Deny);
    assert_eq!(
        f.store.submit(domain, "bob", id(), &other)?.disposition,
        Disposition::Conflict
    );
    assert_eq!(
        f.store
            .submit(domain, "alice", receipt.command_id, &other)?
            .disposition,
        Disposition::Conflict
    );
    assert_eq!(f.store.snapshot(thread)?.queue_revision, queue);
    let op = f.store.awaiting_answer(key.start_id)?.unwrap();
    let claimed = f
        .store
        .claim_permission(f.delivery(), op, |t, subject, spec| {
            assert!(t == thread && subject == "alice" && spec == &f.target.spec);
            false
        })?;
    assert!(claimed.is_none());
    assert_eq!(f.store.snapshot(thread)?.permissions[0].state, Revoked);
    assert!(
        f.store
            .claim_permission(f.delivery(), op, |_, _, _| true)?
            .is_none()
    );
    Ok(())
}

#[test]
fn changed_expired_and_previous_generation_permissions_do_not_reopen() -> Result<()> {
    let mut items = [request(), request(), request()];
    let (mut f, key) = waiting(&items);
    let thread = f.thread;
    f.send(&answer(thread, &key, Allow));
    let op = f.store.awaiting_answer(key.start_id)?.unwrap();
    items[0].revision = "2".into();
    items[1].tool_summary = "Different arguments".into();
    f.store
        .sync_permissions(f.delivery(), key.start_id, key.turn_id, &items)?;
    assert!(
        f.store
            .claim_permission(f.delivery(), op, |_, _, _| true)?
            .is_none()
    );
    let permissions = f.store.snapshot(thread)?.permissions;
    assert_eq!(
        permissions.iter().map(|p| p.state).collect::<Vec<_>>(),
        [Revoked, Revoked, Pending, Pending]
    );
    assert_eq!(permissions[3].key.permission_revision, "2");
    f.send(&answer(thread, &permissions[3].key, Deny));
    let op = f.store.awaiting_answer(key.start_id)?.unwrap();
    let mut grant = f.delivery();
    grant.control_generation += 1;
    assert!(
        f.store
            .claim_permission(grant, op, |_, _, _| true)?
            .is_none()
    );
    assert!(f.store.expire_permissions(i64::MAX)?.is_none());
    f.store
        .sync_permissions(f.delivery(), key.start_id, key.turn_id, &items)?;
    assert_eq!(f.store.snapshot(thread)?.permissions[2].state, Expired);
    assert_eq!(
        f.send(&answer(thread, &permissions[2].key, Allow))
            .disposition,
        Disposition::Conflict
    );
    Ok(())
}

#[test]
fn unclaimed_answers_die_on_restart_and_claimed_answers_keep_independent_budgets() -> Result<()> {
    let items = [request(), request(), request(), request()];
    let (mut f, key) = waiting(&items);
    let domain = f.store.domain_id();
    let thread = f.thread;
    let permissions = f.store.snapshot(thread)?.permissions;
    let mut ops = Vec::new();
    for p in &permissions[..3] {
        assert_eq!(
            f.send(&answer(thread, &p.key, Deny)).disposition,
            Disposition::Accepted
        );
        let op = f.store.awaiting_answer(key.start_id)?.unwrap();
        if ops.len() < 2 {
            let reply = f
                .store
                .claim_permission(f.delivery(), op, |_, _, _| true)?
                .unwrap();
            assert_eq!(reply.decision, Deny);
            assert!(
                f.store
                    .claim_permission(f.delivery(), op, |_, _, _| true)?
                    .is_none()
            );
            assert!(f.store.reserve_recheck(thread, op, 1000)?);
        }
        ops.push(op);
    }
    assert!(f.store.reserve_recheck(thread, key.start_id, 1000)?);
    drop(f.store);
    f.store = TurnScheduler::open(&f.dir.path().join("scheduler.db"))?;
    f.store
        .sync_permissions(f.delivery(), key.start_id, key.turn_id, &items)?;
    let snapshot = f.store.snapshot(thread)?;
    assert_eq!(
        snapshot
            .permissions
            .iter()
            .map(|p| p.state)
            .collect::<Vec<_>>(),
        [Unconfirmed, Unconfirmed, Revoked, Revoked]
    );
    assert_eq!(snapshot.recheck.unwrap().operation_id, key.start_id);
    assert!(
        f.store
            .claim_permission(f.delivery(), ops[2], |_, _, _| true)?
            .is_none()
    );
    f.send(&Command::Stop {
        thread_id: thread,
        run_id: key.run_id,
    });
    assert!(matches!(f.claim(), Some(Dispatch::Cancel { .. })));
    f.observe(
        key.start_id,
        key.turn_id,
        Some(StopReason::Cancelled),
        true,
        true,
    );
    let probes = f.store.reply_probes()?;
    assert_eq!(probes.len(), 2);
    let check = probes[0].recheck.as_ref().unwrap();
    assert_eq!(check.attempts, 1);
    assert!(!f.store.reserve_recheck(thread, ops[0], check.deadline_ms)?);
    let snapshot = f.store.snapshot(thread)?;
    assert!(snapshot.blocked_reason.is_none());
    assert!(
        snapshot.permissions[0]
            .recheck
            .as_ref()
            .unwrap()
            .next_ms
            .is_none()
    );
    assert!(
        snapshot.permissions[1]
            .recheck
            .as_ref()
            .unwrap()
            .next_ms
            .is_some()
    );
    assert_eq!(
        f.send(&Command::Recheck {
            thread_id: thread,
            operation_id: ops[0],
            expected_revision: snapshot.queue_revision
        })
        .disposition,
        Disposition::Accepted
    );
    assert!(f.store.reserve_recheck(thread, ops[0], check.deadline_ms)?);
    assert!(
        f.store
            .record_reply(domain, ops[0], Some((items[0].id, Allow)))
            .is_err()
    );
    assert!(
        f.store
            .record_reply(domain, ops[0], Some((items[1].id, Deny)))
            .is_err()
    );
    f.store
        .record_reply(domain, ops[0], Some((items[0].id, Deny)))?;
    f.store.record_reply(domain, ops[1], None)?;
    assert!(f.store.reply_probes()?.is_empty());
    let snapshot = f.store.snapshot(thread)?;
    assert_eq!(snapshot.permissions[0].state, Denied);
    assert_eq!(snapshot.permissions[1].state, Rejected);
    assert_eq!(snapshot.runs[0].state, Stopped);
    Ok(())
}

#[test]
fn v3_upgrade_preserves_claimed_start_and_recheck() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("v3.db");
    let db = Connection::open(&path)?;
    db.execute_batch(include_str!("../schema.sql"))?;
    db.execute_batch(include_str!("../recovery.sql"))?;
    let (domain, thread, run, start) = (id(), id(), id(), id());
    db.execute("INSERT INTO domain(singleton,id) VALUES(1,?)", [domain])?;
    db.execute("INSERT INTO threads(id,spec) VALUES(?,'{}')", [thread])?;
    db.execute(
        "INSERT INTO runs(id,thread_id,prompt,state) VALUES(?,?,'A','running')",
        [run, thread],
    )?;
    db.execute(
        "INSERT INTO operations(id,run_id,kind,delivery) VALUES(?,?,'start','{}')",
        [start, run],
    )?;
    db.execute(
        "INSERT INTO rechecks VALUES(?,?,7,123,456)",
        [thread, start],
    )?;
    drop(db);
    let store = TurnScheduler::open(&path)?;
    assert_eq!(store.domain_id(), domain);
    let snapshot = store.snapshot(thread)?;
    assert_eq!(snapshot.runs[0].start_id, Some(start));
    let check = snapshot.recheck.unwrap();
    assert_eq!(
        (
            check.operation_id,
            check.attempts,
            check.next_ms,
            check.deadline_ms
        ),
        (start, 7, Some(123), 456)
    );
    assert!(!store.db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    Ok(())
}
