use super::*;
use crate::bridge::{AgentTurnState, Bridge, BridgeStream, DomainEvent};
use crate::host::{HostRegistry, host_methods};
use crate::project::ProjectStore;
use crate::snapshot::LiveSnapshotStore;
use serde_json::json;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc};

struct MockBridge {
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    events_tx: broadcast::Sender<DomainEvent>,
}

impl MockBridge {
    fn new() -> Self {
        let (events_tx, _) = broadcast::channel(16);
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            events_tx,
        }
    }
}

impl Bridge for MockBridge {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn endpoint(&self) -> String {
        "mock://local".into()
    }

    fn rpc(&self, method: &str, params: Value) -> crate::bridge::BoxFuture<'_, Result<Value>> {
        self.calls
            .lock()
            .unwrap()
            .push((method.to_string(), params.clone()));
        let m = method.to_string();
        Box::pin(async move {
            match m.as_str() {
                "agent.profile_list" => Ok(json!({
                    "items": [{ "profile_id": "claude", "available": true, "auth_status": "authenticated" }]
                })),
                "agent.session_open" => Ok(json!({ "session_id": "bs-new", "machine_id": "local" })),
                "agent.turn_start" => Ok(json!({ "turn_id": "bt-new" })),
                "agent.session_detach_parent" => Ok(json!({ "detached": true })),
                _ => Ok(json!({ "ok": true })),
            }
        })
    }

    fn open_stream(
        &self,
        _method: &str,
        _params: Value,
    ) -> crate::bridge::BoxFuture<'_, Result<BridgeStream>> {
        Box::pin(async move {
            let (out_tx, _out_rx) = mpsc::unbounded_channel();
            let (_in_tx, in_rx) = mpsc::unbounded_channel();
            Ok(BridgeStream::new(1, out_tx, in_rx))
        })
    }

    fn send_turn_decision(
        &self,
        _channel: u32,
        _decision: crate::bridge::TurnControlDecision,
    ) -> crate::bridge::BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
        self.events_tx.subscribe()
    }

    fn poll_events(&self) -> crate::bridge::BoxFuture<'_, Result<Value>> {
        Box::pin(async { Ok(json!({})) })
    }
}

