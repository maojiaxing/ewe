//! Real Launcher/Runtime test. Only run against an isolated, temporary user installation.
#![cfg(all(feature = "bridge-sheepcote", target_os = "linux"))]

use ewe::bootstrap::AppContext;
use ewe_core::bridge::Bridge;
use ewe_shell::paths::EwePaths;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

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
