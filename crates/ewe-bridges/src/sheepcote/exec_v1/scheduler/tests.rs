use super::*;
use crate::sheepcote::exec_v1::fake::FakeWorker;
use ewe_core::turn_scheduler::{Command, RunState, SessionSpec, SessionStep, new_id};

#[test]
fn lost_start_response_and_cancel_before_delivery_never_replay_prompt() -> Result<()> {
    for cancel_first in [false, true] {
        let path = std::env::temp_dir().join(format!("ewe-scheduler-{}.db", new_id()?));
        let mut store = TurnScheduler::open(&path)?;
        let domain = store.domain_id();
        let spec = SessionSpec {
            machine_id: "local".into(),
            worker_store_id: new_id()?,
            profile_id: "test".into(),
            cwd: "/test".into(),
            context_fingerprint: "hard-read-only".into(),
            policy: Default::default(),
        };
        let target = Target {
            spec: spec.clone(),
            session_id: new_id()?,
            binding_generation: 1,
        };
        let delivery = Delivery {
            domain_id: domain,
            runtime_id: store.runtime_id(),
            control_generation: 7,
            window_id: new_id()?,
        };
        let mut worker = FakeWorker::new(
            Scope {
                domain_id: domain.to_string(),
                runtime_id: delivery.runtime_id.to_string(),
                machine_id: spec.machine_id.clone(),
                worker_store_id: spec.worker_store_id.to_string(),
                control_generation: "7".into(),
            },
            delivery.window_id.to_string(),
            Binding {
                session_id: target.session_id.to_string(),
                binding_generation: "1".into(),
            },
        );
        let caps = worker.capabilities.clone();
        let session = ManagedSession {
            target: &target,
            delivery,
            capabilities: &caps,
        };
        let thread = store
            .submit(
                domain,
                "user",
                new_id()?,
                &Command::CreateThread { spec: spec.clone() },
            )?
            .target_id;
        let submit = |prompt: &str| Command::Submit {
            thread_id: thread,
            prompt: prompt.into(),
            after_stop: None,
        };
        let run = store
            .submit(domain, "user", new_id()?, &submit("A"))?
            .target_id;
        let SessionStep::Open(open) = store.session_step(thread, &spec, delivery, true)? else {
            panic!()
        };
        store.record_open(domain, open, &spec, Ok((target.session_id, 1)))?;
        let mut missing = caps.clone();
        missing.features.retain(|s| s != "enforced_read_only");
        let restricted = ManagedSession {
            capabilities: &missing,
            ..session
        };
        assert!(restricted.claim(&mut store, thread, true).is_err());
        assert_eq!(store.snapshot(thread)?.runs[0].state, RunState::Queued);
        let a = session.claim(&mut store, thread, true)?.unwrap();
        let start_id = a.operation_id();
        if !cancel_first {
            // Drop the Start response. Its operation ID is the only recovery key.
            worker.call(a.clone()).unwrap();
            assert!(worker.prompt(start_id));
            assert!(session.claim(&mut store, thread, true)?.is_none());
        }
        let stop = store.submit(
            domain,
            "user",
            new_id()?,
            &Command::Stop {
                thread_id: thread,
                run_id: run,
            },
        )?;
        store.submit(
            domain,
            "user",
            new_id()?,
            &Command::Submit {
                thread_id: thread,
                prompt: "B".into(),
                after_stop: Some(stop.command_id),
            },
        )?;
        let cancel = restricted.claim(&mut store, thread, true)?.unwrap();
        let receipt = worker.call(cancel.clone()).unwrap();
        session.record(&mut store, &cancel, &receipt)?;
        let query = session.query(start_id.parse()?);
        if cancel_first {
            assert_eq!(
                worker.call(a.clone()).unwrap_err().reason,
                Reason::StartPrevented
            );
        } else {
            assert!(session.claim(&mut store, thread, true)?.is_none());
            worker.finish(start_id);
            let finished = worker.call(query.clone()).unwrap();
            session.record(&mut store, &query, &finished)?;
            assert_eq!(store.snapshot(thread)?.runs[0].state, RunState::Settling);
            assert!(session.claim(&mut store, thread, true)?.is_none());
            worker.release(start_id);
        }
        let result = worker.call(query.clone()).unwrap();
        session.record(&mut store, &query, &result)?;
        let b = session.claim(&mut store, thread, true)?.unwrap();
        let accepted = worker.call(b.clone()).unwrap();
        session.record(&mut store, &b, &accepted)?;
        assert!(worker.prompt(b.operation_id()));
        session.record(&mut store, &query, &result)?;
        assert!(session.claim(&mut store, thread, true)?.is_none());
        assert_eq!(worker.active.as_deref(), Some(b.operation_id()));
        assert_eq!(
            worker.prompt_texts,
            if cancel_first {
                vec!["B"]
            } else {
                vec!["A", "B"]
            }
        );
        assert_eq!(store.snapshot(thread)?.runs[0].state, RunState::Stopped);
        worker.finish(b.operation_id());
        worker.release(b.operation_id());
        drop(store);
        std::fs::remove_file(path)?;
    }
    Ok(())
}
