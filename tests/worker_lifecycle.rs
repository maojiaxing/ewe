//! Real Launcher/Runtime test. Only run against an isolated, temporary user installation.
#![cfg(all(feature = "bridge-sheepcote", target_os = "linux"))]

use ewe::bootstrap::AppContext;
use ewe_core::agent::{Conversation, MessageRole};
use ewe_core::bridge::{AgentTurnState, Bridge};
use ewe_core::host::host_methods;
use ewe_shell::paths::EwePaths;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn rejects_legacy_worker_directory_instead_of_starting_an_empty_node() {
    let output = Command::new(env!("CARGO_BIN_EXE_ewe"))
        .args(["--worker-state-dir", "/unused"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("sheepcote.toml"));
}

fn run_cli(args: &[&str]) -> Value {
    let output =
        Command::new(Path::new(&std::env::var_os("HOME").unwrap()).join(".local/bin/sheepcote"))
            .args(args)
            .output()
            .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

async fn exercise_client() {
    let ctx = AppContext::init("defaults", EwePaths::resolve(), None).unwrap();
    let sc = ctx.sheepcote.as_ref().unwrap();
    let mut ready = sc.subscribe_ready();
    let mut changes = ctx.state_tx.subscribe();
    ctx.spawn_bridge_projector();
    tokio::time::timeout(Duration::from_secs(30), ready.changed())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            changes.recv().await.unwrap();
            if ctx.agent_profiles.lock().unwrap()["machine_id"].as_str()
                == sc.machine_id().as_deref()
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    let first = run_cli(&["worker", "status"]);
    assert_eq!(
        sc.rpc_call("system.status", json!({})).await.unwrap()["generation"],
        first["generation"]
    );
    assert!(sc.machine_id().is_some());
    let opened = sc
        .rpc_call("agent.session_open", json!({"profile_id":"pi"}))
        .await
        .unwrap();
    // 模拟 ewe 已记录一个仍在运行的回合，但新 Worker 只有 Session 元数据。
    {
        let mut agents = ctx.agents.lock().unwrap();
        let conv = agents.get_or_create("interrupted");
        conv.backend_session_id = Some(opened["session_id"].as_str().unwrap().to_owned());
        conv.active_turn_id = Some("unavailable-turn".to_owned());
        conv.turn_state = Some(ewe_core::bridge::AgentTurnState::Running);
    }
    run_cli(&["worker", "restart"]);
    tokio::time::timeout(Duration::from_secs(30), ready.changed())
        .await
        .unwrap()
        .unwrap();
    let second = run_cli(&["worker", "status"]);
    assert_ne!(first["generation"], second["generation"]);
    let restored = sc
        .rpc_call(
            "agent.session_get",
            json!({"session_id": opened["session_id"]}),
        )
        .await
        .unwrap();
    assert_eq!(restored["session_id"], opened["session_id"]);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let conv = ctx.agents.lock().unwrap().get("interrupted").unwrap();
            if conv
                .messages
                .iter()
                .any(|m| m.content.contains("结果待核对"))
            {
                assert_eq!(
                    conv.turn_state,
                    Some(ewe_core::bridge::AgentTurnState::Unknown)
                );
                break;
            }
            changes.recv().await.unwrap();
        }
    })
    .await
    .unwrap();
    ctx.shutdown();
    assert_eq!(run_cli(&["worker", "status"])["pid"], second["pid"]);

    run_cli(&["worker", "stop"]);
    let ctx = AppContext::init("defaults", EwePaths::resolve(), None).unwrap();
    let mut ready = ctx.sheepcote.as_ref().unwrap().subscribe_ready();
    ctx.spawn_bridge_projector();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), ready.changed())
            .await
            .is_err()
    );
    assert_eq!(run_cli(&["worker", "status"])["desired_running"], false);
    ctx.shutdown();
}

