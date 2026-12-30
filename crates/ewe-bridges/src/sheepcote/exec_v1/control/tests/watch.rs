use super::*;
use crate::sheepcote::exec_v1::runtime::AgentRuntime;
use runtime::wait_for;
use sheepcote_proto::{
    frame::{ClosePayload, Frame, FrameKind},
    rpc::{ErrorKind, RpcError},
};
use std::collections::VecDeque;
use tokio::{sync::mpsc, time::timeout};

#[derive(Default)]
pub(super) struct Watches {
    pages: Mutex<VecDeque<(Option<String>, Value)>>,
    gap: AtomicBool,
    lose_reply: AtomicBool,
    opened: Mutex<VecDeque<(String, u32, mpsc::Receiver<Frame>)>>,
    ready: Notify,
}

impl Watches {
    pub(super) fn respond(&self, session: SessionHandle, req: RpcRequest) -> RpcResponse {
        let p = req.params;
        if req.method.ends_with("list_unsettled") {
            let (token, page) = self
                .pages
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| (None, json!({"items":[],"snapshot_cursor":"0"})));
            assert_eq!(p["page_token"], json!(token));
            return RpcResponse::ok(req.id, page);
        }
        if self.gap.swap(false, Ordering::SeqCst) {
            return RpcResponse::err(
                Some(req.id),
                RpcError::from_kind(ErrorKind::Conflict, "gap")
                    .with_details(json!({"reason":"cursor_gap","outcome":"unknown"})),
            );
        }
        let channel = session.alloc_channel();
        let rx = session.register_channel(channel, 1);
        self.opened.lock().unwrap().push_back((
            p["after_cursor"].as_str().unwrap().into(),
            channel,
            rx,
        ));
        self.ready.notify_one();
        if self.lose_reply.load(Ordering::SeqCst) {
            return RpcResponse::ok(req.id, Value::Null);
        }
        RpcResponse::ok(req.id, json!({"channel":channel}))
    }

    fn inventory(&self, cursor: u64, items: Vec<Value>) {
        self.pages.lock().unwrap().push_back((
            None,
            json!({"items":items,"snapshot_cursor":cursor.to_string()}),
        ));
    }

    async fn next(&self, after: u64) -> (u32, mpsc::Receiver<Frame>) {
        timeout(Duration::from_secs(4), async {
            loop {
                if let Some((cursor, channel, rx)) = self.opened.lock().unwrap().pop_front() {
                    assert_eq!(cursor, after.to_string());
                    return (channel, rx);
                }
                self.ready.notified().await;
            }
        })
        .await
        .expect("watch handshake")
    }
}

fn event(scope: &Scope, cursor: u64, execution: &Value) -> Vec<u8> {
    serde_json::to_vec(
        &json!({"worker_store_id":scope.worker_store_id,"domain_id":scope.domain_id,
        "cursor":cursor.to_string(),"kind":"execution_released","payload":execution}),
    )
    .unwrap()
}

