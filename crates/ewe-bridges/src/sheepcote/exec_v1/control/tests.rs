//! Exercise the actual framed transport with a deterministic Worker, not ACP.
use super::*;
use crate::sheepcote::exec_v1::fake::FakeWorker;
use ewe_core::turn_scheduler::{
    Command, MaintenanceKind, RunState, RunWait, SessionSpec, TurnScheduler, unix_ms,
};
use sheepcote_core::ports::{PrincipalRecord, TransportKind};
use sheepcote_proto::rpc::{ErrorKind, RpcError};
use sheepcote_runtime::{SessionConfig, SessionHandler, SessionRegistry, spawn_framed_session};
use sheepcote_transport::FramedStreamTransport;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

mod output;
mod runtime;
mod watch;

fn id() -> String {
    new_id().unwrap().to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StorageFault {
    BeforeWrite,
    AfterWrite,
}

struct Server {
    storage_fault: Mutex<Option<StorageFault>>,
    watches: watch::Watches,
    outputs: output::Streams,
    worker: Mutex<FakeWorker>,
    calls: Mutex<Vec<String>>,
    hold_open: AtomicBool,
    opening: Notify,
    lose_cleanup: AtomicBool,
    lose_start: AtomicBool,
    fail_inspect: AtomicBool,
    hold_inspect: AtomicBool,
    allow_answers: AtomicBool,
    inspecting: Notify,
    lose_reply: AtomicBool,
    replying: Notify,
    queries: Mutex<Vec<String>>,
    wrong_access: AtomicBool,
    started: Notify,
    cancelled: Notify,
    release_response: Notify,
}

#[async_trait::async_trait]
impl SessionHandler for Server {
    async fn handle_request(&self, session: SessionHandle, req: RpcRequest) -> RpcResponse {
        self.calls.lock().unwrap().push(req.method.clone());
        if matches!(
            req.method.as_str(),
            "agent.exec.list_unsettled" | "agent.exec.watch"
        ) {
            assert_eq!(
                req.params["scope"],
                json!(self.worker.lock().unwrap().scope)
            );
            return self.watches.respond(session, req);
        }
        if req.method == "agent.exec.output_attach" {
            assert_eq!(
                req.params["scope"],
                json!(self.worker.lock().unwrap().scope)
            );
            return self.outputs.attach(session, req);
        }
        let result = self.respond(&req);
        if req.method == "agent.exec.session_open" && self.hold_open.swap(false, Ordering::SeqCst) {
            self.opening.notify_one();
            self.release_response.notified().await;
        }
        if matches!(
            req.method.as_str(),
            "agent.exec.session_close" | "agent.exec.ack" | "agent.exec.cancel"
        ) && self.lose_cleanup.load(Ordering::SeqCst)
        {
            return RpcResponse::ok(req.id, Value::Null);
        }
        if req.method == "agent.exec.start" && self.lose_start.swap(false, Ordering::SeqCst) {
            self.started.notify_one();
            self.release_response.notified().await;
            return RpcResponse::ok(req.id, Value::Null);
        }
        if req.method == "agent.exec.inspect_session"
            && self.fail_inspect.swap(false, Ordering::SeqCst)
        {
            let error = RpcError::from_kind(ErrorKind::NotFound, "missing session")
                .with_details(json!({"reason":"not_found","outcome":"unknown"}));
            return RpcResponse::err(Some(req.id), error);
        }
        if req.method == "agent.exec.inspect_session"
            && self.hold_inspect.swap(false, Ordering::SeqCst)
        {
            self.inspecting.notify_one();
            self.release_response.notified().await;
        }
        if req.method == "agent.exec.permission_reply"
            && self.lose_reply.swap(false, Ordering::SeqCst)
        {
            self.replying.notify_one();
            self.release_response.notified().await;
            return RpcResponse::ok(req.id, Value::Null);
        }
        if req.method == "agent.exec.cancel" {
            self.cancelled.notify_one();
        }
        match result {
            Ok(value) => RpcResponse::ok(req.id, value),
            Err(details) => {
                let kind = match details.reason {
                    Reason::SessionBusy | Reason::WorkspaceBusy | Reason::Capacity => {
                        ErrorKind::Busy
                    }
                    Reason::AccessDenied => ErrorKind::Forbidden,
                    Reason::Unsupported => ErrorKind::UnsupportedMode,
                    Reason::InvalidSpec => ErrorKind::InvalidParams,
                    Reason::NotFound => ErrorKind::NotFound,
                    Reason::StorageUnavailable => ErrorKind::Unavailable,
                    _ => ErrorKind::Conflict,
                };
                let error = RpcError::from_kind(kind, "exec").with_details(json!(details));
                let error = if details.resource().is_some() {
                    error.with_retry_after(60_000)
                } else {
                    error
                };
                RpcResponse::err(Some(req.id), error)
            }
        }
    }
}

impl Server {
    fn respond(&self, req: &RpcRequest) -> Result<Value, Details> {
        let mut w = self.worker.lock().unwrap();
        let p = &req.params;
        let grant =
            |w: &FakeWorker| json!({"lease_ms":30_000,"window_id":w.window_id,"window_ms":30_000});
        Ok(match req.method.as_str() {
            "agent.exec.capabilities" => {
                assert_eq!(*p, json!({"machine_id":"local","profile_id":"test"}));
                json!(w.capabilities)
            }
            "agent.exec.control_acquire" => {
                assert!(valid_id(p["request_id"].as_str().unwrap()));
                assert_eq!(p["worker_store_id"], w.scope.worker_store_id);
                assert_eq!(p["domain_id"], w.scope.domain_id);
                let generation = w.scope.control_generation.parse::<u64>().unwrap() + 1;
                w.scope.runtime_id = p["runtime_id"].as_str().unwrap().into();
                w.scope.control_generation = generation.to_string();
                w.window_id = id();
                let mut reply = grant(&w);
                reply["control_generation"] = json!(w.scope.control_generation);
                reply
            }
            "agent.exec.control_renew" | "agent.exec.control_release" => {
                assert_eq!(p["scope"], json!(w.scope));
                assert!(valid_id(p["request_id"].as_str().unwrap()));
                w.window_id = id();
                if req.method.ends_with("renew") {
                    grant(&w)
                } else {
                    json!({"released":true})
                }
            }
            "agent.exec.inspect_session" => {
                assert_eq!(*p, json!({"scope":w.scope,"binding":w.binding}));
                w.inspect()
            }
            _ => {
                let request: Request = serde_json::from_value(json!(req)).unwrap();
                if let Request::Open(open) = &request {
                    assert_eq!(open.access, AgentAccessLevel::ReadOnly);
                    assert!(open.mcp_servers.is_empty() && open.extra_dirs.is_empty());
                    assert_eq!(open.cwd, "/test");
                }
                let query = matches!(request, Request::GetOperation(_));
                if query {
                    self.queries
                        .lock()
                        .unwrap()
                        .push(request.operation_id().to_owned());
                }
                // The same wire error can hide either zero writes or a committed receipt.
                if matches!(request, Request::Start(_) | Request::Cancel(_))
                    && let Some(fault) = self.storage_fault.lock().unwrap().take()
                {
                    let error = request.details(Reason::StorageUnavailable, Outcome::Unknown);
                    if fault == StorageFault::AfterWrite {
                        w.call(request).unwrap();
                    }
                    return Err(error);
                }
                let mut receipt = w.call(request)?;
                if query
                    && self.wrong_access.load(Ordering::SeqCst)
                    && let Status::Accepted(start) = &mut receipt.status
                {
                    start.effective_access = AgentAccessLevel::Workspace;
                }
                json!(receipt)
            }
        })
    }
}

fn connect(server: &Arc<Server>) -> (SessionHandle, SessionHandle) {
    let (client, peer) = tokio::io::duplex(64 * 1024);
    let spawn = |io, cfg| {
        spawn_framed_session(
            PrincipalRecord::local_admin(),
            Box::new(FramedStreamTransport::new(TransportKind::Local, io)),
            server.clone(),
            SessionRegistry::new(),
            cfg,
        )
    };
    (
        spawn(client, SessionConfig::client_default()),
        spawn(peer, SessionConfig::server_default(16, 16)),
    )
}

fn fixture(domain: Uuid) -> (SessionSpec, Arc<Server>) {
    let worker_store_id = new_id().unwrap();
    let scope = Scope {
        machine_id: "local".into(),
        worker_store_id: worker_store_id.to_string(),
        domain_id: domain.to_string(),
        runtime_id: id(),
        control_generation: "0".into(),
    };
    let spec = SessionSpec {
        machine_id: scope.machine_id.clone(),
        worker_store_id,
        profile_id: "test".into(),
        cwd: "/test".into(),
        context_fingerprint: "hard-read-only".into(),
        policy: Default::default(),
    };
    let worker = FakeWorker::new(
        scope,
        id(),
        Binding {
            session_id: id(),
            binding_generation: "9".into(),
        },
    );
    let server = Arc::new(Server {
        storage_fault: Mutex::new(None),
        watches: watch::Watches::default(),
        outputs: output::Streams::default(),
        worker: Mutex::new(worker),
        calls: Mutex::new(Vec::new()),
        hold_open: AtomicBool::new(false),
        opening: Notify::new(),
        lose_cleanup: AtomicBool::new(false),
        lose_start: AtomicBool::new(false),
        fail_inspect: AtomicBool::new(false),
        hold_inspect: AtomicBool::new(false),
        allow_answers: AtomicBool::new(true),
        inspecting: Notify::new(),
        lose_reply: AtomicBool::new(false),
        replying: Notify::new(),
        queries: Mutex::new(Vec::new()),
        wrong_access: AtomicBool::new(false),
        started: Notify::new(),
        cancelled: Notify::new(),
        release_response: Notify::new(),
    });
    (spec, server)
}

async fn open_for_start(
    store: &mut TurnScheduler,
    control: &Control,
    spec: &SessionSpec,
) -> anyhow::Result<(Uuid, Uuid)> {
    let domain = store.domain_id();
    let thread = store
        .submit(
            domain,
            "user",
            new_id()?,
            &Command::CreateThread { spec: spec.clone() },
        )?
        .target_id;
    let run_id = store
        .submit(
            domain,
            "user",
            new_id()?,
            &Command::Submit {
                thread_id: thread,
                prompt: "A".into(),
                after_stop: None,
            },
        )?
        .target_id;
    let open = control.plan(store, thread, spec)?.unwrap();
    control.record(store, control.execute(open).await.unwrap())?;
    Ok((thread, run_id))
}

#[tokio::test]
async fn only_durable_start_resource_rejections_schedule_retries() -> anyhow::Result<()> {
    for (reason, resource, lose_reply) in [
        (Reason::SessionBusy, Some(Resource::SessionBusy), false),
        (Reason::WorkspaceBusy, Some(Resource::WorkspaceBusy), false),
        (Reason::Capacity, Some(Resource::Capacity), false),
        (Reason::Capacity, Some(Resource::Capacity), true),
        (Reason::AccessDenied, None, false),
        (Reason::StartPrevented, None, false),
    ] {
        let path = std::env::temp_dir().join(format!("ewe-rejected-{}.db", id()));
        let mut store = TurnScheduler::open(&path)?;
        let domain = store.domain_id();
        let (spec, server) = fixture(domain);
        let (client, _peer) = connect(&server);
        let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
            .await
            .unwrap();
        let (thread, _) = open_for_start(&mut store, &control, &spec).await?;
        server.worker.lock().unwrap().reject_start = Some(reason);
        let step = control.plan(&mut store, thread, &spec)?.unwrap();
        let start_id = store.active_start(thread)?.unwrap();
        let mut decision = control.execute(step).await.unwrap();
        if lose_reply {
            let query = control.plan(&mut store, thread, &spec)?.unwrap();
            assert_eq!(query.query_id()?, Some(start_id));
            decision = control.execute(query).await.unwrap();
        }
        let before = unix_ms()?;
        control.record(&mut store, decision)?;
        let snapshot = store.snapshot(thread)?;
        let run = &snapshot.runs[0];
        assert!(run.turn_id.is_none() && store.active_start(thread)?.is_none());
        if let Some(reason) = resource {
            let delay = if lose_reply { 500 } else { 60_000 };
            let retry_ms = store.pending_threads()?[0].retry_ms.unwrap();
            assert!((before + delay..=unix_ms()? + delay).contains(&retry_ms));
            assert_eq!(
                run.waiting_for,
                Some(RunWait::Resource {
                    start_id,
                    reason,
                    retry_ms: Some(retry_ms)
                })
            );
        } else {
            assert_eq!(run.state, RunState::Failed);
            assert!(run.waiting_for.is_none() && store.pending_threads()?.is_empty());
        }
        assert_eq!(
            server
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.ends_with(".start"))
                .count(),
            1
        );
        control.release().await.unwrap();
        drop(store);
        std::fs::remove_file(path)?;
    }
    Ok(())
}