#[test]
fn embedded_detached_worker_survives_ewe_restart_and_flags_version_drift() {
    use ewe_bridges::sheepcote::{ConnectionMode, LocalWorkerOptions, Sheepcote};
    use ewe_core::bridge::ResolvedConnectionMode;

    let root = std::env::temp_dir().join(format!("ewe-emb-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let config_dir = root.join("config");
    let state_dir = root.join("state");
    let runtime_dir = root.join("run");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::write(
        config_dir.join("worker.toml"),
        format!(
            "[worker]\nmachine_allowed_roots = [\"{}\"]\n",
            root.to_string_lossy().replace('\\', "\\\\")
        ),
    )
    .unwrap();

    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ewe"));
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        // 1. 首次启动：Embedded 模式自动拉起 detached `ewe _run-worker`
        let mut opts1 = LocalWorkerOptions::new(config_dir.clone(), ConnectionMode::Embedded);
        opts1.embedded_runtime_dir = Some(runtime_dir.clone());
        opts1.worker_exe = Some(exe.clone());
        opts1.expected_version = "0.1.0-test".to_string();

        let sc1 = Sheepcote::new_with_options(&state_dir, None, opts1).unwrap();
        let mut ready1 = sc1.subscribe_ready();
        sc1.start(None);
        tokio::time::timeout(Duration::from_secs(15), ready1.changed())
            .await
            .expect("等待嵌入式 Worker 就绪超时")
            .unwrap();

        assert_eq!(
            sc1.connection_mode(),
            Some(ResolvedConnectionMode::EmbeddedLocal)
        );
        assert!(!sc1.worker_update_available());
        assert_eq!(sc1.worker_version().as_deref(), Some("0.1.0-test"));

        let status1 = sc1.rpc_call("system.status", json!({})).await.unwrap();
        let worker_rec1: Value =
            serde_json::from_slice(&fs::read(runtime_dir.join("worker.json")).unwrap()).unwrap();
        let pid1 = worker_rec1["pid"].as_u64().expect("worker.json 应包含 pid");
        let gen1 = status1["generation"]
            .as_str()
            .expect("status 应包含 generation")
            .to_string();
        let mid1 = sc1.machine_id().expect("应持久化 machine_id");
        assert!(mid1.starts_with("m_"), "{mid1}");

        // 创建 PTY（触发按需拉起 detached `ewe _run-holder`）并打开一个 Agent 会话
        let term = sc1
            .rpc_call(
                "terminal.run",
                json!({
                    "argv": ["sh", "-c", "sleep 30"],
                    "cwd": root.to_str().unwrap(),
                }),
            )
            .await
            .unwrap();
        let tid = term["terminal_id"].as_str().unwrap().to_string();
        let opened = sc1
            .rpc_call(
                "agent.session_open",
                json!({ "profile_id": "pi", "cwd": root.to_str().unwrap() }),
            )
            .await
            .unwrap();
        let sid = opened["session_id"].as_str().unwrap().to_string();

        // 2. 模拟 ewe 关闭（drop 客户端）并以“新版本”重启：应接管同一 Worker、不自动强杀，仅提示可更新
        sc1.shutdown();
        drop(sc1);

        let mut opts2 = LocalWorkerOptions::new(config_dir.clone(), ConnectionMode::Embedded);
        opts2.embedded_runtime_dir = Some(runtime_dir.clone());
        opts2.worker_exe = Some(exe.clone());
        opts2.expected_version = "0.2.0-test".to_string();

        let sc2 = Sheepcote::new_with_options(&state_dir, None, opts2).unwrap();
        let mut ready2 = sc2.subscribe_ready();
        sc2.start(None);
        tokio::time::timeout(Duration::from_secs(15), ready2.changed())
            .await
            .expect("重启后重新附着嵌入式 Worker 超时")
            .unwrap();

        let status2 = sc2.rpc_call("system.status", json!({})).await.unwrap();
        let worker_rec2: Value =
            serde_json::from_slice(&fs::read(runtime_dir.join("worker.json")).unwrap()).unwrap();
        assert_eq!(
            worker_rec2["pid"].as_u64(),
            Some(pid1),
            "Worker PID 应保持不变"
        );
        assert_eq!(
            status2["generation"].as_str(),
            Some(gen1.as_str()),
            "应接管同一个 detached Worker 代次"
        );
        assert_eq!(sc2.machine_id().as_deref(), Some(mid1.as_str()));
        assert_eq!(sc2.worker_version().as_deref(), Some("0.1.0-test"));
        assert!(
            sc2.worker_update_available(),
            "版本不一致时应只提示更新而不自动重启 Worker"
        );

        let terms = sc2.rpc_call("terminal.list", json!({})).await.unwrap();
        assert!(
            terms["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["terminal_id"].as_str() == Some(tid.as_str())),
            "PTY 应在 ewe 重启后继续存活"
        );
        let restored = sc2
            .rpc_call("agent.session_get", json!({ "session_id": sid }))
            .await
            .unwrap();
        assert_eq!(restored["session_id"].as_str(), Some(sid.as_str()));

        // 3. 清理测试终端、Holder 与 detached Worker，并验证 user_stopped 意图阻止重启后擅自拉起
        let _ = sc2
            .rpc_call("terminal.kill", json!({ "terminal_id": tid }))
            .await;
        assert!(sc2.stop_embedded_worker().await.unwrap());
        assert!(
            sc2.is_embedded_user_stopped(),
            "用户主动停止后应持久化 user_stopped 意图"
        );
        let _ = ewe_bridges::sheepcote::stop_embedded_service(
            &runtime_dir,
            "holder",
            Duration::from_secs(5),
        )
        .await;
        sc2.shutdown();

        // 重开客户端时若仍处于 user_stopped 意图，不应自动重新拉起 Worker
        let mut opts3 = LocalWorkerOptions::new(config_dir.clone(), ConnectionMode::Embedded);
        opts3.embedded_runtime_dir = Some(runtime_dir.clone());
        opts3.worker_exe = Some(exe.clone());
        opts3.expected_version = "0.2.0-test".to_string();
        let sc3 = Sheepcote::new_with_options(&state_dir, None, opts3).unwrap();
        assert!(sc3.is_embedded_user_stopped());
        sc3.start(None);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !runtime_dir.join("worker.json").exists(),
            "user_stopped 状态下重启 ewe 不得擅自拉起 Worker"
        );
        // 用户显式确认更新/恢复后清除停机意图并按新版本拉起
        let new_gen = sc3.update_embedded_worker().await.unwrap();
        assert_ne!(new_gen, gen1);
        assert!(!sc3.is_embedded_user_stopped());
        assert!(sc3.stop_embedded_worker().await.unwrap());
        sc3.shutdown();
    });

    assert!(
        !runtime_dir.join("worker.json").exists(),
        "优雅停止后应清理 worker.json"
    );
    let _ = fs::remove_dir_all(&root);
}

const MOCK_ACP_PY: &str = r#"
import json, os, sys, threading, time

write_lock = threading.Lock()
pending_lock = threading.Lock()
pending_reqs = {}
req_seq = 0
sess_seq = 0

def send(obj):
    line = json.dumps({"jsonrpc": "2.0", **obj})
    with write_lock:
        sys.stdout.write(line + "\n")
        sys.stdout.flush()

def emit_text(sid, text):
    send({
        "method": "session/update",
        "params": {
            "sessionId": sid,
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text},
            },
        },
    })