#[tokio::test]
async fn fixed_pages_and_scoped_contiguous_replay() -> anyhow::Result<()> {
    let domain = new_id()?;
    let (_, server) = fixture(domain);
    let (client, peer) = connect(&server);
    let control = Control::acquire(client.clone(), "local", "test", domain, new_id()?)
        .await
        .unwrap();
    let scope = control.watch_scope().unwrap();
    let start = new_id()?;
    let first = json!({"items":[],"snapshot_cursor":"4","next_page_token":"p2"});
    let last = json!({"items":[{"status":"prevented","operation_id":start,"value":{"start_id":start}}],"snapshot_cursor":"4"});
    server.watches.pages.lock().unwrap().extend([
        (None, first.clone()),
        (Some("p2".into()), json!({"items":[],"snapshot_cursor":"5"})),
        (None, first),
        (Some("p2".into()), last),
    ]);
    assert!(matches!(
        control.watch(None, false).await,
        Err(Reason::CursorGap)
    ));
    let mut stream = control.watch(None, false).await.unwrap();
    assert_eq!(stream.snapshot.take().unwrap().operations, [start]);
    let (ch, mut inbound) = server.watches.next(4).await;
    let execution = json!({"start_id":start,"turn_id":id(),"binding":server.worker.lock().unwrap().binding,
        "phase":"finished","stop_reason":"completed","cancel_requested":false,"released":true,"effects":"none","last_seq":"1"});
    for cursor in [5, 5, 3, 7] {
        assert!(peer.send_frame(Frame::data(ch, event(&control.scope, cursor, &execution))));
    }
    assert_eq!(stream.next(&scope).await, Ok(Some(start)));
    assert_eq!(stream.next(&scope).await, Ok(None));
    assert_eq!(stream.next(&scope).await, Ok(None));
    assert_eq!(stream.next(&scope).await, Err(Reason::CursorGap));
    assert_eq!(stream.cursor, 5);
    drop(stream);
    assert_eq!(
        timeout(Duration::from_secs(2), inbound.recv())
            .await?
            .unwrap()
            .kind,
        FrameKind::Close
    );
    assert!(!client.scheduler().open_channel_ids().contains(&ch));
    let mut stream = control.watch(Some(5), false).await.unwrap();
    let (ch, _) = server.watches.next(5).await;
    let mut other = control.scope.clone();
    other.domain_id = id();
    assert!(peer.send_frame(Frame::data(ch, event(&other, 6, &execution))));
    assert_eq!(stream.next(&scope).await, Err(Reason::StoreMismatch));
    assert_eq!(stream.cursor, 5);
    Ok(())
}

#[tokio::test]
async fn lost_watch_reply_stops_before_new_dispatch_even_with_a_checkpoint() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-watch-lost-{}.db", id()));
    let mut store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    store.record_watch(&control.watch_scope().unwrap(), 3, &[])?;
    server.watches.inventory(3, vec![]);
    let thread = store
        .submit(
            domain,
            "alice",
            new_id()?,
            &Command::CreateThread { spec: spec.clone() },
        )?
        .target_id;
    store.submit(
        domain,
        "alice",
        new_id()?,
        &Command::Submit {
            thread_id: thread,
            prompt: "A".into(),
            after_stop: None,
        },
    )?;
    server.watches.lose_reply.store(true, Ordering::SeqCst);
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(spec.clone()))?;
    timeout(
        Duration::from_secs(2),
        runtime.subscribe().wait_for(Option::is_none),
    )
    .await??;
    assert!(runtime.shutdown().await.is_err());
    let calls = server.calls.lock().unwrap();
    assert_eq!(calls.iter().filter(|s| s.ends_with("watch")).count(), 1);
    assert!(
        !calls
            .iter()
            .any(|s| s.ends_with("session_open") || s.ends_with("start"))
    );
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn runtime_recovers_rpc_and_stream_gaps_before_resuming() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-gaps-{}.db", id()));
    let mut store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, peer) = connect(&server);
    let control = Control::acquire(client.clone(), "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let scope = control.watch_scope().unwrap();
    store.record_watch(&scope, 3, &[])?;
    server.watches.gap.store(true, Ordering::SeqCst);
    for cursor in [3, 10, 20] {
        server.watches.inventory(cursor, vec![]);
    }
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(spec.clone()))?;
    let (ch, _) = server.watches.next(10).await;
    peer.send_close(
        ch,
        Some(&ClosePayload {
            reason: Some("cursor_gap".into()),
            ..Default::default()
        }),
    );
    let (second, _) = server.watches.next(20).await;
    assert!(!client.scheduler().open_channel_ids().contains(&ch));
    peer.send_close(second, None);
    let (_, mut inbound) = server.watches.next(20).await;
    runtime.shutdown().await?;
    assert_eq!(
        timeout(Duration::from_secs(2), inbound.recv())
            .await?
            .unwrap()
            .kind,
        FrameKind::Close
    );
    assert!(client.scheduler().open_channel_ids().is_empty());
    assert_eq!(TurnScheduler::open(&path)?.watch_cursor(&scope)?, Some(20));
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn unknown_worker_operation_blocks_a_rolled_back_local_store() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-unknown-op-{}.db", id()));
    let mut store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let (thread, _) = open_for_start(&mut store, &control, &spec).await?;
    let scope = control.watch_scope().unwrap();
    store.record_watch(&scope, 3, &[])?;
    let missing = new_id()?;
    server.watches.inventory(
        4,
        vec![json!({"status":"prevented","operation_id":missing,"value":{"start_id":missing}})],
    );
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(spec.clone()))?;
    timeout(
        Duration::from_secs(2),
        runtime.subscribe().wait_for(Option::is_none),
    )
    .await??;
    assert!(runtime.shutdown().await.is_err());
    let store = TurnScheduler::open(&path)?;
    assert_eq!(store.watch_cursor(&scope)?, Some(3));
    assert!(store.snapshot(thread)?.runs[0].turns.is_empty());
    assert!(
        !server
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.ends_with("start") || m.ends_with("ack"))
    );
    drop(store);
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn regressed_inventory_cannot_replace_a_checkpoint_or_start_work() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-rollback-{}.db", id()));
    let mut store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    open_for_start(&mut store, &control, &spec).await?;
    let scope = control.watch_scope().unwrap();
    store.record_watch(&scope, 9, &[])?;
    server.watches.inventory(8, vec![]);
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(spec.clone()))?;
    timeout(
        Duration::from_secs(2),
        runtime.subscribe().wait_for(Option::is_none),
    )
    .await??;
    assert!(runtime.shutdown().await.is_err());
    assert_eq!(TurnScheduler::open(&path)?.watch_cursor(&scope)?, Some(9));
    assert!(
        !server
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.ends_with("watch") || m.ends_with("start"))
    );
    std::fs::remove_file(path)?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn frozen_writer_stops_only_the_authorized_start_and_recovers_before_replay()
