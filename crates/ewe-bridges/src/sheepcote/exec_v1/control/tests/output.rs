use super::*;
use crate::sheepcote::exec_v1::runtime::AgentRuntime;
use runtime::wait_for;
use sheepcote_proto::frame::Frame;
use std::collections::VecDeque;
use tokio::time::timeout;

#[derive(Default)]
pub(super) struct Streams {
    gap: AtomicBool,
    headers: Mutex<VecDeque<(u64, u64, bool)>>,
    opened: Mutex<VecDeque<(Uuid, u64, u32)>>,
    ready: Notify,
}

impl Streams {
    pub fn attach(&self, session: SessionHandle, req: RpcRequest) -> RpcResponse {
        let start = serde_json::from_value(req.params["start_id"].clone()).unwrap();
        let after = req.params["after_seq"].as_str().unwrap().parse().unwrap();
        if self.gap.swap(false, Ordering::SeqCst) {
            return RpcResponse::err(
                Some(req.id),
                RpcError::from_kind(ErrorKind::Conflict, "gap")
                    .with_details(json!({"reason":"cursor_gap","outcome":"unknown"})),
            );
        }
        let channel = session.alloc_channel();
        let (first, last, truncated) = self
            .headers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or((1, 0, false));
        self.opened
            .lock()
            .unwrap()
            .push_back((start, after, channel));
        self.ready.notify_one();
        RpcResponse::ok(
            req.id,
            json!({"channel":channel,"earliest_seq":first.to_string(),"last_seq":last.to_string(),"truncated":truncated}),
        )
    }

    async fn next(&self, start: Uuid, after: u64) -> u32 {
        timeout(TIMEOUT + Duration::from_secs(4), async {
            loop {
                if let Some((id, seq, channel)) = self.opened.lock().unwrap().pop_front() {
                    assert_eq!((id, seq), (start, after));
                    return channel;
                }
                self.ready.notified().await;
            }
        })
        .await
        .unwrap()
    }
}

fn send(peer: &SessionHandle, channel: u32, seq: u64, text: &str) {
    let frame =
        json!({"seq":seq.to_string(),"timestamp_ms":123,"event":{"type":"text_delta","text":text}});
    assert!(peer.send_frame(Frame::data(channel, serde_json::to_vec(&frame).unwrap())));
}

#[tokio::test]
async fn output_cursor_gap_rechecks_only_original_start_without_replaying_prompt()
-> anyhow::Result<()> {
    for rpc_gap in [true, false] {
        let path = std::env::temp_dir().join(format!("ewe-gap-{}.db", id()));
        let store = TurnScheduler::open(&path)?;
        let domain = store.domain_id();
        let (spec, server) = fixture(domain);
        let (client, peer) = connect(&server);
        let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
            .await
            .unwrap();
        let grant = spec.clone();
        let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(grant.clone()))?;
        let thread = runtime
            .submit(domain, "user", new_id()?, &Command::CreateThread { spec })
            .await?
            .target_id;
        runtime
            .submit(
                domain,
                "user",
                new_id()?,
                &Command::Submit {
                    thread_id: thread,
                    prompt: "A".into(),
                    after_stop: None,
                },
            )
            .await?;
        let start = wait_for(&runtime, thread, |s| s.runs[0].turn_id.is_some())
            .await?
            .runs[0]
            .start_id
            .unwrap();
        let id = start.to_string();
        assert!(server.worker.lock().unwrap().prompt(&id));
        let ch = server.outputs.next(start, 0).await;
        server.queries.lock().unwrap().clear();
        send(&peer, ch, 1, "local");
        server
            .outputs
            .headers
            .lock()
            .unwrap()
            .push_back((1, 1, false));
        server.outputs.gap.store(rpc_gap, Ordering::SeqCst);
        let close = sheepcote_proto::frame::ClosePayload {
            reason: Some("cursor_gap".into()),
            ..Default::default()
        };
        peer.send_close(ch, (!rpc_gap).then_some(&close));
        let s = wait_for(&runtime, thread, |s| {
            s.runs[0].turns[0]
                .output
                .as_ref()
                .is_some_and(|o| o.truncated)
        })
        .await?;
        assert_eq!(s.runs[0].state, RunState::Running);
        {
            let mut worker = server.worker.lock().unwrap();
            worker.interrupt(&id);
            worker.release(&id);
        }
        let s = wait_for(&runtime, thread, |s| s.runs[0].released).await?;
        let out = s.runs[0].turns[0].output.as_ref().unwrap();
        assert_eq!(
            (&*out.text, &*out.cursor, out.recovery_seq.as_deref()),
            ("local", "1", Some("0"))
        );
        assert!(out.truncated && out.blocked && out.final_seq.is_none());
        assert_eq!(s.runs[0].start_id, Some(start));
        assert_eq!(server.worker.lock().unwrap().prompt_texts, ["A"]);
        assert_eq!(
            server
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|m| *m == "agent.exec.start")
                .count(),
            1
        );
        {
            let queries = server.queries.lock().unwrap();
            assert!(!queries.is_empty() && queries.iter().all(|op| op == &id));
        }
        runtime.shutdown().await?;
        std::fs::remove_file(path)?;
    }
    Ok(())
}