def wait_file(path, timeout=20.0):
    deadline = time.monotonic() + timeout
    while not os.path.exists(path):
        if time.monotonic() > deadline:
            return False
        time.sleep(0.02)
    return True

def request_client(method, params):
    global req_seq
    ev = threading.Event()
    box = {}
    with pending_lock:
        req_seq += 1
        rid = f"acp_req_{req_seq}"
        pending_reqs[rid] = (ev, box)
    send({"id": rid, "method": method, "params": params})
    ev.wait(timeout=20.0)
    return box.get("result")

def log_prompt(path):
    with open(path, "a", encoding="utf-8") as f:
        f.write("prompt\n")
        f.flush()

def handle_prompt(req_id, params):
    sid = params["sessionId"]
    blocks = params.get("prompt", [])
    text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text").strip()
    parts = text.split("|")
    mode = parts[0] if parts else ""

    if mode == "MODE:RUNNING":
        _, gate1, gate1_sent, gate2, prompt_log = parts
        log_prompt(prompt_log)
        emit_text(sid, "chunk-1|")
        emit_text(sid, "chunk-2|")
        if wait_file(gate1):
            emit_text(sid, "chunk-3|")
            with open(gate1_sent, "w", encoding="utf-8") as f:
                f.write("sent")
        wait_file(gate2)
        emit_text(sid, "chunk-4")
        send({"id": req_id, "result": {"stopReason": "end_turn"}})
        return

    if mode == "MODE:OFFLINE_COMPLETE":
        _, gate1, done_marker, prompt_log = parts
        log_prompt(prompt_log)
        emit_text(sid, "before-offline|")
        wait_file(gate1)
        emit_text(sid, "after-offline-done")
        send({"id": req_id, "result": {"stopReason": "end_turn"}})
        with open(done_marker, "w", encoding="utf-8") as f:
            f.write("done")
        return

    if mode == "MODE:TRUNCATED":
        _, gate1, done_marker = parts
        emit_text(sid, "head-chunk|")
        wait_file(gate1)
        filler = "X" * 1024
        for _ in range(96):
            emit_text(sid, filler)
        emit_text(sid, "|TAIL_MARKER")
        send({"id": req_id, "result": {"stopReason": "end_turn"}})
        with open(done_marker, "w", encoding="utf-8") as f:
            f.write("done")
        return

    if mode == "MODE:APPROVAL":
        _, prompt_log = parts
        log_prompt(prompt_log)
        emit_text(sid, "before-perm|")
        res = request_client("session/request_permission", {
            "sessionId": sid,
            "toolCall": {
                "toolCallId": "tc_perm_1",
                "title": "Run deploy script",
                "kind": "execute",
                "locations": [],
            },
            "options": [
                {"optionId": "opt_allow", "name": "Allow Once", "kind": "allow_once"},
                {"optionId": "opt_deny", "name": "Reject Once", "kind": "reject_once"},
            ],
        })
        outcome = (res or {}).get("outcome") or {}
        chosen = outcome.get("optionId") or outcome.get("outcome") or "unknown"
        emit_text(sid, f"perm_outcome:{chosen}")
        send({"id": req_id, "result": {"stopReason": "end_turn"}})
        return

    if mode == "MODE:CRASH":
        _, prompt_log = parts
        log_prompt(prompt_log)
        emit_text(sid, "before-crash|")
        time.sleep(60)
        send({"id": req_id, "result": {"stopReason": "end_turn"}})
        return

    emit_text(sid, "echo:" + text)
    send({"id": req_id, "result": {"stopReason": "end_turn"}})

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    if "method" not in msg and "id" in msg:
        with pending_lock:
            entry = pending_reqs.pop(msg["id"], None)
        if entry:
            ev, box = entry
            box["result"] = msg.get("result")
            ev.set()
        continue

    rid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if method == "initialize":
        send({
            "id": rid,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "mock-acp", "version": "1.0.0"},
                "agentCapabilities": {
                    "loadSession": True,
                    "sessionCapabilities": {"resume": {}},
                },
            },
        })
    elif method == "session/new":
        sess_seq += 1
        send({"id": rid, "result": {"sessionId": f"mock_sess_{sess_seq}"}})
    elif method in ("session/resume", "session/load"):
        send({"id": rid, "result": {"sessionId": params.get("sessionId", "mock_sess_1")}})
    elif method == "session/prompt":
        threading.Thread(target=handle_prompt, args=(rid, params), daemon=True).start()
    elif method == "session/cancel":
        pass
"#;

struct P0TestEnv {
    root: PathBuf,
    worker_config_dir: PathBuf,
    runtime_dir: PathBuf,
    paths: EwePaths,
    shipped_dir: PathBuf,
}

impl P0TestEnv {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("ewe-p0-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let worker_config_dir = root.join("worker-config");
        let runtime_dir = root.join("run");
        let paths = EwePaths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
        };
        fs::create_dir_all(&worker_config_dir).unwrap();
        fs::create_dir_all(&runtime_dir).unwrap();
        paths.ensure_dirs().unwrap();

        let script = root.join("mock_acp.py");
        fs::write(&script, MOCK_ACP_PY).unwrap();
        let root_esc = root.to_string_lossy().replace('\\', "\\\\");
        let script_esc = script.to_string_lossy().replace('\\', "\\\\");
        fs::write(
            worker_config_dir.join("worker.toml"),
            format!(
                "[worker]\n\
                 machine_allowed_roots = [\"{root_esc}\"]\n\
                 agent_turn_event_buffer = \"64KiB\"\n\
                 agent_total_event_buffer = \"256KiB\"\n\n\
                 [worker.agent_profiles.mock_acp]\n\
                 kind = \"acp\"\n\
                 binary = \"/usr/bin/python3\"\n\
                 args = [\"-u\", \"{script_esc}\"]\n\
                 max_access = \"workspace\"\n"
            ),
        )
        .unwrap();

