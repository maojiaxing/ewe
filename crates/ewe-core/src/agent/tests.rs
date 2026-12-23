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

    fn attach_stream(&self, _channel: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
        let (_tx, rx) = mpsc::unbounded_channel();
        rx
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
