//! P2 端到端热切换回归：
//! 覆盖 `--preflight` 隔离预检、独占锁交接、`ewe _handoff` 进程外切换、
//! 换版后原 Worker 存活重连 + 会话流插入 `Reloaded (vX → vY)` 分割标记，以及候选崩溃自动回退。
#![cfg(all(feature = "web", feature = "bridge-sheepcote", target_os = "linux"))]

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct ProcessGuard(Option<Child>);

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn free_loopback_addr() -> std::net::SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.is_file() {
        assert!(
            Instant::now() < deadline,
            "等待文件 {} 出现超时",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_http_health(addr: std::net::SocketAddr, timeout: Duration) {
    use std::io::{Read, Write};
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200))
        {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let req = format!("GET /api/health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
            if stream.write_all(req.as_bytes()).is_ok() {
                let mut resp = String::new();
                if stream.read_to_string(&mut resp).is_ok() && resp.starts_with("HTTP/1.1 200") {
                    return;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    panic!("等待 {addr} /api/health 就绪超时");
}

fn http_get_json(addr: std::net::SocketAddr, path: &str) -> Value {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or(&raw);
    serde_json::from_str(body).unwrap_or_else(|e| panic!("解析 {path} JSON 失败 ({e}): {raw}"))
}

fn stop_pid_if_alive(pid: u32) {
    let _ = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status();
    std::thread::sleep(Duration::from_millis(150));
    let _ = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status();
}

#[test]
fn p2_preflight_handoff_reloads_with_marker_keeps_worker_and_rolls_back_on_crash() {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_ewe"));
    let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("defaults");
    let root = std::env::temp_dir().join(format!("ewe-p2-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let xdg_config = root.join("xdg-config");
    let xdg_data = root.join("xdg-data");
    let xdg_state = root.join("xdg-state");
    let xdg_cache = root.join("xdg-cache");
    let xdg_runtime = root.join("xdg-runtime");
    let mock_web_dir = root.join("web");
    for d in [&xdg_config, &xdg_data, &xdg_state, &xdg_cache, &xdg_runtime] {
        fs::create_dir_all(d).unwrap();
    }
    // 放一个占位的 /nsh 运行时目录，避免测试进程触发后台 cargo build wasm32
    let nsh_dir = mock_web_dir.join("nsh");
    fs::create_dir_all(nsh_dir.join("browser")).unwrap();
    fs::write(nsh_dir.join("nsh.wasm"), b"\0asm").unwrap();
    fs::write(nsh_dir.join("nsh.js"), "").unwrap();
    for f in [
        "runtime.js",
        "bootstrap.js",
        "page.js",
        "realm.js",
        "loader.js",
        "web-bridge.js",
    ] {
        fs::write(nsh_dir.join("browser").join(f), "").unwrap();
    }
    let data_dir = xdg_data.join("ewe");
    let state_dir = xdg_state.join("ewe");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&state_dir).unwrap();

    let apply_env = |cmd: &mut Command| {
        cmd.env("HOME", &root)
            .env("XDG_CONFIG_HOME", &xdg_config)
            .env("XDG_DATA_HOME", &xdg_data)
            .env("XDG_STATE_HOME", &xdg_state)
            .env("XDG_CACHE_HOME", &xdg_cache)
            .env("XDG_RUNTIME_DIR", &xdg_runtime)
            .env("EWE_CONNECTION_MODE", "embedded");
    };

    // 1. 隔离预检 --preflight：验证必需方法通过、缺失方法失败，且不写入真实 data_dir
    let preflight_ok = root.join("preflight_ok.json");
    let mut pre1 = Command::new(&exe);
    apply_env(&mut pre1);
    let st1 = pre1
        .args([
            "--dev-defaults",
            "--defaults-dir",
            defaults_dir.to_str().unwrap(),
            "--preflight",
            preflight_ok.to_str().unwrap(),
            "--require-method",
            "v1.agent.send",
            "--require-method",
            "v1.task.checkpoint.list",
        ])
        .status()
        .unwrap();
    assert!(st1.success(), "合法方法列表应通过 --preflight");
    let report_ok: Value = serde_json::from_slice(&fs::read(&preflight_ok).unwrap()).unwrap();
    assert_eq!(report_ok["ok"], true);
    assert_eq!(report_ok["layoutValid"], true);
    assert!(!data_dir.join("ewe.lock").exists(), "--preflight 不得触碰真实 data_dir");

    let preflight_bad = root.join("preflight_bad.json");
    let mut pre2 = Command::new(&exe);
    apply_env(&mut pre2);
    let st2 = pre2
        .args([
            "--dev-defaults",
            "--defaults-dir",
            defaults_dir.to_str().unwrap(),
            "--preflight",
            preflight_bad.to_str().unwrap(),
            "--require-method",
            "v1.nonexistent.method",
        ])
        .status()
        .unwrap();
    assert!(!st2.success(), "缺失必需方法时 --preflight 必须返回非零");
    let report_bad: Value = serde_json::from_slice(&fs::read(&preflight_bad).unwrap()).unwrap();
    assert_eq!(report_bad["ok"], false);
    assert_eq!(
        report_bad["requiredMethodsMissing"][0].as_str(),
        Some("v1.nonexistent.method")
    );

    // 2. 启动旧版 Web 实例 + 真实嵌入式 detached Worker，记录原 Worker PID
    let addr1 = free_loopback_addr();
    let mut old_cmd = Command::new(&exe);
    apply_env(&mut old_cmd);
    let old_child = old_cmd
        .args([
            "web",
            "--dev-defaults",
            "--xdg",
            "--defaults-dir",
            defaults_dir.to_str().unwrap(),
            "--web-dir",
            mock_web_dir.to_str().unwrap(),
            "--addr",
            &addr1.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut old_guard = ProcessGuard(Some(old_child));
    wait_for_http_health(addr1, Duration::from_secs(20));

    let worker_json = xdg_runtime.join("ewe/worker.json");
    wait_for_file(&worker_json, Duration::from_secs(15));
    let worker_before: Value = serde_json::from_slice(&fs::read(&worker_json).unwrap()).unwrap();
    let worker_pid_before = worker_before["pid"].as_u64().expect("worker.json 应含 pid");

    // 3. 优雅退出旧实例释放 ewe.lock，由独立进程 `ewe _handoff` 切换到新版并校验健康回执与 Reloaded 标记
    if let Some(mut c) = old_guard.0.take() {
        let _ = Command::new("kill")
            .args(["-TERM", &c.id().to_string()])
            .status();
        let _ = c.wait();
    }

    let addr2 = free_loopback_addr();
    let health_ok = root.join("health_ok.json");
    let mut handoff_cmd = Command::new(&exe);
    apply_env(&mut handoff_cmd);
    let handoff_status = handoff_cmd
        .args([
            "_handoff",
            "--old",
            exe.to_str().unwrap(),
            "--new",
            exe.to_str().unwrap(),
            "--old-version",
            "0.0.9-prev",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--health-file",
            health_ok.to_str().unwrap(),
            "--timeout",
            "20",
            "--",
            "web",
            "--dev-defaults",
            "--xdg",
            "--defaults-dir",
            defaults_dir.to_str().unwrap(),
            "--web-dir",
            mock_web_dir.to_str().unwrap(),
            "--addr",
            &addr2.to_string(),
        ])
        .status()
        .unwrap();
    assert!(handoff_status.success(), "ewe _handoff 应成功切换");

    let receipt: Value = serde_json::from_slice(&fs::read(&health_ok).unwrap()).unwrap();
    assert_eq!(receipt["ok"], true);
    let new_pid = receipt["pid"].as_u64().unwrap() as u32;
    wait_for_http_health(addr2, Duration::from_secs(10));

    // 确认换版后复用同一个 detached Worker 进程，未重启后台 Worker
    let worker_after: Value = serde_json::from_slice(&fs::read(&worker_json).unwrap()).unwrap();
    assert_eq!(
        worker_after["pid"].as_u64(),
        Some(worker_pid_before),
        "ewe Core 换版不得重启独立 Sheepcote Worker"
    );

    // 确认活动会话流中已插入 `Reloaded (v0.0.9-prev → v<current>)` 系统标记（写入 data_dir/conversations.json）
    let expected_marker = format!("Reloaded (v0.0.9-prev → v{})", env!("CARGO_PKG_VERSION"));
    let convs_after_reload: Value =
        serde_json::from_slice(&fs::read(data_dir.join("conversations.json")).unwrap()).unwrap();
    assert!(
        convs_after_reload
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|c| c["messages"].as_array().into_iter().flatten())
            .any(|m| {
                m["role"].as_str() == Some("system")
                    && m["content"].as_str() == Some(expected_marker.as_str())
            }),
        "换版成功后应在活动会话插入 `{expected_marker}`，实际 conversations.json: {convs_after_reload}"
    );
    // 验证 /api/state 正常返回宿主方法清单
    let state_json = http_get_json(addr2, "/api/state");
    assert!(
        state_json["methods"]
            .as_array()
            .is_some_and(|m| m.iter().any(|v| v.as_str() == Some("v1.task.checkpoint.list")))
    );

    // 停止新版实例，准备测试候选崩溃自动回退
    stop_pid_if_alive(new_pid);

    // 4. 候选二进制崩溃：`_handoff` 应自动回退旧版，并在活动会话写入回退原因系统提示
    let bad_bin = root.join("bad_candidate.sh");
    fs::write(&bad_bin, "#!/bin/sh\nexit 17\n").unwrap();
    fs::set_permissions(&bad_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let addr3 = free_loopback_addr();
    let health_fail = root.join("health_fail.json");
    let mut rollback_cmd = Command::new(&exe);
    apply_env(&mut rollback_cmd);
    let rb_status = rollback_cmd
        .args([
            "_handoff",
            "--old",
            exe.to_str().unwrap(),
            "--new",
            bad_bin.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--health-file",
            health_fail.to_str().unwrap(),
            "--timeout",
            "10",
            "--",
            "web",
            "--dev-defaults",
            "--xdg",
            "--defaults-dir",
            defaults_dir.to_str().unwrap(),
            "--web-dir",
            mock_web_dir.to_str().unwrap(),
            "--addr",
            &addr3.to_string(),
        ])
        .status()
        .unwrap();
    assert!(rb_status.success(), "候选失败后 _handoff 应自动回退旧版");
    wait_for_http_health(addr3, Duration::from_secs(15));

    let convs_after_rb: Value =
        serde_json::from_slice(&fs::read(data_dir.join("conversations.json")).unwrap()).unwrap();
    assert!(
        convs_after_rb
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|c| c["messages"].as_array().into_iter().flatten())
            .any(|m| {
                m["role"].as_str() == Some("system")
                    && m["content"]
                        .as_str()
                        .is_some_and(|s| s.contains("已自动回退到旧版本"))
            }),
        "自动回退后应在活动会话报告原因，实际 conversations.json: {convs_after_rb}"
    );

    // 清理回退启动的旧版 ewe 与测试嵌入式 Worker
    if let Ok(raw) = fs::read(&worker_json)
        && let Ok(rec) = serde_json::from_slice::<Value>(&raw)
        && let Some(wpid) = rec["pid"].as_u64()
    {
        stop_pid_if_alive(wpid as u32);
    }
    // 查找并结束监听 addr3 的回退 ewe 进程（避免测试进程残留）
    let _ = Command::new("pkill")
        .args(["-f", &addr3.to_string()])
        .status();
    let _ = fs::remove_dir_all(&root);
}