        let shipped_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("defaults");
        Self {
            root,
            worker_config_dir,
            runtime_dir,
            paths,
            shipped_dir,
        }
    }

    fn boot_app(&self) -> AppContext {
        self.boot_app_with_version(env!("CARGO_PKG_VERSION"))
    }

    fn boot_app_with_version(&self, version: &str) -> AppContext {
        use ewe_bridges::sheepcote::{ConnectionMode, LocalWorkerOptions};

        let mut opts =
            LocalWorkerOptions::new(self.worker_config_dir.clone(), ConnectionMode::Embedded);
        opts.embedded_runtime_dir = Some(self.runtime_dir.clone());
        opts.worker_exe = Some(PathBuf::from(env!("CARGO_BIN_EXE_ewe")));
        opts.expected_version = version.to_string();

        AppContext::init_with_local_worker(&self.shipped_dir, self.paths.clone(), opts).unwrap()
    }

    async fn boot_ready(&self) -> AppContext {
        self.boot_ready_with_version(env!("CARGO_PKG_VERSION")).await
    }

    async fn boot_ready_with_version(&self, version: &str) -> AppContext {
        let ctx = self.boot_app_with_version(version);
        let mut ready = ctx.sheepcote.as_ref().unwrap().subscribe_ready();
        ctx.spawn_bridge_projector();
        tokio::time::timeout(Duration::from_secs(15), ready.changed())
            .await
            .expect("等待嵌入式 Worker 就绪超时")
            .unwrap();
        ctx
    }
}

