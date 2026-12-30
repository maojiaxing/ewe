//! Cut power on either side of each SQLite commit, before the caller sees a response.
use super::*;

const CUT: &str = "EWE_TEST_TURN_COMMIT_CUT";
const EXIT: i32 = 83;

fn scope(store: &TurnScheduler, target: &Target) -> WatchScope {
    WatchScope {
        domain_id: store.domain_id(),
        worker_store_id: target.spec.worker_store_id,
        owner: "alice".into(),
    }
}

fn child(mut remaining: usize, after: bool) -> Result<()> {
    let mut f = Fixture::in_dir(tempfile::tempdir_in(".")?);
    let thread_id = f.thread;
    let key = id();
    let path = f.dir.path().join("scheduler.db");
    serde_json::to_writer(
        std::fs::File::create_new("fixture.json")?,
        &(path, thread_id, &f.target, key),
    )?;
    f.store.begin_runtime(&scope(&f.store, &f.target))?;
    let mut cut = move || {
        remaining -= 1;
        if remaining == 0 {
            std::process::exit(EXIT); // No destructor, rollback or clean shutdown.
        }
    };
    if after {
        f.store
            .db
            .wal_hook(Some(move |_: &mut rusqlite::hooks::Wal, _| {
                cut();
                Ok(())
            }))?;
    } else {
        f.store.db.commit_hook(Some(move || {
            cut();
            false
        }))?;
    }
    let run_id = f.enqueue("A"); // 1
    let start = f.start("A"); // 2–4: Open, bind, claim Start
    let turn = id();
    f.observe(start, turn, None, false, false); // 5
    f.send(&Command::PlanNextTurn {
        thread_id,
        run_id,
        after_turn_id: turn,
        prompt: "A2".into(),
    }); // 6
    f.enqueue("B"); // 7
    f.store.submit(
        f.store.domain_id(),
        "alice",
        key,
        &Command::Stop { thread_id, run_id },
    )?; // 8
    // The Session is already bound. Skip Fixture::claim's empty rotation INSERT
    // so both hooks count only the Cancel transaction at this cut.
    let cancel = f.store.claim(thread_id, &f.target, f.delivery(), true)?; // 9
    assert!(
        matches!(cancel, Some(Dispatch::Cancel { target_start_id, .. }) if target_start_id == start)
    );
    f.observe(start, turn, Some(StopReason::Cancelled), true, true); // 10
    anyhow::bail!("commit hook did not fire")
}

#[test]
fn restart_at_each_foreground_commit() -> Result<()> {
    if let Ok(cut) = std::env::var(CUT) {
        let (n, after) = serde_json::from_str(&cut)?;
        return child(n, after);
    }
    for n in 1..=10 {
        for after in [false, true] {
            let dir = tempfile::tempdir()?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "turn_scheduler::tests::crash::restart_at_each_foreground_commit",
                ])
                .current_dir(dir.path())
                .env(CUT, serde_json::to_string(&(n, after))?)
                .output()?;
            assert_eq!(
                output.status.code(),
                Some(EXIT),
                "{n}, after={after}: {output:?}"
            );
            let committed = if after { n } else { n - 1 };
            let (path, thread, target, key): (std::path::PathBuf, Uuid, Target, Uuid) =
                serde_json::from_slice(&std::fs::read(dir.path().join("fixture.json"))?)?;
            let mut store = TurnScheduler::open(&path)?;
            store.begin_runtime(&scope(&store, &target))?;
            let snap = store.snapshot(thread)?;
            assert_eq!(
                snap.runs.len(),
                usize::from(committed >= 1) + usize::from(committed >= 7)
            );
            if committed == 0 {
                continue;
            }
            let a = &snap.runs[0];
            assert_eq!(
                a.state,
                match committed {
                    1..=3 => Held,
                    4..=7 => Pausing,
                    8..=9 => Settling,
                    _ => Stopped,
                }
            );
            assert_eq!(a.turns.len(), usize::from(committed >= 4));
            assert_eq!(a.turn_id.is_some(), committed >= 5);
            assert_eq!(a.next_prompt.is_some(), (6..=7).contains(&committed));
            assert_eq!(a.cancel_id.is_some(), committed >= 8);
            assert_eq!(a.released, committed == 10);
            assert_eq!(
                store.receipt(store.domain_id(), "alice", key)?.is_some(),
                committed >= 8
            );
            if committed >= 7 {
                assert_eq!(snap.runs[1].state, Held);
            }
            if committed >= 3 {
                let delivery = Delivery {
                    domain_id: store.domain_id(),
                    runtime_id: store.runtime_id(),
                    control_generation: 8,
                    window_id: id(),
                };
                let step = store.claim(thread, &target, delivery, true)?;
                if committed == 8 {
                    assert!(
                        matches!(step, Some(Dispatch::Cancel { operation_id, target_start_id, .. })
                        if Some(operation_id) == a.cancel_id && Some(target_start_id) == a.start_id)
                    );
                    assert!(store.claim(thread, &target, delivery, true)?.is_none());
                } else {
                    assert!(step.is_none(), "unexpected replay at {n}, after={after}");
                }
                if let Some(cancel) = a.cancel_id {
                    let pending = store.pending_maintenance()?;
                    let probes: Vec<_> = pending
                        .iter()
                        .filter(|op| matches!(op.kind, MaintenanceKind::Cancel(_)))
                        .collect();
                    assert_eq!(probes.len(), 1);
                    assert!(probes[0].query);
                    assert_eq!(probes[0].operation_id, cancel);
                    assert!(
                        matches!(probes[0].kind, MaintenanceKind::Cancel(id) if Some(id) == a.start_id)
                    );
                }
            }
        }
    }
    Ok(())
}