#[tokio::test]
async fn missing_start_and_rejected_cancel_only_query_original_operations() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-unknown-{}.db", id()));
    let mut store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, _peer) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let (thread, run_id) = open_for_start(&mut store, &control, &spec).await?;
    drop(control.plan(&mut store, thread, &spec)?.unwrap()); // lost before delivery
    let start = store.active_start(thread)?.unwrap();
    let query = control.plan(&mut store, thread, &spec)?.unwrap();
    assert_eq!(query.query_id()?, Some(start));
    let error = control.execute(query).await.err().unwrap();
    assert_eq!(
        (error.reason, error.outcome),
        (Reason::NotFound, Outcome::Unknown)
    );
    assert_eq!(
        control
            .plan(&mut store, thread, &spec)?
            .unwrap()
            .query_id()?,
        Some(start)
    );
    store.submit(
        domain,
        "user",
        new_id()?,
        &Command::Stop {
            thread_id: thread,
            run_id,
        },
    )?;
    server.worker.lock().unwrap().binding.session_id = id();
    let cancel = control.plan(&mut store, thread, &spec)?.unwrap();
    let error = control.execute(cancel).await.err().unwrap();
    assert_eq!(
        (error.reason, error.outcome),
        (Reason::BindingConflict, Outcome::NotStarted)
    );
    let job = store
        .pending_maintenance()?
        .into_iter()
        .find(|j| matches!(j.kind, MaintenanceKind::Cancel(target) if target==start))
        .unwrap();
    assert!(job.query);
    let decision = control.execute(control.maintenance(&job)).await.unwrap();
    control.record(&mut store, decision)?;
    assert_eq!(store.snapshot(thread)?.runs[0].state, RunState::Settling);
    assert_eq!(
        control
            .plan(&mut store, thread, &spec)?
            .unwrap()
            .query_id()?,
        Some(start)
    );
    assert!(server.worker.lock().unwrap().prompt_texts.is_empty());
    control.release().await.unwrap();
    drop(store);
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn recover_open_and_start_by_receipt_across_renewal_and_restart() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join(format!("ewe-framed-{}.db", id()));
    let mut store = TurnScheduler::open(&path)?;
    let domain = store.domain_id();
    let (spec, server) = fixture(domain);
    let (client, _peer) = connect(&server);
    let mut control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    let thread = store
        .submit(
            domain,
            "user",
            new_id()?,
            &Command::CreateThread { spec: spec.clone() },
        )?
        .target_id;
    let submit = |text: &str| Command::Submit {
        thread_id: thread,
        prompt: text.into(),
        after_stop: None,
    };
    let run = store
        .submit(domain, "user", new_id()?, &submit("A"))?
        .target_id;
    let open = control.plan(&mut store, thread, &spec)?.unwrap();
    drop(control.execute(open).await.unwrap()); // lost open receipt
    let window = control.delivery.window_id;
    control.renew().await.unwrap();
    assert_ne!(control.delivery.window_id, window);
    let query = control.plan(&mut store, thread, &spec)?.unwrap();
    control.record(&mut store, control.execute(query).await.unwrap())?;
    let start = control.plan(&mut store, thread, &spec)?.unwrap();
    drop(control.execute(start).await.unwrap()); // lost accepted receipt
    let start_id = store.active_start(thread)?.unwrap().to_string();
    assert!(server.worker.lock().unwrap().prompt(&start_id));
    control.release().await.unwrap();
    drop(store);

    let mut store = TurnScheduler::open(&path)?;
    let inventory = store.pending_threads()?;
    assert_eq!(inventory.len(), 1);
    assert_eq!(inventory[0].thread_id, thread);
    assert!(inventory[0].recovering && inventory[0].spec == spec);
    let (client, _peer2) = connect(&server);
    let control = Control::acquire(client, "local", "test", domain, store.runtime_id())
        .await
        .unwrap();
    assert_eq!(control.delivery.control_generation, 2);
    let mut wrong = spec.clone();
    wrong.cwd = "/another".into();
    assert!(control.plan(&mut store, thread, &wrong).is_err());
    let query = control.plan(&mut store, thread, &spec)?.unwrap();
    control.record(&mut store, control.execute(query).await.unwrap())?;
    assert!(store.snapshot(thread)?.runs[0].turn_id.is_some());
    store.submit(
        domain,
        "user",
        new_id()?,
        &Command::Stop {
            thread_id: thread,
            run_id: run,
        },
    )?;
    store.submit(domain, "user", new_id()?, &submit("B"))?;
    let cancel = control.plan(&mut store, thread, &spec)?.unwrap();
    control.record(&mut store, control.execute(cancel).await.unwrap())?;
    server.worker.lock().unwrap().finish(&start_id);
    let query = control.plan(&mut store, thread, &spec)?.unwrap();
    control.record(&mut store, control.execute(query).await.unwrap())?;
    assert_eq!(store.snapshot(thread)?.runs[0].state, RunState::Settling);
    server.worker.lock().unwrap().release(&start_id);
    let query = control.plan(&mut store, thread, &spec)?.unwrap();
    control.record(&mut store, control.execute(query).await.unwrap())?;
    let b = control.plan(&mut store, thread, &spec)?.unwrap();
    control.record(&mut store, control.execute(b).await.unwrap())?;
    let b_id = store.active_start(thread)?.unwrap().to_string();
    {
        let mut worker = server.worker.lock().unwrap();
        assert!(worker.prompt(&b_id));
        assert_eq!(worker.prompt_texts, ["A", "B"]);
        worker.finish(&b_id);
        worker.release(&b_id);
    }
    let query = control.plan(&mut store, thread, &spec)?.unwrap();
    control.record(&mut store, control.execute(query).await.unwrap())?;
    assert!(store.pending_threads()?.is_empty());
    control.release().await.unwrap();
    let calls = server.calls.lock().unwrap();
    let count = |method: &str| calls.iter().filter(|s| s.as_str() == method).count();
    assert_eq!(count("agent.exec.session_open"), 1);
    assert_eq!(count("agent.exec.start"), 2);
    assert_eq!(count("agent.exec.cancel"), 1);
    assert_eq!(count("agent.exec.get_operation"), 5);
    drop(store);
    std::fs::remove_file(path)?;
    Ok(())
}

#[test]
fn grant_uses_request_time_and_rejects_expired_or_invalid_windows() {
    let now = Instant::now();
    let mut grant = Grant {
        control_generation: Some("42".into()),
        lease_ms: 30_000,
        window_id: id(),
        window_ms: 30_000,
    };
    let deadlines = grant.deadlines(now).unwrap();
    assert_eq!(deadlines.renew, now + Duration::from_secs(10));
    assert!(deadlines.window < deadlines.lease);
    assert!(matches!(
        grant.deadlines(now - Duration::from_secs(31)),
        Err(Reason::WindowExpired)
    ));
    grant.window_ms = 30_001;
    assert!(grant.deadlines(now).is_err());
    grant.window_ms = 0;
    assert!(grant.deadlines(now).is_err());
    grant.window_ms = 100;
    grant.window_id.clear();
    assert!(grant.deadlines(now).is_err());
}