impl Drop for P0TestEnv {
    fn drop(&mut self) {
        if let Ok(raw) = fs::read(self.runtime_dir.join("worker.json"))
            && let Ok(rec) = serde_json::from_slice::<Value>(&raw)
            && let Some(pid) = rec["pid"].as_u64()
        {
            let _ = Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn assistant_text(conv: &Conversation) -> String {
    conv.messages
        .iter()
        .filter(|m| m.role == MessageRole::Assistant)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("")
}

async fn wait_conv(
    ctx: &AppContext,
    conv_id: &str,
    timeout: Duration,
    mut pred: impl FnMut(&Conversation) -> bool,
) -> Conversation {
    let mut rx = ctx.state_tx.subscribe();
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(conv) = ctx.agents.lock().unwrap().get(conv_id)
            && pred(&conv)
        {
            return conv;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            let last = ctx.agents.lock().unwrap().get(conv_id);
            panic!("等待会话 {conv_id} 状态超时，当前快照: {last:#?}");
        }
        let _ = tokio::time::timeout(rem.min(Duration::from_millis(200)), rx.recv()).await;
    }
}

async fn wait_path(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "等待文件 {} 出现超时",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn prompt_invocations(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

#[test]
fn p0_turn_reattach_running_completed_approval_and_replay_gap() {
    let env = P0TestEnv::new("reattach");
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let cwd = env.root.to_string_lossy().into_owned();

        // ── 场景 A：ewe 重启时 Turn 仍在运行 + after_seq 事件去重 ──
        let gate1 = env.root.join("run_gate1");
        let gate1_sent = env.root.join("run_gate1.sent");
        let gate2 = env.root.join("run_gate2");
        let run_log = env.root.join("run_prompts.log");

        let ctx1 = env.boot_ready().await;
        ctx1.registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "conv-running",
                    "profileId": "mock_acp",
                    "cwd": cwd,
                    "text": format!(
                        "MODE:RUNNING|{}|{}|{}|{}",
                        gate1.display(),
                        gate1_sent.display(),
                        gate2.display(),
                        run_log.display()
                    ),
                }),
            )
            .await
            .unwrap();
        let before_restart = wait_conv(&ctx1, "conv-running", Duration::from_secs(15), |c| {
            assistant_text(c) == "chunk-1|chunk-2|" && c.projected_seq > 0
        })
        .await;
        assert_eq!(before_restart.turn_state, Some(AgentTurnState::Running));
        ctx1.shutdown();
        drop(ctx1);

        // ewe 离线期间释放 chunk-3|，仍停在 gate2 保持 Turn 运行中
        fs::write(&gate1, "go").unwrap();
        wait_path(&gate1_sent, Duration::from_secs(10)).await;

        let ctx2 = env.boot_ready().await;
        let mid = wait_conv(&ctx2, "conv-running", Duration::from_secs(15), |c| {
            assistant_text(c) == "chunk-1|chunk-2|chunk-3|"
        })
        .await;
        assert_eq!(mid.turn_state, Some(AgentTurnState::Running));

        fs::write(&gate2, "go").unwrap();
        let done_a = wait_conv(&ctx2, "conv-running", Duration::from_secs(15), |c| {
            c.turn_state == Some(AgentTurnState::Completed)
        })
        .await;
        assert_eq!(
            assistant_text(&done_a),
            "chunk-1|chunk-2|chunk-3|chunk-4",
            "重接后不得重复或遗漏已消费的增量块"
        );
        assert!(!done_a.history_incomplete);
        assert_eq!(prompt_invocations(&run_log), 1, "不得重复触发 turn_start");

        // ── 场景 B：ewe 离线期间 Turn 已完成，重启后补全尾部输出 ──
        let done_gate = env.root.join("done_gate");
        let done_marker = env.root.join("done_marker");
        let done_log = env.root.join("done_prompts.log");
        ctx2.registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "conv-completed",
                    "profileId": "mock_acp",
                    "cwd": cwd,
                    "text": format!(
                        "MODE:OFFLINE_COMPLETE|{}|{}|{}",
                        done_gate.display(),
                        done_marker.display(),
                        done_log.display()
                    ),
                }),
            )
            .await
            .unwrap();
        wait_conv(&ctx2, "conv-completed", Duration::from_secs(15), |c| {
            assistant_text(c) == "before-offline|" && c.projected_seq > 0
        })
        .await;
        ctx2.shutdown();
        drop(ctx2);

        fs::write(&done_gate, "go").unwrap();
        wait_path(&done_marker, Duration::from_secs(10)).await;
        // 给 Worker 少许时间写入最终 turn_completed 状态
        tokio::time::sleep(Duration::from_millis(100)).await;

        let ctx3 = env.boot_ready().await;
        let done_b = wait_conv(&ctx3, "conv-completed", Duration::from_secs(15), |c| {
            c.turn_state == Some(AgentTurnState::Completed)
        })
        .await;
        assert_eq!(
            assistant_text(&done_b),
            "before-offline|after-offline-done"
        );
        assert!(!done_b.history_incomplete);
        assert_eq!(prompt_invocations(&done_log), 1);

        // ── 场景 C：ewe 重启时 Turn 等待审批，重连后恢复审批并继续完成 ──
        let perm_log = env.root.join("perm_prompts.log");
        ctx3.registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "conv-approval",
                    "profileId": "mock_acp",
                    "cwd": cwd,
                    "text": format!("MODE:APPROVAL|{}", perm_log.display()),
                }),
            )
            .await
            .unwrap();
        let waiting = wait_conv(&ctx3, "conv-approval", Duration::from_secs(15), |c| {
            c.turn_state == Some(AgentTurnState::WaitingPermission)
                && !c.pending_permissions.is_empty()
        })
        .await;
        let orig_req_id = waiting.pending_permissions[0].request_id.clone();
        ctx3.shutdown();
        drop(ctx3);

        let ctx4 = env.boot_ready().await;
        let restored_wait = wait_conv(&ctx4, "conv-approval", Duration::from_secs(15), |c| {
            c.turn_state == Some(AgentTurnState::WaitingPermission)
                && c.active_channel.is_some()
                && c.pending_permissions
                    .iter()
                    .any(|p| p.request_id == orig_req_id && c.active_channel == Some(p.channel))
        })
        .await;
        assert_eq!(restored_wait.pending_permissions.len(), 1);

        let approve_res = ctx4
            .registry
            .call(
                host_methods::AGENT_APPROVE,
                json!({
                    "conversationId": "conv-approval",
                    "requestId": orig_req_id,
                    "allow": true,
                    "optionId": "opt_allow",
                }),
            )
            .await
            .unwrap();
        assert_eq!(approve_res["resolved"], true);

        let done_c = wait_conv(&ctx4, "conv-approval", Duration::from_secs(15), |c| {
            c.turn_state == Some(AgentTurnState::Completed)
        })
        .await;
        assert!(done_c.pending_permissions.is_empty());
        assert_eq!(assistant_text(&done_c), "before-perm|perm_outcome:opt_allow");
        assert_eq!(prompt_invocations(&perm_log), 1);

        // ── 场景 D：离线输出超过 64KiB 环形缓冲，重启后触发回放缺口提示 ──
        let gap_gate = env.root.join("gap_gate");
        let gap_done = env.root.join("gap_done");
        ctx4.registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "conv-gap",
                    "profileId": "mock_acp",
                    "cwd": cwd,
                    "text": format!(
                        "MODE:TRUNCATED|{}|{}",
                        gap_gate.display(),
                        gap_done.display()
                    ),
                }),
            )
            .await
            .unwrap();
        wait_conv(&ctx4, "conv-gap", Duration::from_secs(15), |c| {
            assistant_text(c) == "head-chunk|" && c.projected_seq > 0
        })
        .await;
        ctx4.shutdown();
        drop(ctx4);

        fs::write(&gap_gate, "go").unwrap();
        wait_path(&gap_done, Duration::from_secs(15)).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        let ctx5 = env.boot_ready().await;
        let done_d = wait_conv(&ctx5, "conv-gap", Duration::from_secs(15), |c| {
            c.turn_state == Some(AgentTurnState::Completed)
        })
        .await;
        assert!(
            done_d.history_incomplete,
            "超过环形缓冲时应标记 history_incomplete"
        );
        assert!(
            done_d
                .messages
                .iter()
                .any(|m| m.role == MessageRole::System && m.content.contains("部分历史已过期")),
            "应插入回放缺口系统提示，实际消息: {:?}",
            done_d.messages
        );
        assert!(
            assistant_text(&done_d).contains("|TAIL_MARKER"),
            "截断后仍应补齐未过期尾部输出"
        );

        assert!(
            ctx5.sheepcote
                .as_ref()
                .unwrap()
                .stop_embedded_worker()
                .await
                .unwrap()
        );
        ctx5.shutdown();
    });
}