-> anyhow::Result<()> {
    use ewe_core::turn_scheduler::StopReason;
    // Expected durable disposition, independent of whether ewe sees a success reply.
    for (disposition, fault) in [
        (Some(Disposition::Requested), None),
        (Some(Disposition::AlreadyFinished), None),
        (None, None), // expired window
        (None, Some(StorageFault::BeforeWrite)),
        (Some(Disposition::Requested), Some(StorageFault::AfterWrite)),
    ] {
        let dir = std::env::temp_dir().join(format!("ewe-frozen-{}", id()));
        let moved = dir.with_extension("moved");
        std::fs::create_dir(&dir)?;
        let path = dir.join("store.db");
        let mut store = TurnScheduler::open(&path)?;
        let domain = store.domain_id();
        let (spec, server) = fixture(domain);
        let (client, _peer) = connect(&server);
        let mut control = Control::acquire(client, "local", "test", domain, store.runtime_id())
            .await
            .unwrap();
        let scope = control.watch_scope().unwrap();
        let (thread, run) = open_for_start(&mut store, &control, &spec).await?;
        let step = control.plan(&mut store, thread, &spec)?.unwrap();
        control.record(&mut store, control.execute(step).await.unwrap())?;
        let a = &store.snapshot(thread)?.runs[0];
        let start = a.start_id.unwrap();
        let key = start.to_string();
        assert!(server.worker.lock().unwrap().prompt(&key));
        let expired = disposition.is_none() && fault.is_none();
        if expired {
            control.deadlines.window = Instant::now();
        }
        server.watches.inventory(3, vec![]);
        let grant = spec.clone();
        let runtime = AgentRuntime::spawn(store, control, move |t, subject| {
            (t == thread && subject.is_none_or(|s| s == "user")).then(|| grant.clone())
        })?;
        server.watches.next(3).await;
        wait_for(&runtime, thread, |s| s.recheck.is_some()).await?;
        for command in [
            Command::PlanNextTurn {
                thread_id: thread,
                run_id: run,
                after_turn_id: a.turn_id.unwrap(),
                prompt: "A2".into(),
            },
            Command::Submit {
                thread_id: thread,
                prompt: "old".into(),
                after_stop: None,
            },
        ] {
            runtime.submit(domain, "user", new_id()?, &command).await?;
        }
        assert!(
            runtime
                .emergency_stop(domain, "user", thread, run, start)
                .await
                .is_err()
        );
        let stop = new_id()?;
        std::fs::rename(&dir, &moved)?;
        assert!(
            runtime
                .submit(
                    domain,
                    "user",
                    stop,
                    &Command::Stop {
                        thread_id: thread,
                        run_id: run
                    }
                )
                .await
                .is_err()
        );
        for (d, user, t, r, s) in [
            (new_id()?, "user", thread, run, start),
            (domain, "user", new_id()?, run, start),
            (domain, "user", thread, new_id()?, start),
            (domain, "user", thread, run, new_id()?),
            (domain, "other", thread, run, start),
        ] {
            assert!(runtime.emergency_stop(d, user, t, r, s).await.is_err());
        }
        if disposition == Some(Disposition::AlreadyFinished) {
            server.worker.lock().unwrap().finish(&key);
        }
        *server.storage_fault.lock().unwrap() = fault;
        let result = timeout(
            Duration::from_secs(2),
            runtime.emergency_stop(domain, "user", thread, run, start),
        )
        .await?;
        if fault.is_some() {
            assert!(result.unwrap_err().to_string().contains("unconfirmed"));
        } else {
            assert_eq!(result.ok(), disposition);
        }
        assert!(!runtime.snapshot(thread).await?.runs[0].released);
        assert!(runtime.shutdown().await.is_err());
        std::fs::rename(&moved, &dir)?;
        {
            let mut w = server.worker.lock().unwrap();
            if disposition != Some(Disposition::AlreadyFinished) {
                w.finish(&key);
            }
            w.release(&key);
        }
        let store = TurnScheduler::open(&path)?;
        assert!(store.receipt(domain, "user", stop)?.is_none());
        assert_eq!(store.watch_cursor(&scope)?, Some(3));
        let (client, _peer) = connect(&server);
        let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
            .await
            .unwrap();
        // Already-finished Cancel adds no control event; only the inventory exposes it.
        let items = server.worker.lock().unwrap().emergency_receipts();
        assert_eq!(items.len(), usize::from(disposition.is_some()));
        let cancel = items
            .first()
            .map(|item| item["operation_id"].as_str().unwrap().to_owned());
        server.watches.inventory(5, items);
        let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(spec.clone()))?;
        server.watches.next(3).await;
        let s = wait_for(&runtime, thread, |s| {
            s.runs[0].released
                && cancel
                    .as_ref()
                    .is_none_or(|op| server.worker.lock().unwrap().acknowledgements(op) == 1)
        })
        .await?;
        assert_eq!(
            s.runs[0].stop_reason,
            Some(if disposition == Some(Disposition::Requested) {
                StopReason::Cancelled
            } else {
                StopReason::Completed
            })
        );
        if disposition.is_some() {
            assert_eq!(s.runs[0].state, RunState::Stopped);
            assert!(s.runs[0].next_prompt.is_none());
        } else {
            assert_eq!(s.runs[0].state, RunState::Paused);
            assert_eq!(s.runs[0].next_prompt.as_deref(), Some("A2"));
        }
        assert_eq!(s.runs[1].state, RunState::Held);
        runtime.shutdown().await?;
        assert_eq!(TurnScheduler::open(&path)?.watch_cursor(&scope)?, Some(3));
        let calls = server.calls.lock().unwrap();
        assert_eq!(
            calls.iter().filter(|m| m.ends_with("cancel")).count(),
            usize::from(!expired)
        );
        assert_eq!(calls.iter().filter(|m| m.ends_with("start")).count(), 1);
        assert_eq!(server.worker.lock().unwrap().prompt_texts, ["A"]);
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn restart_replays_a_without_polling_and_gap_inspects_b() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-watch-{}.db", id()));
    let store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let scope = control.scope.clone();
    let grant = spec.clone();
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(grant.clone()))?;
    let thread = runtime
        .submit(
            domain,
            "alice",
            new_id()?,
            &Command::CreateThread { spec: spec.clone() },
        )
        .await?
        .target_id;
    for text in ["A", "B"] {
        runtime
            .submit(
                domain,
                "alice",
                new_id()?,
                &Command::Submit {
                    thread_id: thread,
                    prompt: text.into(),
                    after_stop: None,
                },
            )
            .await?;
    }
    let (ch, _) = server.watches.next(0).await;
    let s = wait_for(&runtime, thread, |s| {
        s.runs[0].turn_id.is_some() && s.recheck.is_some()
    })
    .await?;
    let a = s.runs[0].start_id.unwrap();
    let mut execution = {
        let mut w = server.worker.lock().unwrap();
        assert!(w.prompt(&a.to_string()));
        w.inspect()["execution"].clone()
    };
    // Even a release-shaped event is only a hint. The receipt is still running.
    execution["phase"] = json!("finished");
    execution["stop_reason"] = json!("completed");
    execution["released"] = json!(true);
    assert!(peer.send_frame(Frame::data(ch, event(&scope, 1, &execution))));
    peer.send_close(ch, None);
    server.watches.next(1).await;
    runtime.shutdown().await?;
    let mut store = TurnScheduler::open(&path)?;
    assert_eq!(store.active_start(thread)?, Some(a));
    // Keep the fallback timer out of the test: only a replay can wake A.
    assert!(store.reserve_recheck(thread, a, ewe_core::turn_scheduler::unix_ms()? + 60_000)?);
    {
        let mut w = server.worker.lock().unwrap();
        w.finish(&a.to_string());
        w.release(&a.to_string());
    }
    let (client, peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    server.watches.inventory(2, vec![]);
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(spec.clone()))?;
    let (ch, _) = server.watches.next(1).await;
    assert!(peer.send_frame(Frame::data(ch, event(&scope, 2, &execution))));
    let s = wait_for(&runtime, thread, |s| s.runs[1].turn_id.is_some()).await?;
    assert_eq!(s.runs[0].state, RunState::Succeeded);
    let b = s.runs[1].start_id.unwrap();
    assert!(server.worker.lock().unwrap().prompt(&b.to_string()));
    server.fail_inspect.store(true, Ordering::SeqCst);
    server.hold_inspect.store(true, Ordering::SeqCst);
    server
        .watches
        .pages
        .lock()
        .unwrap()
        .push_back((None, json!({"items":[],"snapshot_cursor":"6"})));
    // Late A and a hole must not settle B, even when B is absent from the list.
    for cursor in [2, 3, 6] {
        assert!(peer.send_frame(Frame::data(ch, event(&scope, cursor, &execution))));
    }
    server.watches.next(6).await;
    timeout(Duration::from_secs(2), server.inspecting.notified()).await?;
    assert_eq!(
        runtime.snapshot(thread).await?.runs[1].state,
        RunState::Running
    );
    server.release_response.notify_one();
    runtime.shutdown().await?;
    assert_eq!(server.worker.lock().unwrap().prompt_texts, ["A", "B"]);
    assert_eq!(TurnScheduler::open(&path)?.active_start(thread)?, Some(b));
    std::fs::remove_file(path)?;
    Ok(())
}