#[test]
fn schema_v1_file_is_backed_up_and_cleanly_initialized_as_v2() {
    let dir = std::env::temp_dir().join(format!(
        "ewe-agent-v2-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("conversations.json");
    // 旧版 v1 顶层数组格式
    std::fs::write(&path, r#"[{"id":"session-1","title":"legacy","messages":[]}]"#).unwrap();

    let mgr = AgentManager::load_or_new(&path);
    assert!(mgr.sessions().is_empty());
    assert!(dir.join("conversations.v1.bak.json").is_file());

    let reloaded_raw = std::fs::read_to_string(&path).unwrap();
    let val: Value = serde_json::from_str(&reloaded_raw).unwrap();
    assert_eq!(val["schema_version"], CONVERSATIONS_SCHEMA_VERSION);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn subagent_runs_stay_out_of_sidebar_and_broadcast_strips_transcript() {
    let mut mgr = AgentManager::new();
    let (tid, _) = mgr.record_user_turn("t-1", None, None, "run checks".into());
    let run = mgr.register_hosted_subagent_run(
        "t-1",
        &tid,
        Some("tc-1".into()),
        "Explore code".into(),
        Some("Explorer".into()),
        Some("/repo".into()),
        "bs-sub-1".into(),
        Some("bt-sub-1".into()),
        Some("claude".into()),
        Some("local".into()),
        Some("read_only".into()),
        false,
        None,
        Some("inspect files".into()),
    );
    mgr.append_subagent_delta("t-1", &run.id, "bt-sub-1", "Detailed secret transcript");

    // 侧边栏只有 1 个一等 Thread，不包含 Subagent
    assert_eq!(mgr.sessions().len(), 1);
    assert_eq!(mgr.sessions()[0].id, "t-1");
    assert_eq!(
        mgr.find_route_by_backend_session_id("bs-sub-1"),
        Some(BackendSessionRoute::Subagent {
            conversation_id: "t-1".into(),
            run_id: run.id.clone(),
        })
    );

    // 全局广播 JSON 不包含 transcript 正文
    let broadcast = mgr.active_state_json();
    let serialized = broadcast.to_string();
    assert!(!serialized.contains("Detailed secret transcript"));
    assert_eq!(broadcast["conversation"]["subagent_runs"][0]["id"], run.id);
    assert_eq!(
        broadcast["conversation"]["subagent_runs"][0]["transcript_count"],
        2
    );
}

#[test]
fn promote_hosted_subagent_migrates_permissions_route_and_preserves_mcp() {
    let mut mgr = AgentManager::new();
    let (tid, _) = mgr.record_user_turn("t-parent", None, None, "delegate".into());
    let run = mgr.register_hosted_subagent_run(
        "t-parent",
        &tid,
        Some("tc-dev".into()),
        "Fix bug".into(),
        Some("Developer".into()),
        Some("/repo/.worktrees/fix".into()),
        "bs-dev-1".into(),
        Some("bt-dev-1".into()),
        Some("claude".into()),
        Some("local".into()),
        Some("workspace".into()),
        true,
        None,
        Some("fix the bug".into()),
    );
    mgr.append_subagent_delta("t-parent", &run.id, "bt-dev-1", "Patching now");
    mgr.push_subagent_permission(
        "t-parent",
        &run.id,
        PendingPermission {
            request_id: "perm-1".into(),
            conversation_id: "t-parent".into(),
            turn_id: "bt-dev-1".into(),
            channel: 7,
            summary: "Run cargo test".into(),
            options: vec!["allow".into(), "deny".into()],
            subagent_run_id: Some(run.id.clone()),
        },
    );

    let outcome = mgr.promote_subagent_run("t-parent", &run.id).unwrap();
    let promoted = outcome.promoted_thread;
    assert_eq!(promoted.orchestration_depth, 0);
    assert!(promoted.preserve_existing_mcp_on_reuse);
    assert_eq!(promoted.backend_session_id.as_deref(), Some("bs-dev-1"));
    assert_eq!(promoted.cwd.as_deref(), Some("/repo/.worktrees/fix"));
    assert_eq!(promoted.pending_permissions.len(), 1);
    assert_eq!(promoted.pending_permissions[0].conversation_id, promoted.id);
    assert!(promoted.pending_permissions[0].subagent_run_id.is_none());
    assert_eq!(promoted.messages.len(), 2);

    // BackendSessionRoute 已原子切换至新 Thread
    assert_eq!(
        mgr.find_route_by_backend_session_id("bs-dev-1"),
        Some(BackendSessionRoute::Thread {
            conversation_id: promoted.id.clone(),
        })
    );
    // 原 SubagentRun 记录 promoted_thread_id 且待审批已迁空
    let old_run = mgr.get_subagent_run("t-parent", &run.id).unwrap();
    assert_eq!(old_run.promoted_thread_id.as_deref(), Some(promoted.id.as_str()));
    assert!(old_run.pending_permissions.is_empty());
}

#[test]
fn delete_parent_thread_does_not_cascade_to_spawned_thread_and_returns_hosted_subagents() {
    let mut mgr = AgentManager::new();
    let (tid, _) = mgr.record_user_turn("t-root", None, None, "root".into());
    let run = mgr.register_hosted_subagent_run(
        "t-root",
        &tid,
        None,
        "Worker".into(),
        Some("Explorer".into()),
        None,
        "bs-sub".into(),
        Some("bt-sub".into()),
        None,
        None,
        Some("read_only".into()),
        false,
        None,
        None,
    );
    // 独立的 Spawned Thread
    let mut child_thread = Conversation::new("t-spawned");
    child_thread.origin = ThreadOrigin::Spawned {
        parent_thread_id: "t-root".into(),
        parent_tool_call_id: None,
    };
    child_thread.title = "Independent Coordinator Thread".into();
    mgr.conversations.insert("t-spawned".into(), child_thread);

    let outcome = mgr.delete_session("t-root");
    assert!(outcome.deleted);
    assert_eq!(outcome.hosted_subagents.len(), 1);
    assert_eq!(outcome.hosted_subagents[0].0, run.id);
    assert_eq!(outcome.hosted_subagents[0].1, "bs-sub");
    // 独立 Spawned Thread 绝不被级联删除
    assert!(mgr.get("t-spawned").is_some());
    assert!(mgr.find_route_by_backend_session_id("bs-sub").is_none());
}

#[test]
fn terminal_transcripts_keep_latest_20_and_prune_older() {
    let mut mgr = AgentManager::new();
    let (tid, _) = mgr.record_user_turn("t-prune", None, None, "many runs".into());
    let mut run_ids = Vec::new();
    for i in 0..25 {
        let r = mgr.register_hosted_subagent_run(
            "t-prune",
            &tid,
            None,
            format!("Task {i}"),
            Some("Explorer".into()),
            None,
            format!("bs-{i}"),
            Some(format!("bt-{i}")),
            None,
            None,
            Some("read_only".into()),
            false,
            None,
            Some(format!("prompt {i}")),
        );
        mgr.append_subagent_delta("t-prune", &r.id, &format!("bt-{i}"), &format!("result {i}"));
        mgr.set_subagent_state("t-prune", &r.id, AgentTurnState::Completed, None);
        run_ids.push(r.id);
    }

    // 最早的 5 条 transcript 被裁剪，summary 仍保留
    for id in &run_ids[..5] {
        let r = mgr.get_subagent_run("t-prune", id).unwrap();
        assert!(r.transcript.is_empty(), "old run {id} should be pruned");
        assert!(r.summary.is_some(), "old run {id} should keep summary");
    }
    // 最近 20 条保留完整 transcript
    for id in &run_ids[5..] {
        let r = mgr.get_subagent_run("t-prune", id).unwrap();
        assert!(!r.transcript.is_empty(), "recent run {id} should retain transcript");
    }
}

#[test]
fn reconcile_after_bridge_marks_dead_subagents_interrupted() {
    let mut mgr = AgentManager::new();
    let (tid, _) = mgr.record_user_turn("t-rec", None, None, "work".into());
    mgr.set_backend_binding("t-rec", "bs-parent-dead".into(), None, None, None);
    let r = mgr.register_hosted_subagent_run(
        "t-rec",
        &tid,
        None,
        "Sub".into(),
        Some("Developer".into()),
        None,
        "bs-sub-dead".into(),
        Some("bt-sub".into()),
        None,
        None,
        Some("workspace".into()),
        true,
        None,
        None,
    );
    mgr.conversations.get_mut("t-rec").unwrap().turn_state = Some(AgentTurnState::Idle);
    mgr.conversations
        .get_mut("t-rec")
        .unwrap()
        .awaiting_subagents_resume = true;

    let seen: HashSet<String> = HashSet::new();
    assert!(mgr.reconcile_orphaned_subagents_after_bridge(&seen));
    let sub = mgr.get_subagent_run("t-rec", &r.id).unwrap();
    assert_eq!(sub.state, AgentTurnState::Interrupted);
    let parent = mgr.get("t-rec").unwrap();
    assert!(!parent.awaiting_subagents_resume);
    assert_eq!(parent.turn_state, Some(AgentTurnState::Interrupted));
}

#[tokio::test]
async fn agent_module_subagent_get_and_promote_call_detach_parent() {
    let manager = Arc::new(Mutex::new(AgentManager::new()));
    let projects = Arc::new(Mutex::new(ProjectStore::new()));
    let bots = Arc::new(Mutex::new(BotStore::new()));
    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let bridge = Arc::new(MockBridge::new());
    let calls = Arc::clone(&bridge.calls);

    let run_id = {
        let mut guard = manager.lock().unwrap();
        let (tid, _) = guard.record_user_turn("t-1", None, None, "go".into());
        let r = guard.register_hosted_subagent_run(
            "t-1",
            &tid,
            None,
            "Investigate".into(),
            Some("Explorer".into()),
            None,
            "bs-sub-99".into(),
            Some("bt-99".into()),
            None,
            None,
            Some("read_only".into()),
            false,
            None,
            Some("check logs".into()),
        );
        guard.append_subagent_delta("t-1", &r.id, "bt-99", "Found root cause");
        r.id
    };

    let module = AgentModule::new(
        Arc::clone(&manager),
        projects,
        bots,
        snapshots,
        Some(bridge),
        Arc::new(|| {}),
    );
    let mut reg = HostRegistry::new();
    reg.register_module(&module);

    // v1.agent.subagent.get 返回完整 transcript
    let got = reg
        .call(
            host_methods::AGENT_SUBAGENT_GET,
            json!({ "conversationId": "t-1", "runId": run_id }),
        )
        .await
        .unwrap();
    assert_eq!(got["transcript"].as_array().unwrap().len(), 2);

    // v1.agent.subagent.promote 调用 agent.session_detach_parent 并切到新 Thread
    let promoted_state = reg
        .call(
            host_methods::AGENT_SUBAGENT_PROMOTE,
            json!({ "conversationId": "t-1", "runId": run_id }),
        )
        .await
        .unwrap();
    assert_ne!(promoted_state["activeConversationId"], "t-1");
    assert!(
        calls
            .lock()
            .unwrap()
            .iter()
            .any(|(m, p)| m == "agent.session_detach_parent" && p["session_id"] == "bs-sub-99")
    );
}

#[tokio::test]
async fn auto_resume_reissues_and_syncs_orchestrator_token_after_prior_turn_revoked() {
    use crate::orchestrator::{
        OrchestratorEndpoint, OrchestratorHandleFile, TurnTokenSpec, orchestrator_handle_path,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    struct ResumeBridge {
        handle_path: std::path::PathBuf,
        seen_pre_start_token: Arc<Mutex<Option<String>>>,
        fail_turn_start: bool,
        events_tx: broadcast::Sender<DomainEvent>,
        stream_hold: Arc<Mutex<Vec<mpsc::UnboundedSender<crate::bridge::BridgeStreamFrame>>>>,
    }

    impl Bridge for ResumeBridge {
        fn name(&self) -> &'static str {
            "resume-mock"
        }

        fn endpoint(&self) -> String {
            "mock://resume".into()
        }

        fn rpc(&self, method: &str, _params: Value) -> crate::bridge::BoxFuture<'_, Result<Value>> {
            let m = method.to_string();
            let handle_path = self.handle_path.clone();
            let seen = Arc::clone(&self.seen_pre_start_token);
            let fail = self.fail_turn_start;
            Box::pin(async move {
                if m == "agent.turn_start" {
                    let raw = std::fs::read_to_string(&handle_path)
                        .expect("handle file must exist before agent.turn_start");
                    let h: OrchestratorHandleFile = serde_json::from_str(&raw).unwrap();
                    assert_eq!(h.turn_id, "auto-resume");
                    *seen.lock().unwrap() = Some(h.token);
                    if fail {
                        anyhow::bail!("simulated turn_start failure");
                    }
                    return Ok(json!({ "turn_id": "turn-resumed" }));
                }
                Ok(json!({ "ok": true }))
            })
        }

        fn open_stream(
            &self,
            _method: &str,
            _params: Value,
        ) -> crate::bridge::BoxFuture<'_, Result<BridgeStream>> {
            let hold = Arc::clone(&self.stream_hold);
            Box::pin(async move {
                let (out_tx, _out_rx) = mpsc::unbounded_channel();
                let (in_tx, in_rx) = mpsc::unbounded_channel();
                hold.lock().unwrap().push(in_tx);
                Ok(BridgeStream::new(1, out_tx, in_rx))
            })
        }

        fn send_turn_decision(
            &self,
            _channel: u32,
            _decision: crate::bridge::TurnControlDecision,
        ) -> crate::bridge::BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }

        fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
            self.events_tx.subscribe()
        }

        fn poll_events(&self) -> crate::bridge::BoxFuture<'_, Result<Value>> {
            Box::pin(async { Ok(json!([])) })
        }
    }

    let base = std::env::temp_dir().join(format!(
        "ewe-auto-resume-orch-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let manager = Arc::new(Mutex::new(AgentManager::new()));
    manager.lock().unwrap().get_or_create("conv-parent");
    let bots = Arc::new(Mutex::new(BotStore::new()));
    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
    let ep = OrchestratorEndpoint::start(
        base.clone(),
        Arc::clone(&manager),
        bots,
        Arc::clone(&snapshots),
        Arc::clone(&streams),
        None,
        None,
        None,
        None,
        Arc::new(|| {}),
    )
    .await
    .unwrap();

    // 1. 原回合签发令牌，随后回合结束吊销（模拟 streams.rs:1385）
    let handle_path = ep
        .issue_turn_token(TurnTokenSpec {
            parent_conversation_id: "conv-parent".into(),
            turn_id: "turn-1".into(),
            caller_depth: 0,
            caller_bot_tag: Some("ewe".into()),
            caller_read_only: true,
            allow_thread_tools: true,
            allow_subagent_tools: false,
            require_allowlisted_bot_tag_for_thread_spawn: true,
            child_max_access: "workspace".into(),
            allowed_bots: vec!["coordinator".into()],
            default_profile_id: Some("claude".into()),
            default_cwd: None,
            default_machine_id: None,
            dev_mcp_spec: None,
            dev_prompt_section: None,
        })
        .unwrap();
    let old_handle: OrchestratorHandleFile =
        serde_json::from_str(&std::fs::read_to_string(&handle_path).unwrap()).unwrap();
    ep.revoke_turn_token("conv-parent", Some("turn-1"));
    assert!(!handle_path.exists());

    let mk_plan = || IdleParentResumePlan {
        parent_conversation_id: "conv-parent".into(),
        backend_session_id: "bs-parent".into(),
        turn_access: Some("read_only".into()),
        model: None,
        effort: None,
        subagents: vec![IdleSubagentSummary {
            run_id: "run-1".into(),
            title: "Worker".into(),
            role_label: "worker".into(),
            state: AgentTurnState::Completed,
            backend_session_id: None,
            active_turn_id: None,
            text_excerpt: Some("Done".into()),
        }],
    };

    // 2. turn_start 失败时应清理占位 auto-resume 令牌，不留孤儿句柄文件
    let (events_tx_fail, _) = broadcast::channel(4);
    let fail_bridge: Arc<dyn Bridge> = Arc::new(ResumeBridge {
        handle_path: handle_path.clone(),
        seen_pre_start_token: Arc::new(Mutex::new(None)),
        fail_turn_start: true,
        events_tx: events_tx_fail,
        stream_hold: Arc::new(Mutex::new(Vec::new())),
    });
    execute_idle_parent_auto_resume(
        mk_plan(),
        fail_bridge,
        Arc::clone(&manager),
        Arc::clone(&snapshots),
        Arc::clone(&streams),
        Some(Arc::clone(&ep)),
        Arc::new(|| {}),
    )
    .await;
    assert!(!handle_path.exists());

    // 3. 再次自动唤醒成功：句柄文件落盘、turn_id 同步为 turn-resumed、令牌与唤醒前一致且可通过 /rpc 鉴权
    let (events_tx_ok, _) = broadcast::channel(4);
    let seen_pre_start = Arc::new(Mutex::new(None));
    let stream_hold = Arc::new(Mutex::new(Vec::new()));
    let ok_bridge: Arc<dyn Bridge> = Arc::new(ResumeBridge {
        handle_path: orchestrator_handle_path(&base, "conv-parent"),
        seen_pre_start_token: Arc::clone(&seen_pre_start),
        fail_turn_start: false,
        events_tx: events_tx_ok,
        stream_hold: Arc::clone(&stream_hold),
    });
    execute_idle_parent_auto_resume(
        mk_plan(),
        ok_bridge,
        Arc::clone(&manager),
        Arc::clone(&snapshots),
        Arc::clone(&streams),
        Some(Arc::clone(&ep)),
        Arc::new(|| {}),
    )
    .await;

    let resumed_handle: OrchestratorHandleFile =
        serde_json::from_str(&std::fs::read_to_string(&handle_path).unwrap()).unwrap();
    assert_eq!(resumed_handle.turn_id, "turn-resumed");
    assert_ne!(resumed_handle.token, old_handle.token);
    assert_eq!(
        Some(resumed_handle.token.clone()),
        *seen_pre_start.lock().unwrap(),
        "syncing turn_id must keep the pre-start token valid without rotating it mid-turn"
    );

    let mut conn = TcpStream::connect(ep.addr()).await.unwrap();
    let body = serde_json::to_vec(&json!({ "method": "tools/list", "params": {} })).unwrap();
    let req = format!(
        "POST /rpc HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n",
        ep.addr(),
        resumed_handle.token,
        body.len()
    );
    conn.write_all(req.as_bytes()).await.unwrap();
    conn.write_all(&body).await.unwrap();
    let mut resp = String::new();
    conn.read_to_string(&mut resp).await.unwrap();
    assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");

    // 4. 唤醒回合流结束后自动吊销新令牌
    stream_hold.lock().unwrap().clear();
    for _ in 0..50 {
        if !handle_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(!handle_path.exists());

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn load_or_new_detaches_persistence_on_read_error_and_backs_up_invalid_utf8() {
    let dir = std::env::temp_dir().join(format!(
        "ewe-agent-load-err-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    // 1. 损坏的非 UTF-8 文件（InvalidData）：必须先 backup_corrupt_file 备份再干净初始化
    let bad_utf8_path = dir.join("conversations.json");
    let raw_bad = vec![0xff, 0xfe, 0x00, 0x80];
    std::fs::write(&bad_utf8_path, &raw_bad).unwrap();
    let _mgr = AgentManager::load_or_new(&bad_utf8_path);
    let corrupt_backups: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("conversations.json.corrupt."))
        })
        .collect();
    assert_eq!(corrupt_backups.len(), 1);
    assert_eq!(std::fs::read(corrupt_backups[0].path()).unwrap(), raw_bad);

    // 2. 非 NotFound 读取失败（路径是目录触发 IsADirectory）：必须暂停持久化而不覆盖原路径
    let dir_as_conv = dir.join("unreadable-conversations.json");
    std::fs::create_dir_all(&dir_as_conv).unwrap();
    let mut mgr2 = AgentManager::load_or_new(&dir_as_conv);
    mgr2.record_user_turn("session-1", None, None, "hello".into());
    mgr2.save_to_disk();
    assert!(dir_as_conv.is_dir());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn persist_queue_never_allows_stale_snapshot_to_overwrite_newer_snapshot() {
    let dir = std::env::temp_dir().join(format!(
        "ewe-agent-persist-order-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("conversations.json");

    let mut mgr = AgentManager::load_or_new(&path);
    mgr.record_user_turn("session-1", None, None, "msg-1".into());
    let snap1 = mgr.prepare_disk_snapshot().expect("snap1");

    mgr.record_user_turn("session-1", None, None, "msg-2".into());
    let snap2 = mgr.prepare_disk_snapshot().expect("snap2");

    // 模拟并发乱序：更新的 snap2 先落盘，更旧的 snap1 后到达串行队列
    snap2.persist_sync();
    let done1 = snap1.persist_async();
    let _ = done1.await;

    let reloaded = AgentManager::load_or_new(&path);
    let msgs = &reloaded.get("session-1").unwrap().messages;
    assert_eq!(msgs.len(), 2, "stale snapshot must never overwrite newer snapshot");
    assert_eq!(msgs[0].content, "msg-1");
    assert_eq!(msgs[1].content, "msg-2");

    // 继续通过异步串行队列写入 snap3 并等待完成
    mgr.record_user_turn("session-1", None, None, "msg-3".into());
    let snap3 = mgr.prepare_disk_snapshot().expect("snap3");
    let _ = snap3.persist_async().await;

    let reloaded2 = AgentManager::load_or_new(&path);
    assert_eq!(reloaded2.get("session-1").unwrap().messages.len(), 3);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn incremental_delta_token_estimate_matches_full_estimate_and_broadcast_strips_transcript() {
    let mut mgr = AgentManager::new();
    let (tid, _) = mgr.record_user_turn("t-inc", None, None, "hello world".into());
    for chunk in ["你", "好", "，这是", "一段流式", "输出内容！"] {
        mgr.append_assistant_delta("t-inc", &tid, chunk);
    }
    let conv = mgr.get("t-inc").unwrap();
    assert_eq!(conv.context_tokens, estimate_tokens(&conv.messages));

    let run = mgr.register_hosted_subagent_run(
        "t-inc",
        &tid,
        None,
        "Worker".into(),
        Some("worker".into()),
        None,
        "bs-sub-inc".into(),
        Some("bt-sub-inc".into()),
        Some("claude".into()),
        Some("local".into()),
        Some("read_only".into()),
        false,
        None,
        Some("do work".into()),
    );
    mgr.append_subagent_delta("t-inc", &run.id, "bt-sub-inc", "huge secret transcript");

    let broadcast = mgr.get("t-inc").unwrap().to_broadcast_json();
    assert_eq!(broadcast["id"], "t-inc");
    let runs = broadcast["subagent_runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["id"], run.id);
    assert!(
        runs[0].get("transcript").is_none(),
        "broadcast JSON must not include subagent transcript: {}",
        runs[0]
    );
    assert_eq!(runs[0]["transcript_count"], 2);
}

#[tokio::test]
async fn streaming_deltas_coalesce_within_time_window_and_flush_all_text() {
    use crate::bridge::BridgeStreamFrame;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let manager = Arc::new(Mutex::new(AgentManager::new()));
    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
    let notify_count = Arc::new(AtomicUsize::new(0));
    let notify_clone = Arc::clone(&notify_count);
    let on_changed: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        notify_clone.fetch_add(1, Ordering::SeqCst);
    });

    let (turn_id, _) = manager
        .lock()
        .unwrap()
        .record_user_turn("conv-stream", None, None, "go".into());
    let (out_tx, _out_rx) = mpsc::unbounded_channel();
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let stream = BridgeStream::new(7, out_tx, in_rx);

    spawn_turn_stream_consumer_with_session_streams(
        "conv-stream".into(),
        turn_id.clone(),
        stream,
        None,
        Arc::clone(&manager),
        Arc::clone(&snapshots),
        Arc::clone(&streams),
        None,
        None,
        on_changed,
    );

    // 重置初始注册产生的通知计数，随后按 10ms 间隔发送 10 个 text_delta（队列每次收完即空）
    notify_count.store(0, Ordering::SeqCst);
    for seq in 1..=10u64 {
        let frame = serde_json::to_vec(&json!({
            "seq": seq,
            "event": { "type": "text_delta", "text": format!("t{seq}-") }
        }))
        .unwrap();
        in_tx.send(BridgeStreamFrame::Data(frame)).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // 等待一个合并时间窗，确保尾帧被定时器自动冲刷（即使流尚未结束）
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    let notifies_during_stream = notify_count.load(Ordering::SeqCst);
    assert!(
        notifies_during_stream >= 2 && notifies_during_stream <= 5,
        "10 deltas over 100ms should coalesce into 2..=5 publishes, got {notifies_during_stream}"
    );

    let snap = snapshots
        .lock()
        .unwrap()
        .get(crate::snapshot::topics::AGENTS)
        .expect("AGENTS snapshot published");
    let msgs = snap["conversation"]["messages"].as_array().unwrap();
    let assistant_text = msgs.last().unwrap()["content"].as_str().unwrap();
    assert_eq!(assistant_text, "t1-t2-t3-t4-t5-t6-t7-t8-t9-t10-");

    drop(in_tx);
}