#[tokio::test]
async fn output_gap_and_restart_resume_only_the_original_start() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-output-{}.db", id()));
    let store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let grant = spec.clone();
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(grant.clone()))?;
    let thread = runtime
        .submit(
            domain,
            "user",
            new_id()?,
            &Command::CreateThread { spec: spec.clone() },
        )
        .await?
        .target_id;
    runtime
        .submit(
            domain,
            "user",
            new_id()?,
            &Command::Submit {
                thread_id: thread,
                prompt: "A".into(),
                after_stop: None,
            },
        )
        .await?;
    let a = wait_for(&runtime, thread, |s| s.runs[0].turn_id.is_some())
        .await?
        .runs[0]
        .start_id
        .unwrap();
    assert!(server.worker.lock().unwrap().prompt(&a.to_string()));
    let ch = server.outputs.next(a, 0).await;
    server
        .outputs
        .headers
        .lock()
        .unwrap()
        .extend([(3, 1, true), (2, 2, false), (4, 4, true)]);
    send(&peer, ch, 1, "one");
    send(&peer, ch, 1, "duplicate");
    send(&peer, ch, 3, "hole");
    // Malformed retention bounds cannot move the cursor or stop the driver.
    let _invalid = server.outputs.next(a, 1).await;
    let ch = server.outputs.next(a, 1).await;
    send(&peer, ch, 2, "two");
    wait_for(&runtime, thread, |s| {
        s.runs[0].turns[0]
            .output
            .as_ref()
            .is_some_and(|o| o.text == "onetwo")
    })
    .await?;
    runtime.shutdown().await?;
    let store = TurnScheduler::open(&path)?;
    let (client, peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let runtime = AgentRuntime::spawn(store, control, move |_, _| Some(spec.clone()))?;
    let ch = server.outputs.next(a, 2).await;
    send(&peer, ch, 4, "four");
    let s = wait_for(&runtime, thread, |s| {
        s.runs[0].turns[0]
            .output
            .as_ref()
            .is_some_and(|o| o.cursor == "4")
    })
    .await?;
    let out = s.runs[0].turns[0].output.as_ref().unwrap();
    assert!(out.truncated);
    assert_eq!(out.text, "onetwofour");
    assert_eq!(s.runs[0].state, RunState::Running);
    {
        let mut worker = server.worker.lock().unwrap();
        worker.finish_with_output(&a.to_string(), 5);
        worker.release(&a.to_string());
    }
    runtime.operation_changed(domain, a).await?;
    wait_for(&runtime, thread, |s| s.runs[0].state == RunState::Succeeded).await?;
    // A truncated replay claiming cursor 6 cannot overrun the confirmed end of 5.
    server
        .outputs
        .headers
        .lock()
        .unwrap()
        .extend([(7, 6, true), (5, 5, false)]);
    // Keep the old channel open but silent after the terminal receipt.
    let _invalid = server.outputs.next(a, 4).await;
    let replay = server.outputs.next(a, 4).await;
    runtime
        .submit(
            domain,
            "user",
            new_id()?,
            &Command::Submit {
                thread_id: thread,
                prompt: "B".into(),
                after_stop: None,
            },
        )
        .await?;
    let b = wait_for(&runtime, thread, |s| s.runs[1].turn_id.is_some())
        .await?
        .runs[1]
        .start_id
        .unwrap();
    assert!(server.worker.lock().unwrap().prompt(&b.to_string()));
    send(&peer, replay, 5, "five");
    let s = wait_for(&runtime, thread, |s| {
        s.runs[0].turns[0]
            .output
            .as_ref()
            .is_some_and(|o| o.text == "onetwofourfive")
    })
    .await?;
    assert_eq!(s.runs[1].state, RunState::Running);
    assert_eq!(server.worker.lock().unwrap().prompt_texts, ["A", "B"]);
    runtime.shutdown().await?;
    std::fs::remove_file(path)?;
    Ok(())
}