#[test]
fn p0_worker_crash_marks_turn_unknown_and_user_stop_prevents_autostart() {
    let env = P0TestEnv::new("crash-stop");
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let cwd = env.root.to_string_lossy().into_owned();
        let crash_log = env.root.join("crash_prompts.log");

        // 1. 启动运行中 Turn 后强杀 Worker 进程（模拟 Worker 崩溃）
        let ctx1 = env.boot_ready().await;
        ctx1.registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "conv-crash",
                    "profileId": "mock_acp",
                    "cwd": cwd,
                    "text": format!("MODE:CRASH|{}", crash_log.display()),
                }),
            )
            .await
            .unwrap();
        wait_conv(&ctx1, "conv-crash", Duration::from_secs(15), |c| {
            assistant_text(c) == "before-crash|" && c.turn_state == Some(AgentTurnState::Running)
        })
        .await;

        let rec1: Value =
            serde_json::from_slice(&fs::read(env.runtime_dir.join("worker.json")).unwrap())
                .unwrap();
        let pid1 = rec1["pid"].as_u64().expect("worker.json 应记录 pid");
        let kill_status = Command::new("kill")
            .args(["-9", &pid1.to_string()])
            .status()
            .unwrap();
        assert!(kill_status.success());

        // 运行期断线后客户端不得隐式擅自重启 Worker
        tokio::time::sleep(Duration::from_millis(600)).await;
        if let Ok(raw) = fs::read(env.runtime_dir.join("worker.json"))
            && let Ok(rec) = serde_json::from_slice::<Value>(&raw)
        {
            assert_eq!(
                rec["pid"].as_u64(),
                Some(pid1),
                "崩溃后在线客户端不得隐式替换 Worker"
            );
        }

        ctx1.shutdown();
        drop(ctx1);

        // 2. 重启 ewe：接管拉起新 Worker，并将崩溃中断的回合标记为 Unknown（结果待核对），绝不重发请求
        let ctx2 = env.boot_ready().await;
        let rec2: Value =
            serde_json::from_slice(&fs::read(env.runtime_dir.join("worker.json")).unwrap())
                .unwrap();
        assert_ne!(
            rec2["pid"].as_u64(),
            Some(pid1),
            "重启后应清理僵死记录并拉起新 Worker"
        );

        let unknown = wait_conv(&ctx2, "conv-crash", Duration::from_secs(15), |c| {
            c.turn_state == Some(AgentTurnState::Unknown)
        })
        .await;
        assert!(
            unknown.messages.iter().any(|m| {
                m.role == MessageRole::System
                    && (m.content.contains("结果待核对") || m.content.contains("结果未知"))
            }),
            "Worker 崩溃后应提示结果待核对/未知，实际消息: {:?}",
            unknown.messages
        );
        assert_eq!(
            prompt_invocations(&crash_log),
            1,
            "崩溃恢复后绝不得自动重发 session/prompt"
        );

        // 3. 用户主动停止嵌入式 Worker：持久化停机意图，重启 ewe 后不得自动拉起
        let sc2 = ctx2.sheepcote.as_ref().unwrap();
        assert!(sc2.stop_embedded_worker().await.unwrap());
        assert!(sc2.is_embedded_user_stopped());
        ctx2.shutdown();
        drop(ctx2);

        let ctx3 = env.boot_app();
        let sc3 = ctx3.sheepcote.as_ref().unwrap();
        assert!(sc3.is_embedded_user_stopped());
        let mut ready3 = sc3.subscribe_ready();
        ctx3.spawn_bridge_projector();
        assert!(
            tokio::time::timeout(Duration::from_millis(800), ready3.changed())
                .await
                .is_err(),
            "user_stopped 状态下重启 ewe 不得自动拉起 Worker"
        );
        assert!(
            !env.runtime_dir.join("worker.json").exists(),
            "user_stopped 状态下不应生成新 worker.json"
        );
        ctx3.shutdown();
    });
}

