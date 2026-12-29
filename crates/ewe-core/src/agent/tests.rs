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
            let (_in_tx, in_rx) = mpsc::channel(64);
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
        stream_hold: Arc<Mutex<Vec<mpsc::Sender<crate::bridge::BridgeStreamFrame>>>>,
    }

    impl Bridge for ResumeBridge {
        fn name(&self) -> &'static str {
            "resume-mock"
        }

        fn endpoint(&self) -> String {
            "mock://resume".into()
        }

        fn rpc(&self, method: &str, params: Value) -> crate::bridge::BoxFuture<'_, Result<Value>> {
            let m = method.to_string();
            let handle_path = self.handle_path.clone();
            let seen = Arc::clone(&self.seen_pre_start_token);
            let fail = self.fail_turn_start;
            Box::pin(async move {
                if m == "agent.turn_start" {
                    assert_eq!(params["session_id"], "bs-parent");
                    assert_eq!(params["access"], "read_only");
                    assert!(params.get("text").is_none());
                    let blocks = params["prompt"].as_array().unwrap();
                    assert_eq!(blocks.len(), 1);
                    assert_eq!(blocks[0]["type"], "text");
                    let text = blocks[0]["text"].as_str().unwrap();
                    assert!(text.starts_with("[系统自动唤醒]"));
                    assert!(text.contains("[worker] Worker（run=run-1，state=completed）"));
                    assert!(text.contains("摘要：Done"));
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
                let (in_tx, in_rx) = mpsc::channel(64);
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
            allow_handoff_tools: false,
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
    let (in_tx, in_rx) = mpsc::channel(64);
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
        in_tx.send(BridgeStreamFrame::Data(frame)).await.unwrap();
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

#[test]
fn record_spawned_initial_turn_preserves_focus_and_depth_until_user_takeover() {
    let mut mgr = AgentManager::new();
    let _ = mgr.record_user_turn("conv-main", None, None, "main chat".into());
    assert_eq!(mgr.active_conversation_id(), "conv-main");

    let mut child = Conversation::new("conv-child");
    child.origin = ThreadOrigin::Spawned {
        parent_thread_id: "conv-main".into(),
        parent_tool_call_id: Some("tc-spawn".into()),
    };
    child.orchestration_depth = 2;
    mgr.conversations.insert("conv-child".into(), child);

    let (_tid, spawned) = mgr.record_spawned_initial_turn(
        "conv-child",
        Some("@coordinator".into()),
        "initial delegated task".into(),
    );
    assert_eq!(mgr.active_conversation_id(), "conv-main");
    assert_eq!(spawned.orchestration_depth, 2);
    assert_eq!(spawned.active_bot_tag.as_deref(), Some("coordinator"));
    assert_eq!(spawned.messages.len(), 1);
    assert_eq!(spawned.messages[0].content, "initial delegated task");

    let (_tid2, taken_over) =
        mgr.record_user_turn("conv-child", None, None, "user reply".into());
    assert_eq!(mgr.active_conversation_id(), "conv-child");
    assert_eq!(taken_over.orchestration_depth, 0);
    assert_eq!(taken_over.messages.len(), 2);
}

#[tokio::test]
async fn agent_send_and_steer_reject_path_traversal_conversation_id_for_attachments() {
    use crate::host::HostModule;

    let base = std::env::temp_dir().join(format!(
        "ewe-att-traversal-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let attachments_root = base.join("attachments");
    let escape_abs = base.join("escaped-abs");
    let escape_rel = base.join("escaped-rel");

    let manager = Arc::new(Mutex::new(AgentManager::new()));
    let projects = Arc::new(Mutex::new(ProjectStore::new()));
    let bots = Arc::new(Mutex::new(BotStore::new()));
    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let module = AgentModule::new(
        Arc::clone(&manager),
        projects,
        bots,
        snapshots,
        None,
        Arc::new(|| {}),
    )
    .with_attachments_root(attachments_root.clone());
    let mut reg = HostRegistry::new();
    module.register(&mut reg);

    // "hello" base64 = "aGVsbG8="
    let attachment = json!([{
        "name": "note.txt",
        "mimeType": "text/plain",
        "data": "aGVsbG8="
    }]);

    let bad_ids = [
        "../escaped-rel".to_string(),
        "../../.ssh".to_string(),
        escape_abs.to_string_lossy().into_owned(),
        "..\\escaped-win".to_string(),
        "sub/nested".to_string(),
        "..".to_string(),
        ".".to_string(),
        "a".repeat(97),
    ];

    for method in [host_methods::AGENT_SEND, host_methods::AGENT_STEER] {
        for bad_id in &bad_ids {
            let err = reg
                .call(
                    method,
                    json!({
                        "conversationId": bad_id,
                        "text": "hi",
                        "attachments": attachment,
                    }),
                )
                .await
                .expect_err(&format!("{method} must reject bad conversationId={bad_id:?}"));
            assert!(
                err.to_string().contains("conversationId"),
                "unexpected error for {bad_id:?}: {err}"
            );
        }
    }

    assert!(!escape_abs.exists(), "must not create absolute escaped dir");
    assert!(!escape_rel.exists(), "must not create relative escaped dir");
    assert!(
        !attachments_root.exists(),
        "must not create attachments_root on rejected requests"
    );

    // 直接调用 write_attachments 也必须拦截非法 conversation_id
    let incoming = vec![IncomingAttachment {
        name: "note.txt".into(),
        mime: "text/plain".into(),
        data: b"hello".to_vec(),
        size: 5,
    }];
    assert!(write_attachments(&attachments_root, "../escaped-rel", &incoming).is_err());
    assert!(
        write_attachments(
            &attachments_root,
            &escape_abs.to_string_lossy(),
            &incoming
        )
        .is_err()
    );
    assert!(!escape_abs.exists());
    assert!(!escape_rel.exists());

    // 合法 conversationId 正常落盘在 attachments_root/<conversation_id>/ 下
    let ok = reg
        .call(
            host_methods::AGENT_SEND,
            json!({
                "conversationId": "conv_ok-123",
                "text": "legit",
                "attachments": attachment,
            }),
        )
        .await
        .expect("valid conversationId should succeed");
    let saved_path = PathBuf::from(
        ok["conversation"]["messages"][0]["attachments"][0]["path"]
            .as_str()
            .expect("attachment path"),
    );
    assert!(saved_path.starts_with(attachments_root.join("conv_ok-123")));
    assert_eq!(std::fs::read(&saved_path).unwrap(), b"hello");

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn agent_steer_queued_preserves_running_turn_orchestrator_token() {
    use crate::host::HostModule;
    use crate::orchestrator::{
        OrchestratorEndpoint, OrchestratorHandleFile, orchestrator_handle_path,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    struct SteerBridge {
        steer_response: Arc<Mutex<Value>>,
        events_tx: broadcast::Sender<DomainEvent>,
        stream_hold: Arc<Mutex<Vec<mpsc::Sender<crate::bridge::BridgeStreamFrame>>>>,
    }

    impl Bridge for SteerBridge {
        fn name(&self) -> &'static str {
            "steer-mock"
        }

        fn endpoint(&self) -> String {
            "mock://steer".into()
        }

        fn rpc(&self, method: &str, _params: Value) -> crate::bridge::BoxFuture<'_, Result<Value>> {
            let m = method.to_string();
            let steer_resp = self.steer_response.lock().unwrap().clone();
            Box::pin(async move {
                match m.as_str() {
                    "agent.profile_list" => Ok(json!({
                        "items": [{
                            "profile_id": "claude",
                            "available": true,
                            "auth_status": "ready"
                        }]
                    })),
                    "agent.session_open" => Ok(json!({ "session_id": "backend-steer-1" })),
                    "agent.turn_start" => Ok(json!({ "turn_id": "turn-running-1" })),
                    "agent.turn_steer" => Ok(steer_resp),
                    _ => Ok(json!({ "ok": true })),
                }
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
                let (in_tx, in_rx) = mpsc::channel(64);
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
        "ewe-agent-steer-token-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let manager = Arc::new(Mutex::new(AgentManager::new()));
    let projects = Arc::new(Mutex::new(ProjectStore::new()));
    let bots = Arc::new(Mutex::new(BotStore::new()));
    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
    let steer_response = Arc::new(Mutex::new(json!({ "mode": "queued" })));
    let (events_tx, _) = broadcast::channel(8);
    let bridge: Arc<dyn Bridge> = Arc::new(SteerBridge {
        steer_response: Arc::clone(&steer_response),
        events_tx,
        stream_hold: Arc::new(Mutex::new(Vec::new())),
    });

    let orch = OrchestratorEndpoint::start(
        base.clone(),
        Arc::clone(&manager),
        Arc::clone(&bots),
        Arc::clone(&snapshots),
        Arc::clone(&streams),
        Some(Arc::clone(&bridge)),
        None,
        None,
        None,
        Arc::new(|| {}),
    )
    .await
    .unwrap();

    let module = AgentModule::new(
        Arc::clone(&manager),
        projects,
        bots,
        snapshots,
        Some(bridge),
        Arc::new(|| {}),
    )
    .with_orchestrator(Arc::clone(&orch));
    let mut reg = HostRegistry::new();
    module.register(&mut reg);

    // 1. 发起第 1 轮对话，签发并绑定 turn-running-1 令牌
    let send_res = reg
        .call(
            host_methods::AGENT_SEND,
            json!({
                "conversationId": "conv-steer",
                "text": "start turn 1"
            }),
        )
        .await
        .expect("send turn 1");
    assert_eq!(send_res["turnId"], "turn-running-1");

    let handle_path = orchestrator_handle_path(&base, "conv-steer");
    let h1: OrchestratorHandleFile =
        serde_json::from_str(&std::fs::read_to_string(&handle_path).unwrap()).unwrap();
    assert_eq!(h1.turn_id, "turn-running-1");

    let check_tools_list = |token: String| {
        let addr = orch.addr();
        async move {
            let mut conn = TcpStream::connect(addr).await.unwrap();
            let body = serde_json::to_vec(&json!({ "method": "tools/list", "params": {} })).unwrap();
            let req = format!(
                "POST /rpc HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            conn.write_all(req.as_bytes()).await.unwrap();
            conn.write_all(&body).await.unwrap();
            let mut resp = String::new();
            conn.read_to_string(&mut resp).await.unwrap();
            resp
        }
    };
    assert!(check_tools_list(h1.token.clone()).await.starts_with("HTTP/1.1 200"));

    // 2. AGENT_STEER 命中 queued 模式：不得覆盖正在运行的 turn-running-1 令牌与句柄文件
    let steer_queued = reg
        .call(
            host_methods::AGENT_STEER,
            json!({
                "conversationId": "conv-steer",
                "text": "queued follow-up"
            }),
        )
        .await
        .expect("steer queued");
    assert_eq!(steer_queued["mode"], "queued");

    let h1_after_queued: OrchestratorHandleFile =
        serde_json::from_str(&std::fs::read_to_string(&handle_path).unwrap()).unwrap();
    assert_eq!(h1_after_queued.token, h1.token);
    assert_eq!(h1_after_queued.turn_id, "turn-running-1");
    assert!(check_tools_list(h1.token.clone()).await.starts_with("HTTP/1.1 200"));

    // 3. AGENT_STEER 实际开启新轮次（非 queued）：必须为新 turn_id 签发新令牌
    *steer_response.lock().unwrap() = json!({
        "mode": "started",
        "turn_id": "turn-steered-2"
    });
    let steer_started = reg
        .call(
            host_methods::AGENT_STEER,
            json!({
                "conversationId": "conv-steer",
                "text": "start new turn via steer"
            }),
        )
        .await
        .expect("steer started");
    assert_eq!(steer_started["turnId"], "turn-steered-2");

    let h2: OrchestratorHandleFile =
        serde_json::from_str(&std::fs::read_to_string(&handle_path).unwrap()).unwrap();
    assert_eq!(h2.turn_id, "turn-steered-2");
    assert_ne!(h2.token, h1.token);
    assert!(check_tools_list(h2.token.clone()).await.starts_with("HTTP/1.1 200"));
    assert!(check_tools_list(h1.token).await.starts_with("HTTP/1.1 401"));

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn attachment_size_limits_enforce_pre_decode_single_total_and_count_caps() {
    use crate::host::HostModule;

    // 1. 精确边界：encoded_base64_exceeds_limit 区分恰等于上限与超出 1 字节
    // 3 bytes -> 4 base64 chars ("AAAA")；4 bytes -> 8 chars ("AAAAAA==")
    assert!(!encoded_base64_exceeds_limit("AAAA", 3));
    assert!(encoded_base64_exceeds_limit("AAAAAA==", 3));
    assert!(!encoded_base64_exceeds_limit("data:image/png;base64,AAAA", 3));
    assert!(encoded_base64_exceeds_limit(
        "data:image/png;base64,AAAAAA==",
        3
    ));
    assert!(!encoded_base64_exceeds_limit("AA\nAA\r\n", 3));
    assert!(encoded_base64_exceeds_limit("AA\nAAAA==\n", 3));

    let base = std::env::temp_dir().join(format!(
        "ewe-att-limits-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let attachments_root = base.join("attachments");

    let manager = Arc::new(Mutex::new(AgentManager::new()));
    let projects = Arc::new(Mutex::new(ProjectStore::new()));
    let bots = Arc::new(Mutex::new(BotStore::new()));
    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let module = AgentModule::new(
        Arc::clone(&manager),
        projects,
        bots,
        snapshots,
        None,
        Arc::new(|| {}),
    )
    .with_attachments_root(attachments_root.clone());
    let mut reg = HostRegistry::new();
    module.register(&mut reg);

    // 2. 单文件超 10 MiB：构造含非法 base64 字符的超大负载，验证在 base64 解码前即被单文件上限拦截
    let oversize_chars = (MAX_ATTACHMENT_BYTES as usize + 1).div_ceil(3) * 4;
    let oversize_invalid_b64 = "!".repeat(oversize_chars);
    let err_single = reg
        .call(
            host_methods::AGENT_SEND,
            json!({
                "conversationId": "conv-limits",
                "text": "too big",
                "attachments": [{
                    "name": "huge.png",
                    "mimeType": "image/png",
                    "data": oversize_invalid_b64
                }]
            }),
        )
        .await
        .expect_err("oversize single attachment must be rejected before decoding");
    assert!(
        err_single.to_string().contains("超过单文件上限"),
        "expected pre-decode single-file limit error, got: {err_single}"
    );

    // 3. 总大小超 20 MiB：两个 8 MiB 合法附件 + 第三个 5 MiB 非法 base64，在解码第三个前即被总大小上限拦截
    let eight_mb_chars = (8 * 1024 * 1024usize).div_ceil(3) * 4;
    let eight_mb_b64 = "A".repeat(eight_mb_chars);
    let five_mb_chars = (5 * 1024 * 1024usize).div_ceil(3) * 4;
    let five_mb_invalid_b64 = "!".repeat(five_mb_chars);
    let err_total = reg
        .call(
            host_methods::AGENT_SEND,
            json!({
                "conversationId": "conv-limits",
                "text": "too big total",
                "attachments": [
                    { "name": "a.png", "mimeType": "image/png", "data": eight_mb_b64 },
                    { "name": "b.png", "mimeType": "image/png", "data": eight_mb_b64 },
                    { "name": "c.png", "mimeType": "image/png", "data": five_mb_invalid_b64 }
                ]
            }),
        )
        .await
        .expect_err("oversize total attachments must be rejected before decoding");
    assert!(
        err_total.to_string().contains("附件总大小超过上限"),
        "expected pre-decode total limit error, got: {err_total}"
    );

    // 4. 附件数量超上限（11 > 10）：循环前直接拦截
    let eleven: Vec<Value> = (0..=MAX_ATTACHMENTS_PER_MESSAGE)
        .map(|i| json!({ "name": format!("f{i}.png"), "mimeType": "image/png", "data": "!!!" }))
        .collect();
    let err_count = reg
        .call(
            host_methods::AGENT_SEND,
            json!({
                "conversationId": "conv-limits",
                "text": "too many",
                "attachments": eleven
            }),
        )
        .await
        .expect_err("too many attachments must be rejected before decoding");
    assert!(
        err_count.to_string().contains("最多附带"),
        "expected count limit error, got: {err_count}"
    );

    // 5. 正常 2 MiB 图片（曾超过旧 2 MiB WebSocket 帧上限的典型高清截图）能够正常解码并落盘
    let two_mb_chars = (2 * 1024 * 1024usize).div_ceil(3) * 4;
    let two_mb_b64 = "A".repeat(two_mb_chars);
    let ok = reg
        .call(
            host_methods::AGENT_SEND,
            json!({
                "conversationId": "conv-limits",
                "text": "2mb screenshot",
                "attachments": [{
                    "name": "screenshot.png",
                    "mimeType": "image/png",
                    "data": two_mb_b64
                }]
            }),
        )
        .await
        .expect("2 MiB attachment should succeed");
    let saved_size = ok["conversation"]["messages"][0]["attachments"][0]["size"]
        .as_u64()
        .expect("attachment size");
    assert!(saved_size >= 2 * 1024 * 1024);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn multi_scope_active_slots_isolate_ewe_from_main_workbench_and_scan_all_dev_grants() {
    let mut mgr = AgentManager::new();
    let chat = mgr.create_new_session_with_scope(None, SessionScope::Chat, None);
    let code = mgr.create_new_session_with_scope(None, SessionScope::Code, None);
    assert_eq!(mgr.active_conversation_id(), code.id);
    assert_eq!(mgr.active_by_scope().chat, chat.id);
    assert_eq!(mgr.active_by_scope().code, code.id);

    // Switching back to Chat restores Chat's active session
    mgr.sync_workbench_scope(SessionScope::Chat);
    assert_eq!(mgr.active_conversation_id(), chat.id);

    // Selecting / sending in Ewe scope MUST NOT hijack main workbench active_conversation_id
    let ewe = mgr.select_session_with_scope(None, None, Some(SessionScope::Ewe), Some("ewe".into()));
    assert_eq!(mgr.active_by_scope().ewe, ewe.id);
    assert_eq!(mgr.active_conversation_id(), chat.id);

    let _ = mgr.record_user_turn(&ewe.id, None, Some("ewe".into()), "inspect header".into());
    assert_eq!(mgr.active_by_scope().ewe, ewe.id);
    assert_eq!(mgr.active_conversation_id(), chat.id);

    // Entering Studio (Ewe) mode in the main workbench projects active_by_scope.ewe
    mgr.sync_workbench_scope(SessionScope::Ewe);
    assert_eq!(mgr.active_conversation_id(), ewe.id);
    let coord = mgr.select_session_with_scope(
        None,
        None,
        Some(SessionScope::Ewe),
        Some("coordinator".into()),
    );
    assert_eq!(mgr.active_by_scope().ewe, coord.id);
    assert_eq!(mgr.active_conversation_id(), coord.id);

    // Returning to Chat restores Chat's active session cleanly
    mgr.sync_workbench_scope(SessionScope::Chat);
    assert_eq!(mgr.active_conversation_id(), chat.id);

    // Active DevTools grants across all scopes (including background Ewe session) are visible
    mgr.set_dev_session_context(
        &ewe.id,
        DevSessionPromptContext {
            instance_id: "inst-1".into(),
            view_id: "v1".into(),
            block_id: "pane-chat".into(),
            scope: "inspect,draft".into(),
            sdk_path: PathBuf::from("/tmp/ewe.d.ts"),
            skill_path: PathBuf::from("/tmp/skills"),
            handle_path: Some(PathBuf::from("/tmp/handle-ewe.json")),
        },
    );
    mgr.set_dev_session_context(
        &code.id,
        DevSessionPromptContext {
            instance_id: "inst-1".into(),
            view_id: "v1".into(),
            block_id: "workspace-side".into(),
            scope: "inspect".into(),
            sdk_path: PathBuf::from("/tmp/ewe.d.ts"),
            skill_path: PathBuf::from("/tmp/skills"),
            handle_path: Some(PathBuf::from("/tmp/handle-code.json")),
        },
    );
    let all_grants = mgr.all_dev_session_contexts();
    assert_eq!(all_grants.len(), 2);
    assert!(all_grants.iter().any(|(sid, _)| sid == &ewe.id));
    assert!(all_grants.iter().any(|(sid, _)| sid == &code.id));
}

#[test]
fn legacy_v2_conversations_file_is_backed_up_to_v2_bak_and_cleanly_initialized() {
    let dir = std::env::temp_dir().join(format!(
        "ewe-v2-backup-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("conversations.json");
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&json!({
            "schema_version": 2,
            "conversations": [
                { "id": "legacy-studio-1", "scope": "studio", "title": "Old Studio" }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let mgr = AgentManager::load_or_new(&path);
    assert!(mgr.sessions().is_empty());
    assert!(dir.join("conversations.v2.bak.json").is_file());
    let persisted: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(persisted["schema_version"], CONVERSATIONS_SCHEMA_VERSION);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ewe_multi_turn_with_real_local_machine_id_keeps_orchestrator_mcp_and_routes_configured_backend() {
    use crate::bridge::BridgeStreamFrame;
    use crate::host::HostModule;
    use crate::model_families::{ModelCatalogStore, ModelFamilyStore, new_settings_file_lock};
    use crate::orchestrator::OrchestratorEndpoint;
    use crate::trust::ProjectTrustStore;

    struct LocalUlidBridge {
        local_mid: String,
        open_calls: Arc<Mutex<Vec<Value>>>,
        turn_counter: Arc<Mutex<u32>>,
        events_tx: broadcast::Sender<DomainEvent>,
        stream_hold: Arc<Mutex<Vec<mpsc::Sender<BridgeStreamFrame>>>>,
    }

    impl Bridge for LocalUlidBridge {
        fn name(&self) -> &'static str {
            "local-ulid-mock"
        }

        fn endpoint(&self) -> String {
            "mock://local-ulid".into()
        }

        fn machine_id(&self) -> Option<String> {
            Some(self.local_mid.clone())
        }

        fn rpc(&self, method: &str, params: Value) -> crate::bridge::BoxFuture<'_, Result<Value>> {
            let m = method.to_string();
            let local_mid = self.local_mid.clone();
            let open_calls = Arc::clone(&self.open_calls);
            let turn_counter = Arc::clone(&self.turn_counter);
            Box::pin(async move {
                match m.as_str() {
                    "agent.profile_list" => Ok(json!({
                        "machine_id": local_mid,
                        "items": [
                            { "profile_id": "claude-code-acp", "available": true, "auth_status": "ready" },
                            { "profile_id": "codex-acp", "available": true, "auth_status": "ready" }
                        ]
                    })),
                    "agent.session_open" => {
                        open_calls.lock().unwrap().push(params);
                        Ok(json!({
                            "session_id": "bs-ewe-local-1",
                            "machine_id": local_mid,
                        }))
                    }
                    "agent.turn_start" => {
                        let mut c = turn_counter.lock().unwrap();
                        *c += 1;
                        Ok(json!({ "turn_id": format!("bt-ewe-{}", *c) }))
                    }
                    _ => Ok(json!({ "ok": true })),
                }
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
                let (in_tx, in_rx) = mpsc::channel(32);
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
        "ewe-local-mid-regression-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    let settings_path = base.join("settings.json");
    std::fs::write(
        &settings_path,
        serde_json::to_string_pretty(&json!({
            "default_ewe_profile": "codex-acp"
        }))
        .unwrap(),
    )
    .unwrap();

    let manager = Arc::new(Mutex::new(AgentManager::new()));
    let projects = Arc::new(Mutex::new(ProjectStore::new()));
    let bots = Arc::new(Mutex::new(BotStore::new()));
    bots.lock().unwrap().load_builtin_ewe().unwrap();
    bots.lock().unwrap().load_builtin_coordinator().unwrap();
    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));

    let local_mid = "m_01JQTESTLOCALWORKER".to_string();
    let mut catalog_store = ModelCatalogStore::new();
    catalog_store.set_local_machine_id(Some(local_mid.clone()));
    catalog_store.ingest_profile_list(
        Some(&local_mid),
        &json!({
            "machine_id": local_mid,
            "items": [
                { "profile_id": "claude-code-acp", "available": true, "auth_status": "ready" },
                { "profile_id": "codex-acp", "available": true, "auth_status": "ready" }
            ]
        }),
    );
    let model_catalog = Arc::new(Mutex::new(catalog_store));
    let model_families = Arc::new(Mutex::new(ModelFamilyStore::new(
        settings_path,
        None,
        new_settings_file_lock(),
        false,
    )));
    let trust = Arc::new(Mutex::new(ProjectTrustStore::load_or_new(
        base.join("trust.json"),
    )));

    let open_calls = Arc::new(Mutex::new(Vec::new()));
    let (events_tx, _) = broadcast::channel(8);
    let bridge: Arc<dyn Bridge> = Arc::new(LocalUlidBridge {
        local_mid: local_mid.clone(),
        open_calls: Arc::clone(&open_calls),
        turn_counter: Arc::new(Mutex::new(0)),
        events_tx,
        stream_hold: Arc::new(Mutex::new(Vec::new())),
    });

    let orch = OrchestratorEndpoint::start(
        base.clone(),
        Arc::clone(&manager),
        Arc::clone(&bots),
        Arc::clone(&snapshots),
        Arc::clone(&streams),
        Some(Arc::clone(&bridge)),
        Some(Arc::clone(&model_families)),
        Some(Arc::clone(&model_catalog)),
        Some(Arc::clone(&trust)),
        Arc::new(|| {}),
    )
    .await
    .unwrap();

    let module = AgentModule::new(
        Arc::clone(&manager),
        projects,
        bots,
        snapshots,
        Some(bridge),
        Arc::new(|| {}),
    )
    .with_model_families(model_families, model_catalog, trust)
    .with_orchestrator(Arc::clone(&orch));
    let mut reg = HostRegistry::new();
    module.register(&mut reg);

    // Turn 1: fresh @ewe conversation should route to configured default_ewe_profile ("codex-acp")
    // and attach ewe-orchestrator MCP, saving conv.machine_id = Some("m_01JQTESTLOCALWORKER").
    let t1 = reg
        .call(
            host_methods::AGENT_SEND,
            json!({
                "conversationId": "conv-ewe-local",
                "scope": "ewe",
                "botTag": "ewe",
                "text": "glass layer question"
            }),
        )
        .await
        .expect("turn 1");
    assert_eq!(t1["turnId"], "bt-ewe-1");
    assert_eq!(
        manager
            .lock()
            .unwrap()
            .get("conv-ewe-local")
            .unwrap()
            .machine_id
            .as_deref(),
        Some(local_mid.as_str())
    );
    {
        let opens = open_calls.lock().unwrap();
        assert_eq!(opens.len(), 1);
        assert_eq!(opens[0]["profile_id"], "codex-acp");
        let mcps = opens[0]["mcp_servers"].as_array().expect("mcp_servers on turn 1");
        assert!(mcps.iter().any(|m| m["name"] == "ewe-orchestrator"));
    }

    // Simulate Turn 1 completion revoking turn 1 token
    orch.revoke_turn_token("conv-ewe-local", Some("bt-ewe-1"));
    assert!(!orch.has_active_token("conv-ewe-local"));

    // Turn 2: conv.machine_id is now m_01JQTESTLOCALWORKER (local worker, NOT "local").
    // Must STILL be treated as local: reissues orchestrator token and reuses existing session
    // without reopening a no-MCP backend session!
    let t2 = reg
        .call(
            host_methods::AGENT_SEND,
            json!({
                "conversationId": "conv-ewe-local",
                "scope": "ewe",
                "botTag": "ewe",
                "text": "please adjust it"
            }),
        )
        .await
        .expect("turn 2");
    assert_eq!(t2["turnId"], "bt-ewe-2");
    assert!(
        orch.has_active_token_for_turn("conv-ewe-local", "bt-ewe-2"),
        "Turn 2 must keep ewe-orchestrator active for local machine_id"
    );
    assert_eq!(
        open_calls.lock().unwrap().len(),
        1,
        "Turn 2 must NOT reopen backend session without ewe-orchestrator MCP"
    );

    // Remote machine (different from local_mid) must still be fail-closed (no orchestrator MCP)
    let remote_t = reg
        .call(
            host_methods::AGENT_SEND,
            json!({
                "conversationId": "conv-ewe-remote",
                "scope": "ewe",
                "botTag": "ewe",
                "machineId": "m_OTHER_REMOTE_BOX",
                "text": "remote turn"
            }),
        )
        .await
        .expect("remote turn");
    assert_eq!(remote_t["turnId"], "bt-ewe-3");
    assert!(!orch.has_active_token("conv-ewe-remote"));
    {
        let opens = open_calls.lock().unwrap();
        assert_eq!(opens.len(), 2);
        assert!(opens[1].get("mcp_servers").is_none());
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn disallowed_subagent_rule_blocks_native_agent_tools_but_allows_orchestrator_mcp() {
    let disallowed = vec!["write".into(), "edit".into(), "subagent".into()];
    assert!(super::module::is_tool_disallowed(
        &disallowed,
        Some("subagent"),
        "Agent"
    ));
    assert!(super::module::is_tool_disallowed(
        &disallowed,
        Some("other"),
        "Agent: coordinator"
    ));
    assert!(super::module::is_tool_disallowed(
        &disallowed,
        None,
        "Task"
    ));
    assert!(!super::module::is_tool_disallowed(
        &disallowed,
        Some("other"),
        "mcp__ewe-orchestrator__thread_spawn"
    ));
    assert!(!super::module::is_tool_disallowed(
        &disallowed,
        Some("mcp"),
        "ewe-orchestrator/thread_spawn"
    ));
    assert!(!super::module::is_tool_disallowed(
        &disallowed,
        Some("read"),
        "read_file"
    ));
    assert!(!super::module::is_tool_disallowed(
        &["subagent".into()],
        Some("mcp"),
        "mcp__ewe-orchestrator__handoff_commit"
    ));
}

#[tokio::test]
async fn lonewolf_midturn_turn_limit_steers_rotates_preserves_devtools_and_auto_resumes() {
    use crate::orchestrator::OrchestratorEndpoint;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let base = std::env::temp_dir().join(format!(
        "ewe-lw-e2e-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();

    let manager = Arc::new(Mutex::new(AgentManager::new()));
    manager.lock().unwrap().set_state_dir(base.clone());
    let bots = Arc::new(Mutex::new(BotStore::new()));
    bots.lock().unwrap().load_builtin_lonewolf().unwrap();
    manager
        .lock()
        .unwrap()
        .sync_bot_policies(&bots.lock().unwrap());
    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
    let session_streams = SessionStreamMap::new();

    // 初始化独狼会话（max_turns_per_epoch = 3 便于单测快速命中）并绑定 DevTools 上下文
    let conv_id = "session-lw-e2e".to_string();
    {
        let mut guard = manager.lock().unwrap();
        let mut conv = Conversation::new(&conv_id);
        conv.scope = SessionScope::Ewe;
        conv.active_bot_tag = Some("lonewolf".into());
        conv.thread_type = "lonewolf".into();
        conv.model = Some("claude-opus".into());
        conv.ensure_lone_wolf_mode(Some(LoneWolfPolicy {
            max_context_tokens: 200_000,
            min_context_tokens_for_turn_handoff: 0,
            max_turns_per_epoch: 3,
            hard_max_turns_per_epoch: 10,
            steer_grace_steps: 2,
            max_auto_handoffs_per_run: 5,
            max_retained_epochs: 10,
        }));
        guard.conversations.insert(conv_id.clone(), conv);
        guard.set_session_l1_skills_catalog(
            &conv_id,
            Some("[Available Skills]\n- ui-spec: UI 编写规范".into()),
        );
        guard.set_backend_binding(
            &conv_id,
            "bs-epoch-1".into(),
            Some("local".into()),
            Some("claude".into()),
            None,
        );
        guard.set_dev_session_context(
            &conv_id,
            DevSessionPromptContext {
                instance_id: "inst-1".into(),
                view_id: "view-1".into(),
                block_id: "pane-chat".into(),
                scope: "inspect".into(),
                sdk_path: base.join("ewe.d.ts"),
                skill_path: base.join("SKILL.md"),
                handle_path: Some(base.join("dev-handle.json")),
            },
        );
    }

    let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let open_counter = Arc::new(AtomicUsize::new(1));
    let steer_notify = Arc::new(tokio::sync::Notify::new());
    let resume_turn_notify = Arc::new(tokio::sync::Notify::new());

    struct LwMockBridge {
        calls: Arc<Mutex<Vec<(String, Value)>>>,
        open_counter: Arc<AtomicUsize>,
        steer_notify: Arc<tokio::sync::Notify>,
        resume_turn_notify: Arc<tokio::sync::Notify>,
        events_tx: broadcast::Sender<DomainEvent>,
    }

    impl Bridge for LwMockBridge {
        fn name(&self) -> &'static str {
            "lw-mock"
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
            let counter = Arc::clone(&self.open_counter);
            let steer_n = Arc::clone(&self.steer_notify);
            let resume_n = Arc::clone(&self.resume_turn_notify);
            Box::pin(async move {
                match m.as_str() {
                    "agent.turn_steer" => {
                        steer_n.notify_one();
                        Ok(json!({ "ok": true }))
                    }
                    "agent.session_open" => {
                        let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
                        Ok(json!({ "session_id": format!("bs-epoch-{n}"), "machine_id": "local" }))
                    }
                    "agent.turn_start" => {
                        resume_n.notify_one();
                        Ok(json!({ "turn_id": "bt-epoch-2" }))
                    }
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
                let (_in_tx, in_rx) = mpsc::channel(16);
                Ok(BridgeStream::new(2, out_tx, in_rx))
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

    let (ev_tx, _) = broadcast::channel(8);
    let bridge: Arc<dyn Bridge> = Arc::new(LwMockBridge {
        calls: Arc::clone(&calls),
        open_counter,
        steer_notify: Arc::clone(&steer_notify),
        resume_turn_notify: Arc::clone(&resume_turn_notify),
        events_tx: ev_tx,
    });

    let orch = OrchestratorEndpoint::start(
        base.clone(),
        Arc::clone(&manager),
        Arc::clone(&bots),
        Arc::clone(&snapshots),
        Arc::clone(&active_streams),
        Some(Arc::clone(&bridge)),
        None,
        None,
        None,
        Arc::new(|| {}),
    )
    .await
    .unwrap();

    let handle_path = orch
        .issue_turn_token(crate::orchestrator::TurnTokenSpec {
            parent_conversation_id: conv_id.clone(),
            turn_id: "bt-epoch-1".into(),
            caller_depth: 0,
            caller_bot_tag: Some("lonewolf".into()),
            caller_read_only: false,
            allow_thread_tools: false,
            allow_subagent_tools: false,
            allow_handoff_tools: true,
            require_allowlisted_bot_tag_for_thread_spawn: false,
            child_max_access: "read_only".into(),
            allowed_bots: Vec::new(),
            default_profile_id: Some("claude".into()),
            default_cwd: None,
            default_machine_id: Some("local".into()),
            dev_mcp_spec: None,
            dev_prompt_section: None,
        })
        .unwrap();
    manager
        .lock()
        .unwrap()
        .set_session_orchestrator_mcp(&conv_id, Some(handle_path));

    // 启动 Epoch #1 的流消费器
    let (out_tx, _out_rx) = mpsc::unbounded_channel();
    let (in_tx, in_rx) = mpsc::channel(64);
    let stream = BridgeStream::new(1, out_tx, in_rx);
    spawn_turn_stream_consumer_with_session_streams(
        conv_id.clone(),
        "bt-epoch-1".into(),
        stream,
        Some(Arc::clone(&bridge)),
        Arc::clone(&manager),
        Arc::clone(&snapshots),
        Arc::clone(&active_streams),
        Some(session_streams.clone()),
        Some(Arc::clone(&orch)),
        Arc::new(|| {}),
    );

    // 1. 验证批次合并计数：
    //    - 轮次 1：多个 text_delta 分片 + 两个并行运行中的 tool_call（tc-1a / tc-1b）仅计 1 轮！
    //    - 轮次 2：并行批次全部结束后，下一个工具调用（tc-2）计第 2 轮
    //    - 轮次 3：tc-2 结束后，新一段文本 + tc-3 合并计第 3 轮 -> 命中软轮次阈值！
    let frames = [
        json!({ "seq": 1, "event": { "type": "text_delta", "text": "Part 1 " } }),
        json!({ "seq": 2, "event": { "type": "text_delta", "text": "Part 2" } }),
        json!({ "seq": 3, "event": { "type": "tool_call", "tool_call_id": "tc-1a", "kind": "read", "title": "read_file", "status": "running" } }),
        json!({ "seq": 4, "event": { "type": "tool_call", "tool_call_id": "tc-1b", "kind": "read", "title": "read_file", "status": "running" } }),
        json!({ "seq": 5, "event": { "type": "tool_call", "tool_call_id": "tc-1a", "kind": "read", "title": "read_file", "status": "completed" } }),
        json!({ "seq": 6, "event": { "type": "tool_call", "tool_call_id": "tc-1b", "kind": "read", "title": "read_file", "status": "completed" } }),
        json!({ "seq": 7, "event": { "type": "tool_call", "tool_call_id": "tc-2", "kind": "edit", "title": "edit_file", "status": "running" } }),
        json!({ "seq": 8, "event": { "type": "tool_call", "tool_call_id": "tc-2", "kind": "edit", "title": "edit_file", "status": "completed" } }),
        json!({ "seq": 9, "event": { "type": "text_delta", "text": "Applying next edit" } }),
        json!({ "seq": 10, "event": { "type": "tool_call", "tool_call_id": "tc-3", "kind": "edit", "title": "edit_file", "status": "running" } }),
    ];
    for f in frames {
        in_tx
            .send(crate::bridge::BridgeStreamFrame::Data(
                serde_json::to_vec(&f).unwrap(),
            ))
            .await
            .unwrap();
    }

    tokio::time::timeout(std::time::Duration::from_secs(3), steer_notify.notified())
        .await
        .expect("mid-turn threshold must trigger agent.turn_steer");

    {
        let guard = manager.lock().unwrap();
        let lw = guard.get(&conv_id).unwrap().lone_wolf_state.unwrap();
        assert_eq!(lw.steps_in_epoch, 3, "deduplicated count must be exactly 3");
        assert_eq!(lw.phase, LoneWolfHandoffPhase::HandoffRequested);
    }

    // 2. 模拟模型响应 steer，经由真实 loopback HTTP 调用 handoff_commit(in_progress)（覆盖全链路 Bearer 认证）
    let handle_raw: crate::orchestrator::OrchestratorHandleFile = serde_json::from_str(
        &std::fs::read_to_string(crate::orchestrator::orchestrator_handle_path(&base, &conv_id))
            .unwrap(),
    )
    .unwrap();
    let mut sock = tokio::net::TcpStream::connect(orch.addr()).await.unwrap();
    let body = serde_json::to_vec(&json!({
        "method": "handoff_commit",
        "params": {
            "status": "in_progress",
            "summary": "Finished step 1, ready for step 2",
            "objective_and_constraints": "完成端到端重构",
            "done_criteria": "全部测试通过",
            "completed_items": ["完成第一阶段数据结构修改"],
            "failed_or_ruled_out": ["排除方案 A（会破坏旧格式兼容）"],
            "next_steps": ["实现第二阶段校验"],
            "suggested_skills": ["ui-spec"],
            "reference_paths": ["crates/ewe-core/src/agent/lonewolf.rs:1"],
        }
    }))
    .unwrap();
    let req = format!(
        "POST /rpc HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        orch.addr(),
        handle_raw.token,
        body.len()
    );
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    sock.write_all(req.as_bytes()).await.unwrap();
    sock.write_all(&body).await.unwrap();
    sock.flush().await.unwrap();
    let mut resp_buf = Vec::new();
    sock.read_to_end(&mut resp_buf).await.unwrap();
    let resp_str = String::from_utf8_lossy(&resp_buf);
    assert!(resp_str.contains("\"ok\":true"), "resp={resp_str}");

    // 3. 发送 turn_completed，触发同 Thread 换底 + 自动续跑！
    in_tx
        .send(crate::bridge::BridgeStreamFrame::Data(
            serde_json::to_vec(&json!({ "seq": 11, "event": { "type": "turn_completed" } }))
                .unwrap(),
        ))
        .await
        .unwrap();

    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        resume_turn_notify.notified(),
    )
    .await
    .expect("rotation must automatically invoke agent.turn_start for Epoch #2");

    // 4. 校验换底后状态：旧 session 关闭、新 session 携带 ewe-devtools + ewe-orchestrator、计数器归零、prompt 内联 handoff.md
    let recorded = calls.lock().unwrap().clone();
    assert!(recorded
        .iter()
        .any(|(m, p)| m == "agent.session_close" && p["session_id"] == "bs-epoch-1"));
    let open_call = recorded
        .iter()
        .find(|(m, _)| m == "agent.session_open")
        .expect("new session opened");
    let mcp_names: Vec<&str> = open_call.1["mcp_servers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(
        mcp_names.contains(&"ewe-devtools"),
        "DevTools MCP must be preserved across rotation: {mcp_names:?}"
    );
    assert!(
        mcp_names.contains(&"ewe-orchestrator"),
        "Handoff MCP must be attached to rotated session: {mcp_names:?}"
    );

    let start_call = recorded
        .iter()
        .find(|(m, _)| m == "agent.turn_start")
        .expect("resume turn_start invoked");
    assert_eq!(start_call.1["session_id"], "bs-epoch-2");
    let prompt_txt = start_call.1["prompt"][0]["text"].as_str().unwrap();
    assert!(prompt_txt.contains("[Handoff Context · Epoch #1 -> #2]"));
    assert!(prompt_txt.contains("前序 Epoch 轨迹"));
    assert!(prompt_txt.contains("实现第二阶段校验"));
    assert!(prompt_txt.contains("排除方案 A"));
    assert!(prompt_txt.contains("Suggested Skills"));
    assert!(prompt_txt.contains("[Available Skills]"));
    assert!(prompt_txt.contains("[DevTools Session]"));

    {
        let guard = manager.lock().unwrap();
        let conv = guard.get(&conv_id).unwrap();
        assert_eq!(conv.backend_session_id.as_deref(), Some("bs-epoch-2"));
        assert_eq!(conv.context_tokens, 0);
        let lw = conv.lone_wolf_state.unwrap();
        assert_eq!(lw.epoch, 2);
        assert_eq!(lw.steps_in_epoch, 0);
        assert_eq!(lw.auto_handoff_chain_count, 1);
        assert!(conv.messages.iter().any(|m| m.handoff_record.is_some()));
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn lonewolf_circuit_breaker_stagnation_emergency_fallback_and_crash_recovery() {
    let base = std::env::temp_dir().join(format!(
        "ewe-lw-guardrails-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();

    let manager = Arc::new(Mutex::new(AgentManager::new()));
    manager.lock().unwrap().set_state_dir(base.clone());
    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
    let (ev_tx, _) = broadcast::channel(8);
    let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let bridge: Arc<dyn Bridge> = Arc::new(MockBridge {
        calls: Arc::clone(&calls),
        events_tx: ev_tx,
    });

    // 1. 连续 5 次自动交接熔断：chain_count == 5 -> 换底后进入 PausedForUser，不发 turn_start
    let conv_cb = "session-lw-cb".to_string();
    let rec5 = HandoffRecord {
        epoch: 5,
        trigger: HandoffTrigger::TurnLimit,
        status: HandoffTaskStatus::InProgress,
        context_tokens_at_handoff: 120_000,
        steps_at_handoff: 50,
        summary: "Epoch 5 progress".into(),
        file_name: "handoff-epoch-005.md".into(),
        fallback_generated: false,
        created_at_ms: now_epoch_ms(),
        workspace_diff_hash: Some("hash-5".into()),
        git_head_sha: Some("sha-5".into()),
        first_next_step: Some("step 6".into()),
    };
    write_handoff_files(
        &base,
        &conv_cb,
        5,
        "## 1. 目标\n继续\n\n## 4. 未完成任务清单\n- [ ] step 6\n",
        10,
    )
    .unwrap();
    {
        let mut guard = manager.lock().unwrap();
        let mut conv = Conversation::new(&conv_cb);
        conv.active_bot_tag = Some("lonewolf".into());
        conv.ensure_lone_wolf_mode(None);
        let lw = conv.lone_wolf_state.as_mut().unwrap();
        lw.epoch = 5;
        lw.auto_handoff_chain_count = 5; // 已达上限 5 次
        lw.history.push(rec5.clone());
        guard.conversations.insert(conv_cb.clone(), conv);
        guard.set_backend_binding(
            &conv_cb,
            "bs-old-5".into(),
            Some("local".into()),
            Some("claude".into()),
            None,
        );
    }

    super::streams::execute_lonewolf_rotation(
        conv_cb.clone(),
        rec5,
        Arc::clone(&bridge),
        Arc::clone(&manager),
        Arc::clone(&snapshots),
        Arc::clone(&active_streams),
        None,
        None,
        Arc::new(|| {}),
    )
    .await;

    {
        let guard = manager.lock().unwrap();
        let lw = guard.get(&conv_cb).unwrap().lone_wolf_state.unwrap();
        assert_eq!(lw.epoch, 6);
        assert_eq!(lw.phase, LoneWolfHandoffPhase::PausedForUser);
        assert!(
            lw.pause_reason
                .as_deref()
                .unwrap_or("")
                .contains("连续自动交接上限")
        );
        assert_eq!(lw.pending_handoff_epoch, Some(5));
    }
    assert!(
        !calls.lock().unwrap().iter().any(|(m, _)| m == "agent.turn_start"),
        "circuit breaker must NOT auto-start turn"
    );

    // 2. 人工确认继续（execute_lonewolf_manual_resume）：清零 chain_count 并启动续跑
    let resume_res = super::streams::execute_lonewolf_manual_resume(
        conv_cb.clone(),
        Arc::clone(&bridge),
        Arc::clone(&manager),
        Arc::clone(&snapshots),
        Arc::clone(&active_streams),
        None,
        None,
        Arc::new(|| {}),
    )
    .await
    .expect("manual resume succeeds");
    assert_eq!(resume_res["ok"], true);
    {
        let guard = manager.lock().unwrap();
        let lw = guard.get(&conv_cb).unwrap().lone_wolf_state.unwrap();
        assert_eq!(lw.auto_handoff_chain_count, 0);
        assert_eq!(lw.phase, LoneWolfHandoffPhase::Resuming);
    }

    // 3. 连续两次无进展熔断（workspace_diff_hash 与 first_next_step 均相同）
    calls.lock().unwrap().clear();
    let conv_stag = "session-lw-stagnant".to_string();
    let prev_rec = HandoffRecord {
        epoch: 1,
        trigger: HandoffTrigger::TurnLimit,
        status: HandoffTaskStatus::InProgress,
        context_tokens_at_handoff: 80_000,
        steps_at_handoff: 50,
        summary: "Epoch 1".into(),
        file_name: "handoff-epoch-001.md".into(),
        fallback_generated: false,
        created_at_ms: 1,
        workspace_diff_hash: Some("same-diff".into()),
        git_head_sha: Some("sha-same".into()),
        first_next_step: Some("fix flaky test".into()),
    };
    let cur_rec = HandoffRecord {
        epoch: 2,
        file_name: "handoff-epoch-002.md".into(),
        ..prev_rec.clone()
    };
    {
        let mut guard = manager.lock().unwrap();
        let mut conv = Conversation::new(&conv_stag);
        conv.active_bot_tag = Some("lonewolf".into());
        conv.ensure_lone_wolf_mode(None);
        let lw = conv.lone_wolf_state.as_mut().unwrap();
        lw.epoch = 2;
        lw.auto_handoff_chain_count = 1;
        lw.history.push(prev_rec);
        lw.history.push(cur_rec.clone());
        guard.conversations.insert(conv_stag.clone(), conv);
        guard.set_backend_binding(
            &conv_stag,
            "bs-stag-1".into(),
            Some("local".into()),
            Some("claude".into()),
            None,
        );
    }
    super::streams::execute_lonewolf_rotation(
        conv_stag.clone(),
        cur_rec,
        Arc::clone(&bridge),
        Arc::clone(&manager),
        Arc::clone(&snapshots),
        Arc::clone(&active_streams),
        None,
        None,
        Arc::new(|| {}),
    )
    .await;
    {
        let guard = manager.lock().unwrap();
        let lw = guard.get(&conv_stag).unwrap().lone_wolf_state.unwrap();
        assert_eq!(lw.phase, LoneWolfHandoffPhase::PausedForUser);
        assert!(lw.pause_reason.as_deref().unwrap_or("").contains("无进展"));
    }
    assert!(
        !calls.lock().unwrap().iter().any(|(m, _)| m == "agent.turn_start"),
        "stagnant handoff must pause for user"
    );

    // 4. 启动崩溃恢复：Resuming / Rotating 状态落盘后重启不丢 pending_handoff_epoch
    {
        let mut guard = manager.lock().unwrap();
        let conv = guard.conversations.get_mut(&conv_cb).unwrap();
        conv.lone_wolf_state.as_mut().unwrap().phase = LoneWolfHandoffPhase::Rotating;
        guard.recover_lonewolf_states_on_startup();
        let recovered = guard.get(&conv_cb).unwrap();
        assert!(recovered.backend_session_id.is_none());
        let lw = recovered.lone_wolf_state.unwrap();
        assert_eq!(lw.phase, LoneWolfHandoffPhase::PausedForUser);
        assert_eq!(lw.pending_handoff_epoch, Some(5));
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn main_ewe_session_cannot_be_overwritten_and_heals_corrupted_state() {
    use crate::host::HostModule;

    let base = std::env::temp_dir().join(format!(
        "ewe-main-ewe-protect-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();

    let manager = Arc::new(Mutex::new(AgentManager::load_or_new(
        base.join("conversations.json"),
    )));
    let projects = Arc::new(Mutex::new(ProjectStore::new()));
    let bots = Arc::new(Mutex::new(BotStore::new()));
    {
        let mut bg = bots.lock().unwrap();
        bg.load_builtin_ewe().unwrap();
        bg.load_builtin_coordinator().unwrap();
        bg.load_builtin_lonewolf().unwrap();
    }
    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let module = AgentModule::new(
        Arc::clone(&manager),
        projects,
        Arc::clone(&bots),
        snapshots,
        None,
        Arc::new(|| {}),
    );
    let mut reg = HostRegistry::new();
    module.register(&mut reg);

    // 1. 初始化 @ewe 主会话
    let ewe_id = {
        let mut guard = manager.lock().unwrap();
        let conv = guard.create_new_session_with_scope(None, SessionScope::Ewe, Some("ewe".into()));
        conv.id
    };

    // 2. v1.agent.update 企图覆盖 botTag / threadType / loneWolfPolicy 必须被拒绝
    let err_bot = reg
        .call(
            host_methods::AGENT_UPDATE,
            json!({
                "conversationId": ewe_id,
                "botTag": "lonewolf"
            }),
        )
        .await
        .expect_err("overwriting @ewe botTag must fail");
    assert!(err_bot.to_string().contains("不可覆盖"), "err={err_bot}");

    let err_tt = reg
        .call(
            host_methods::AGENT_UPDATE,
            json!({
                "conversationId": ewe_id,
                "threadType": "lonewolf"
            }),
        )
        .await
        .expect_err("overwriting @ewe threadType must fail");
    assert!(err_tt.to_string().contains("不可覆盖"), "err={err_tt}");

    let err_lw = reg
        .call(
            host_methods::AGENT_UPDATE,
            json!({
                "conversationId": ewe_id,
                "loneWolfPolicy": { "maxTurnsPerEpoch": 30 }
            }),
        )
        .await
        .expect_err("setting loneWolfPolicy on @ewe must fail");
    assert!(err_lw.to_string().contains("独狼"), "err={err_lw}");

    // 3. v1.agent.send 带 botTag="lonewolf" 指向 @ewe 主会话时，保持 @ewe 不被覆盖并保留 @lonewolf 文本意图
    let res = reg
        .call(
            host_methods::AGENT_SEND,
            json!({
                "conversationId": ewe_id,
                "scope": "ewe",
                "botTag": "lonewolf",
                "text": "帮我改侧栏"
            }),
        )
        .await
        .expect("send to @ewe succeeds without overwriting role");
    assert_eq!(res["conversation"]["active_bot_tag"], "ewe");
    assert_eq!(res["conversation"]["thread_type"], "ewe");
    assert!(
        res["conversation"]["execution_mode"].is_null()
            || res["conversation"]["execution_mode"] == "standard"
    );
    assert!(res["conversation"]["lone_wolf_state"].is_null());
    {
        let guard = manager.lock().unwrap();
        let conv = guard.get(&ewe_id).unwrap();
        assert_eq!(conv.active_bot_tag.as_deref(), Some("ewe"));
        assert_eq!(conv.thread_type, "ewe");
        assert_eq!(conv.execution_mode, super::AgentExecutionMode::Standard);
        assert!(conv.lone_wolf_state.is_none());
        let user_msg = conv
            .messages
            .iter()
            .find(|m| m.role == MessageRole::User)
            .expect("user message recorded");
        assert_eq!(user_msg.content, "@lonewolf 帮我改侧栏");
    }

    // 4. 启动自愈：历史已损坏的 @ewe 主会话在 sync_bot_policies 后自动恢复为 @ewe Standard
    {
        let mut guard = manager.lock().unwrap();
        let conv = guard.conversations.get_mut(&ewe_id).unwrap();
        conv.active_bot_tag = Some("lonewolf".to_string());
        conv.execution_mode = super::AgentExecutionMode::LoneWolf;
        conv.lone_wolf_state = Some(super::LoneWolfState::default());
        guard.sync_bot_policies(&bots.lock().unwrap());
        let repaired = guard.get(&ewe_id).unwrap();
        assert_eq!(repaired.scope, SessionScope::Ewe);
        assert_eq!(repaired.thread_type, "ewe");
        assert_eq!(repaired.active_bot_tag.as_deref(), Some("ewe"));
        assert_eq!(repaired.execution_mode, super::AgentExecutionMode::Standard);
        assert!(repaired.lone_wolf_state.is_none());
    }

    let _ = std::fs::remove_dir_all(&base);
}