#[test]
fn p3_worker_upgrade_checkpoint_drain_upgrade_verify_and_resume_new_turn() {
    let env = P0TestEnv::new("p3-upgrade");
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let gate1 = env.root.join("p3_gate1");
        let gate1_sent = env.root.join("p3_gate1_sent");
        let gate2 = env.root.join("p3_gate2");
        let prompt_log = env.root.join("p3_prompt_log");

        // 1. 以 0.1.0-p3 启动真实嵌入式 Worker 并开启一个运行中的 Turn
        let ctx1 = env.boot_ready_with_version("0.1.0-p3").await;
        ctx1.registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "p3-upgrade-conv",
                    "profileId": "mock_acp",
                    "cwd": env.root.to_str().unwrap(),
                    "text": format!(
                        "MODE:RUNNING|{}|{}|{}|{}",
                        gate1.display(),
                        gate1_sent.display(),
                        gate2.display(),
                        prompt_log.display()
                    ),
                }),
            )
            .await
            .unwrap();

        wait_conv(&ctx1, "p3-upgrade-conv", Duration::from_secs(10), |c| {
            c.turn_state == Some(AgentTurnState::Running)
                && assistant_text(c).contains("chunk-2|")
        })
        .await;

        // 2. 升级前先落盘 P3 检查点（WaitingUpgrade），并验证活跃 Turn 期间拒绝热更 Worker
        ctx1.registry
            .call(
                host_methods::TASK_CHECKPOINT_UPSERT,
                json!({
                    "taskId": "task-p3-upgrade",
                    "conversationId": "p3-upgrade-conv",
                    "lastTurnId": "turn-before-upgrade",
                    "state": "waiting_upgrade",
                    "goal": "升级 Worker 后继续验收",
                    "workspaceRoot": env.root,
                    "targetWorkerVersion": "0.2.0-p3",
                    "verifiedSteps": [
                        { "name": "prepare-checkpoint", "evidenceDigest": "ok", "verifiedAt": 1 }
                    ],
                    "pendingSideEffects": [
                        {
                            "kind": "upgrade",
                            "target": "sheepcote",
                            "idempotencyKey": "upg-0.2.0-p3",
                            "expectedValue": "0.2.0-p3"
                        }
                    ],
                    "remainingAcceptance": ["resume on upgraded worker"],
                    "updatedAt": 0
                }),
            )
            .await
            .unwrap();

        let update_blocked = ctx1
            .registry
            .call(host_methods::CONNECTION_WORKER_UPDATE, json!({}))
            .await;
        assert!(
            update_blocked.is_err(),
            "存在活跃 Turn 时必须拒绝触发 Worker 升级"
        );

        // 3. 放行并等待当前 Turn 正常结束
        fs::write(&gate1, "go").unwrap();
        fs::write(&gate2, "go").unwrap();
        wait_conv(&ctx1, "p3-upgrade-conv", Duration::from_secs(10), |c| {
            c.turn_state == Some(AgentTurnState::Completed)
                && assistant_text(c).contains("chunk-4")
        })
        .await;
        ctx1.shutdown();
        drop(ctx1);

        // 4. 以新版本 0.2.0-p3 启动 ewe：复用旧 0.1.0-p3 Worker，提示可更新且检查点停在 waiting_upgrade
        let ctx2 = env.boot_ready_with_version("0.2.0-p3").await;
        let deadline_before = Instant::now() + Duration::from_secs(10);
        loop {
            let conn_before = ctx2
                .registry
                .call(host_methods::CONNECTION_GET, json!({}))
                .await
                .unwrap();
            if conn_before["worker_version"].as_str() == Some("0.1.0-p3")
                && conn_before["worker_update_available"].as_bool() == Some(true)
            {
                break;
            }
            assert!(
                Instant::now() < deadline_before,
                "等待重连后连接快照更新为 0.1.0-p3 超时: {conn_before}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let listed_before = ctx2
            .registry
            .call(host_methods::TASK_CHECKPOINT_LIST, json!({}))
            .await
            .unwrap();
        let entry_before = listed_before["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["checkpoint"]["taskId"].as_str() == Some("task-p3-upgrade"))
            .expect("升级前应读到持久化检查点");
        assert_eq!(
            entry_before["audit"]["suggestedState"].as_str(),
            Some("waiting_upgrade")
        );
        assert_eq!(
            entry_before["audit"]["requiresHumanConfirmation"].as_bool(),
            Some(true)
        );

        // 5. 通过受信任管理入口升级 Worker，等待重连并核对新版本后，以新 Turn 续接任务
        let mut ready2 = ctx2.sheepcote.as_ref().unwrap().subscribe_ready();
        let upgrade_res = ctx2
            .registry
            .call(host_methods::CONNECTION_WORKER_UPDATE, json!({}))
            .await
            .unwrap();
        assert_eq!(upgrade_res["ok"].as_bool(), Some(true));
        tokio::time::timeout(Duration::from_secs(15), ready2.changed())
            .await
            .expect("升级后等待新 Worker 重连超时")
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let conn = ctx2
                .registry
                .call(host_methods::CONNECTION_GET, json!({}))
                .await
                .unwrap();
            if conn["worker_version"].as_str() == Some("0.2.0-p3")
                && conn["worker_update_available"].as_bool() == Some(false)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "等待升级后连接快照更新为 0.2.0-p3 超时: {conn}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let audited = ctx2
            .registry
            .call(
                host_methods::TASK_CHECKPOINT_AUDIT,
                json!({ "taskId": "task-p3-upgrade" }),
            )
            .await
            .unwrap();
        assert_eq!(audited["audit"]["suggestedState"].as_str(), Some("running"));
        assert_eq!(
            audited["audit"]["requiresHumanConfirmation"].as_bool(),
            Some(false)
        );
        let resume_prompt = audited["resumePrompt"].as_str().unwrap().to_string();
        assert!(resume_prompt.contains("new turn resuming task `task-p3-upgrade`"));
        assert!(resume_prompt.contains("0.2.0-p3"));

        // 模拟前端用户点击“开启新 Turn 续接”：清理检查点并以新 Turn 发送 resumePrompt
        ctx2.registry
            .call(
                host_methods::TASK_CHECKPOINT_DISMISS,
                json!({ "taskId": "task-p3-upgrade" }),
            )
            .await
            .unwrap();
        ctx2.registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "p3-upgrade-conv",
                    "profileId": "mock_acp",
                    "cwd": env.root.to_str().unwrap(),
                    "text": resume_prompt,
                }),
            )
            .await
            .unwrap();

        let resumed = wait_conv(&ctx2, "p3-upgrade-conv", Duration::from_secs(10), |c| {
            c.turn_state == Some(AgentTurnState::Completed)
                && assistant_text(c).contains("new turn resuming task `task-p3-upgrade`")
        })
        .await;
        assert!(
            assistant_text(&resumed).contains("echo:[Task Recovery Checkpoint]"),
            "升级后应通过新 Turn 续接并拿到新 Worker 响应"
        );
        assert_eq!(
            prompt_invocations(&prompt_log),
            1,
            "旧 MODE:RUNNING Turn 绝不得在升级后被自动重放"
        );

        let _ = ctx2
            .sheepcote
            .as_ref()
            .unwrap()
            .stop_embedded_worker()
            .await;
        ctx2.shutdown();
    });
}

#[test]
fn p3_interruption_unknown_outcome_requires_human_confirmation_before_resume() {
    let env = P0TestEnv::new("p3-unknown");
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let ctx1 = env.boot_ready().await;
        ctx1.registry
            .call(
                host_methods::TASK_CHECKPOINT_UPSERT,
                json!({
                    "taskId": "task-p3-unknown",
                    "conversationId": "p3-unknown-conv",
                    "lastTurnId": "turn-crashed",
                    "state": "running",
                    "goal": "写入关键产物后继续测试",
                    "workspaceRoot": env.root,
                    "verifiedSteps": [],
                    "pendingSideEffects": [
                        {
                            "kind": "file_write",
                            "target": "unverified-output.txt",
                            "idempotencyKey": "op-file-1",
                            "expectedValue": "blake3:deadbeef"
                        }
                    ],
                    "remainingAcceptance": ["cargo test"],
                    "updatedAt": 0
                }),
            )
            .await
            .unwrap();

        // 模拟 Worker 异常崩溃并由新实例重新连接
        let rec: Value =
            serde_json::from_slice(&fs::read(env.runtime_dir.join("worker.json")).unwrap())
                .unwrap();
        let pid = rec["pid"].as_u64().unwrap();
        assert!(
            Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status()
                .unwrap()
                .success()
        );
        ctx1.shutdown();
        drop(ctx1);

        let ctx2 = env.boot_ready().await;
        let listed = ctx2
            .registry
            .call(host_methods::TASK_CHECKPOINT_LIST, json!({}))
            .await
            .unwrap();
        let entry = listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["checkpoint"]["taskId"].as_str() == Some("task-p3-unknown"))
            .expect("崩溃重开后应保留未完成检查点");
        assert_eq!(
            entry["audit"]["suggestedState"].as_str(),
            Some("unknown_outcome")
        );
        assert_eq!(
            entry["audit"]["requiresHumanConfirmation"].as_bool(),
            Some(true)
        );
        assert_eq!(
            entry["audit"]["unresolvedSideEffects"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        // 绝不自动为 p3-unknown-conv 发起任何 Turn
        assert!(
            ctx2.agents.lock().unwrap().get("p3-unknown-conv").is_none(),
            "UnknownOutcome 状态下绝不得自动续跑新 Turn"
        );

        // 模拟人工核对后在 UI 点击确认续接
        let audited = ctx2
            .registry
            .call(
                host_methods::TASK_CHECKPOINT_AUDIT,
                json!({ "taskId": "task-p3-unknown" }),
            )
            .await
            .unwrap();
        let resume_prompt = audited["resumePrompt"].as_str().unwrap().to_string();
        ctx2.registry
            .call(
                host_methods::TASK_CHECKPOINT_DISMISS,
                json!({ "taskId": "task-p3-unknown" }),
            )
            .await
            .unwrap();
        ctx2.registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "p3-unknown-conv",
                    "profileId": "mock_acp",
                    "cwd": env.root.to_str().unwrap(),
                    "text": resume_prompt,
                }),
            )
            .await
            .unwrap();

        wait_conv(&ctx2, "p3-unknown-conv", Duration::from_secs(10), |c| {
            c.turn_state == Some(AgentTurnState::Completed)
                && assistant_text(c).contains("task-p3-unknown")
        })
        .await;

        let remaining = ctx2
            .registry
            .call(host_methods::TASK_CHECKPOINT_LIST, json!({}))
            .await
            .unwrap();
        assert!(
            remaining["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|it| it["checkpoint"]["taskId"].as_str() != Some("task-p3-unknown"))
        );

        let _ = ctx2
            .sheepcote
            .as_ref()
            .unwrap()
            .stop_embedded_worker()
            .await;
        ctx2.shutdown();
    });
}

#[test]
#[ignore = "requires SHEEPCOTE_TEST_BIN_DIR containing upstream sheepcote and sheepcote-runtime"]
fn supervisor_lifecycle() {
    // Set HOME only in a subprocess, never mutate the parallel test runner's environment.
    if let Some(isolated_home) = std::env::var_os("EWE_TEST_ISOLATED_HOME") {
        assert_eq!(std::env::var_os("HOME"), Some(isolated_home));
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(exercise_client());
        return;
    }
    let binaries = PathBuf::from(std::env::var_os("SHEEPCOTE_TEST_BIN_DIR").unwrap());
    let home = std::env::temp_dir().join(format!("ewe-node-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let root = home.join(".local/share/sheepcote");
    let launcher = home.join(".local/bin/sheepcote");
    fs::create_dir_all(launcher.parent().unwrap()).unwrap();
    fs::create_dir_all(root.join("versions/0.2.2")).unwrap();
    fs::create_dir_all(home.join(".config/sheepcote")).unwrap();
    fs::write(
        home.join(".config/sheepcote/sheepcote.toml"),
        "[update]\nmode = 'manual'\n",
    )
    .unwrap();
    fs::copy(binaries.join("sheepcote"), &launcher).unwrap();
    fs::copy(
        binaries.join("sheepcote-runtime"),
        root.join("versions/0.2.2/sheepcote-runtime"),
    )
    .unwrap();
    fs::write(root.join("state.json"), r#"{"current":"0.2.2"}"#).unwrap();
    let isolated = |cmd: &mut Command| {
        cmd.env("HOME", &home)
            .env("XDG_RUNTIME_DIR", &home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("SHEEPCOTE_CONFIG")
            .env_remove("SHEEPCOTE_INSTALL_MODE");
    };
    let mut test = Command::new(std::env::current_exe().unwrap());
    isolated(&mut test);
    let result = test
        .args([
            "--ignored",
            "--exact",
            "supervisor_lifecycle",
            "--nocapture",
        ])
        .env("EWE_TEST_ISOLATED_HOME", &home)
        .status()
        .unwrap();
    let mut stop = Command::new(&launcher);
    isolated(&mut stop);
    let stopped = stop.args(["supervisor", "stop"]).status().unwrap();
    assert!(stopped.success());
    for _ in 0..100 {
        if !home.join("sheepcote/supervisor.sock").exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!home.join("sheepcote/supervisor.sock").exists());
    fs::remove_dir_all(&home).unwrap();
    assert!(result.success());
}
