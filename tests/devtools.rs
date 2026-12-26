#![cfg(any(feature = "web", feature = "desktop"))]

use serde_json::Value;
use std::process::Command;

#[tokio::test]
async fn defaults_are_live_sources_not_an_install_target() {
    use ewe::bootstrap::AppContext;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("defaults");
    for dir in ["mods", "frame/settings", "layouts"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let layout = root.join("layouts/main.json");
    let original = include_str!("../defaults/layouts/main.json");
    std::fs::write(&layout, original).unwrap();
    assert!(AppContext::init_defaults(&root, tmp.path(), root.join("cache")).is_err());
    let ctx = AppContext::init_defaults(&root, tmp.path(), tmp.path().join("cache")).unwrap();
    assert!(ctx.bridge.is_none());
    assert_eq!(ctx.user_mods_dir, root.canonicalize().unwrap().join("mods"));
    assert_eq!(
        ctx.user_frame_dir,
        root.canonicalize().unwrap().join("frame")
    );
    assert!(!root.join("mods/installed.json").exists());
    assert!(!root.join("ewe.d.ts").exists());
    let mut shell = ctx.shell.lock().unwrap();
    assert!(shell.apply_layout_json(original).is_err());
    shell
        .update_setting("font_size", serde_json::json!(16))
        .unwrap();
    assert!(!root.join("settings.json").exists());
    assert_eq!(std::fs::read_to_string(layout).unwrap(), original);
}

#[cfg(feature = "bridge-sheepcote")]
#[tokio::test]
async fn dev_defaults_without_mock_enables_bridge_while_keeping_defaults_read_only() {
    use ewe::bootstrap::AppContext;
    use ewe_shell::paths::EwePaths;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("defaults");
    for dir in ["mods", "frame/settings", "layouts"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let original = include_str!("../defaults/layouts/main.json");
    std::fs::write(root.join("layouts/main.json"), original).unwrap();

    let paths = EwePaths {
        config_dir: tmp.path().join("ignored-config"),
        data_dir: tmp.path().join("data"),
        state_dir: tmp.path().join("state"),
        cache_dir: tmp.path().join("cache"),
    };
    let ctx = AppContext::init_defaults_with_options(&root, paths, None, None, false).unwrap();
    assert!(ctx.bridge.is_some());
    assert_eq!(ctx.config_dir, root.canonicalize().unwrap());
    assert!(ctx.shell.lock().unwrap().read_only_config);
    assert!(!root.join("mods/installed.json").exists());
    assert!(!root.join("ewe.d.ts").exists());
    ctx.shutdown();
}

#[test]
fn runtime_rejects_incomplete_and_stale_assets() {
    use ewe_devtools::preview_worker::{
        NSH_WEB_VERSION, OFFICIAL_BROWSER_JS_FILES, is_runtime_dir_complete,
    };
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    std::fs::create_dir(dir.join("browser")).unwrap();
    for file in ["nsh.wasm.gz", "nsh.js"] {
        std::fs::write(dir.join(file), "").unwrap();
    }
    for file in OFFICIAL_BROWSER_JS_FILES {
        std::fs::write(dir.join("browser").join(file), "").unwrap();
    }
    let manifest = dir.join("manifest.json");
    std::fs::write(&manifest, r#"{"nshPlatformWebVersion":"0.10.1"}"#).unwrap();
    assert!(!is_runtime_dir_complete(dir));
    std::fs::write(
        &manifest,
        serde_json::json!({"nshPlatformWebVersion": NSH_WEB_VERSION}).to_string(),
    )
    .unwrap();
    assert!(is_runtime_dir_complete(dir));
    std::fs::remove_file(dir.join("browser/rewrite.js")).unwrap();
    assert!(!is_runtime_dir_complete(dir));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_demand_preview_worker_subprocess_lifecycle() {
    use ewe_devtools::preview::StandalonePreviewPayload;
    use ewe_devtools::preview_worker::{OFFICIAL_BROWSER_JS_FILES, PreviewWorkerManager};
    use serde_json::json;
    use std::path::PathBuf;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = tmp.path().join("cache");
    let nsh_dir = cache_dir.join("nsh-web");
    std::fs::create_dir_all(nsh_dir.join("browser")).unwrap();
    std::fs::write(nsh_dir.join("nsh.wasm"), b"\0asm\x01\0\0\0").unwrap();
    std::fs::write(nsh_dir.join("nsh.js"), "export async function createPlayer(){}").unwrap();
    for f in OFFICIAL_BROWSER_JS_FILES {
        std::fs::write(nsh_dir.join("browser").join(f), "").unwrap();
    }

    let mgr = PreviewWorkerManager::new(PathBuf::from(env!("CARGO_BIN_EXE_ewe")));
    // 1. 按需启动：未签发票据前不拉起任何子进程或端口
    assert!(mgr.running_port().is_none());

    let payload = StandalonePreviewPayload {
        preview_id: "p-worker-1".into(),
        mod_key: "session-stats".into(),
        mod_id: "mod.local.session-stats".into(),
        revision: "rev-1".into(),
        load_id: 1,
        declared_caps: json!({"host": ["v1.agent.active.get"]}),
        js_code: "console.log('preview-ok');".into(),
        harness_code: None,
        fixture_name: "two-sessions".into(),
        agent: json!({"sessions": []}),
        theme: json!({"is_dark": true, "tokens": {}}),
    };

    // 2. 首次签发票据时按需拉起 `_dev-preview` 子进程
    let (port, handle) = mgr.issue_ticket(&cache_dir, None, payload).await.unwrap();
    assert!(port > 0);
    assert_eq!(mgr.running_port(), Some(port));

    async fn http_req(port: u16, raw: &str) -> String {
        let mut sock = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        sock.write_all(raw.as_bytes()).await.unwrap();
        let mut out = String::new();
        sock.read_to_string(&mut out).await.unwrap();
        out
    }

    let rewrite = http_req(
        port,
        &format!("GET /nsh/browser/rewrite.js HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(rewrite.starts_with("HTTP/1.1 200"), "{rewrite}");

    // 3. 生产 API 不存在于独立预览子进程中（返回 404）
    let api_resp = http_req(
        port,
        &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(api_resp.starts_with("HTTP/1.1 404"), "{api_resp}");

    // 4. 一次性消费 HTML 与 bundle 票据
    let ticket = &handle.ticket;
    let html1 = http_req(
        port,
        &format!(
            "GET /__dev/preview.html?ticket={ticket} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(html1.starts_with("HTTP/1.1 200"), "{html1}");
    assert!(html1.contains("p-worker-1"));
    let html2 = http_req(
        port,
        &format!(
            "GET /__dev/preview.html?ticket={ticket} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(html2.starts_with("HTTP/1.1 401"), "{html2}");

    let bundle = http_req(
        port,
        &format!(
            "GET /__dev/preview.bundle.js?ticket={ticket} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(bundle.starts_with("HTTP/1.1 200"), "{bundle}");
    assert!(bundle.contains("preview-ok"));

    // 5. 挂载终态通过子进程 stdout 回传至父进程 receipt_rx
    let body = r#"{"state":"mounted"}"#;
    let state_resp = http_req(
        port,
        &format!(
            "POST /__dev/preview.state?ticket={ticket} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
    .await;
    assert!(state_resp.starts_with("HTTP/1.1 204"), "{state_resp}");
    let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), handle.receipt_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt.state, "mounted");

    // 6. 夹具命令通过父进程 stdin 转发至子进程 /__dev/preview.cmd
    handle
        .cmd_tx
        .send(json!({"type": "fixture", "name": "three-sessions"}))
        .await
        .unwrap();
    let cmd_resp = http_req(
        port,
        &format!(
            "GET /__dev/preview.cmd?ticket={ticket} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(cmd_resp.starts_with("HTTP/1.1 200"), "{cmd_resp}");
    assert!(cmd_resp.contains("three-sessions"));

    // 7. 回收后子进程退出、端口释放
    mgr.shutdown_sync();
    assert!(mgr.running_port().is_none());
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err());
}

#[test]
fn no_host_no_side_effects() {
    let root = std::env::temp_dir().join(format!("ewe-test-dev-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    for (args, code) in [
        (vec!["dev", "instances"], 0),
        (vec!["dev", "inspect", "--block", "toolbox"], 3),
        (
            vec![
                "dev",
                "pair",
                "--block",
                "toolbox",
                "--scope",
                "draft",
            ],
            2,
        ),
        (vec!["dev", "diagnostics", "--since", "bad"], 2),
        (
            vec![
                "dev",
                "ui",
                "get",
                "--preview",
                "p1",
                "--test-id",
                "session-count",
            ],
            3,
        ),
        (vec!["dev", "verify", "--preview", "p1"], 3),
        (vec!["dev", "screenshot", "--preview", "p1"], 3),
        (
            vec![
                "dev",
                "artifact",
                "read",
                "--artifact",
                "art-01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "--offset",
                "0",
                "--limit",
                "1024",
            ],
            3,
        ),
        (
            vec![
                "dev",
                "artifact",
                "read",
                "--artifact",
                "a1",
                "--limit",
                "bad",
            ],
            2,
        ),
        (
            vec![
                "dev",
                "ui",
                "scroll",
                "--preview",
                "p1",
                "--test-id",
                "x",
                "--delta-y",
                "nan",
            ],
            2,
        ),
        (
            vec![
                "dev",
                "ui",
                "wait",
                "--preview",
                "p1",
                "--test-id",
                "x",
                "--timeout-ms",
                "bad",
            ],
            2,
        ),
        (
            vec![
                "dev",
                "activate",
                "request",
                "--draft",
                "d1",
                "--revision",
                "r1",
            ],
            3,
        ),
        (vec!["dev", "activate", "status", "--code", "ABCD1234"], 3),
        (vec!["dev", "activate", "approve", "--code", "ABCD1234"], 2),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_ewe"))
            .env_clear()
            .env("HOME", &root)
            .env("XDG_RUNTIME_DIR", &root)
            .current_dir(&root)
            .args(&args)
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        let data: Value = serde_json::from_slice(&output.stdout).unwrap();
        if code == 0 {
            assert_eq!(data["instances"], serde_json::json!([]));
        }
        if code == 3 {
            assert_eq!(data["error"]["kind"], "not_running");
        }
    }
    let output = Command::new(env!("CARGO_BIN_EXE_ewe"))
        .env_clear()
        .env("HOME", &root)
        .current_dir(&root)
        .args(["web", "--devtools", "--addr", "0.0.0.0:0"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let output = Command::new(env!("CARGO_BIN_EXE_ewe"))
        .env_clear()
        .env("HOME", &root)
        .current_dir(&root)
        .args(["--devtools", "--web-addr", "0.0.0.0:0"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn mcp_no_host_no_side_effects() {
    use std::io::Write;
    use std::process::Stdio;

    let root = std::env::temp_dir().join(format!("ewe-test-mcp-empty-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    // Unsupported flag rejected immediately without waiting on stdin.
    let bad = Command::new(env!("CARGO_BIN_EXE_ewe"))
        .env_clear()
        .env("HOME", &root)
        .env("XDG_RUNTIME_DIR", &root)
        .current_dir(&root)
        .args(["dev", "mcp", "--json"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));

    let mut child = Command::new(env!("CARGO_BIN_EXE_ewe"))
        .env_clear()
        .env("HOME", &root)
        .env("XDG_RUNTIME_DIR", &root)
        .current_dir(&root)
        .args(["dev", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05"}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"ewe_dev_instances","arguments":{{}}}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"ewe_dev_inspect","arguments":{{"blockId":"toolbox"}}}}}}"#
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "ewe-devtools");
    assert_eq!(replies[1]["result"]["isError"], false);
    let inst: Value =
        serde_json::from_str(replies[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(inst["instances"], serde_json::json!([]));
    assert_eq!(replies[2]["result"]["isError"], true);
    let err: Value =
        serde_json::from_str(replies[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err["error"]["kind"], "not_running");

    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    std::fs::remove_dir(root).unwrap();
}

#[tokio::test]
async fn mcp_live_ipc_auth_forwarding_and_error_mapping() {
    use ewe_devtools::inspect_socket as ipc;
    use serde_json::json;
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    const INSTANCE: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
    const VIEW: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAW";
    const GRANT_ID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAX";
    const HUMAN_SECRET: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const SECRET: &str = "deadbeef0123456789abcdef0123456789abcdef0123456789abcdef01234567";

    // macOS 的临时目录（/var/folders/...）常超过 Unix socket 路径长度上限（SUN_LEN≈104），
    // 测试用短路径 /tmp；生产 `runtime_dir` 已有同样回退。
    #[cfg(unix)]
    let xdg = std::path::PathBuf::from(format!("/tmp/ewe-test-mcp-live-{}", std::process::id()));
    #[cfg(not(unix))]
    let xdg = std::env::temp_dir().join(format!("ewe-test-mcp-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&xdg);
    std::fs::create_dir(&xdg).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&xdg, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let dir = ipc::prepare(xdg.join("ewe"), true).unwrap();

    let (mut listener, _guard) = ipc::listen(&dir, INSTANCE).unwrap();
    // 人类 CLI token 存在，但 ewe dev mcp 绝不复用它
    ipc::save_token(&dir, INSTANCE, VIEW, HUMAN_SECRET).unwrap();
    let handle_path = ipc::save_agent_handle(
        &dir,
        GRANT_ID,
        &json!({
            "version": 1,
            "grantId": GRANT_ID,
            "sessionId": "conv-mcp-test",
            "instanceId": INSTANCE,
            "viewId": VIEW,
            "blockId": "toolbox",
            "scope": "inspect,draft,preview",
            "token": SECRET,
        }),
    )
    .unwrap();

    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            if ipc::check_peer(&stream).is_err() {
                continue;
            }
            tokio::spawn(async move {
                let mut conn = ipc::Connection::new(stream);
                let mut authed = false;
                while let Ok(req) = ipc::read(&mut conn).await {
                    let id = req["id"].clone();
                    let method = req["method"].as_str().unwrap_or_default();
                    let p = &req["params"];
                    let reply = match method {
                        "dev.hello" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocol": 1,
                                "instanceId": INSTANCE,
                                "platform": "web",
                                "views": [VIEW],
                            }
                        }),
                        "dev.auth" => {
                            if p["token"] == SECRET && p["viewId"] == VIEW {
                                authed = true;
                                json!({"jsonrpc":"2.0","id":id,"result":{"scope":"inspect,draft,preview"}})
                            } else {
                                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32001,"message":"denied","data":{"kind":"denied"}}})
                            }
                        }
                        _ if !authed => {
                            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32001,"message":"denied","data":{"kind":"denied"}}})
                        }
                        "dev.inspect" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "instanceId": INSTANCE,
                                "viewId": VIEW,
                                "platform": "web",
                                "blockId": p["blockId"],
                            }
                        }),
                        "dev.draft.create" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "draftId": "d42",
                                "modKey": p["modKey"],
                                "receivedOp": p["operationId"],
                            }
                        }),
                        "dev.verify.run" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "runId": "v1",
                                "status": "failed",
                                "checks": [{"name": "reactive_update", "status": "failed"}]
                            }
                        }),
                        "dev.ui.capture" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32001, "message": "unsupported", "data": {"kind": "unsupported"}}
                        }),
                        "dev.artifact.read" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "artifactId": p["artifactId"],
                                "mimeType": "image/png",
                                "offset": p["offset"],
                                "chunkBytes": 4,
                                "nextOffset": 4,
                                "eof": true,
                                "encoding": "base64",
                                "data": "iVBORw=="
                            }
                        }),
                        "dev.build.check" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32001, "message": "base_changed", "data": {"kind": "base_changed"}}
                        }),
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32001, "message": "unsupported", "data": {"kind": "unsupported"}}
                        }),
                    };
                    if ipc::write(&mut conn, &reply).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    // 0) 未传入 EWE_DEV_AGENT_HANDLE 时，即使人类 CLI token 存在也必须返回 denied
    let mut no_handle = tokio::process::Command::new(env!("CARGO_BIN_EXE_ewe"))
        .env_clear()
        .env("HOME", &xdg)
        .env("XDG_RUNTIME_DIR", &xdg)
        .current_dir(&xdg)
        .args(["dev", "--instance", INSTANCE, "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = no_handle.stdin.take().unwrap();
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ewe_dev_inspect","arguments":{"blockId":"toolbox"}}});
        let mut line = serde_json::to_vec(&req).unwrap();
        line.push(b'\n');
        stdin.write_all(&line).await.unwrap();
        stdin.shutdown().await.unwrap();
    }
    let no_handle_out = no_handle.wait_with_output().await.unwrap();
    assert_eq!(no_handle_out.status.code(), Some(0));
    let denied_reply: Value =
        serde_json::from_str(String::from_utf8(no_handle_out.stdout).unwrap().trim()).unwrap();
    assert_eq!(denied_reply["result"]["isError"], true);
    let denied_body: Value = serde_json::from_str(
        denied_reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(denied_body["error"]["kind"], "denied");

    // 1) 传入独立 Agent 会话句柄 EWE_DEV_AGENT_HANDLE
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_ewe"))
        .env_clear()
        .env("HOME", &xdg)
        .env("XDG_RUNTIME_DIR", &xdg)
        .env(ipc::AGENT_HANDLE_ENV, &handle_path)
        .current_dir(&xdg)
        .args(["dev", "--instance", INSTANCE, "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let mut stdin = child.stdin.take().unwrap();
        let reqs = [
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ewe_dev_instances","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ewe_dev_inspect","arguments":{"blockId":"toolbox"}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ewe_dev_draft_create","arguments":{"modKey":"session-stats","blockId":"toolbox"}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"ewe_dev_verify_run","arguments":{"previewId":"p1"}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"ewe_dev_screenshot","arguments":{"previewId":"p1"}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"ewe_dev_check","arguments":{"draftId":"d42","operationId":"op-check-1"}}}),
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"ewe_dev_artifact_read","arguments":{"artifactId":"art-01ARZ3NDEKTSV4RRFFQ69G5FAV","offset":0,"limit":1024}}}),
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"ewe_dev_inspect","arguments":{"viewId":"01ARZ3NDEKTSV4RRFFQ69G5FAY","blockId":"toolbox"}}}),
        ];
        for req in reqs {
            let mut line = serde_json::to_vec(&req).unwrap();
            line.push(b'\n');
            stdin.write_all(&line).await.unwrap();
        }
        stdin.shutdown().await.unwrap();
    }

    let output = child.wait_with_output().await.unwrap();
    server.abort();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stdout.contains(SECRET), "token leaked to stdout");
    assert!(!stderr.contains(SECRET), "token leaked to stderr");

    let replies: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replies.len(), 8);

    let body = |i: usize| -> Value {
        serde_json::from_str(replies[i]["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };

    // 1. instances
    assert_eq!(replies[0]["result"]["isError"], false);
    assert_eq!(body(0)["instances"][0]["instanceId"], INSTANCE);

    // 2. inspect (authenticated via dev.auth)
    assert_eq!(replies[1]["result"]["isError"], false);
    assert_eq!(body(1)["blockId"], "toolbox");

    // 3. draft create auto-generates operationId and echoes it
    assert_eq!(replies[2]["result"]["isError"], false);
    let draft = body(2);
    assert_eq!(draft["draftId"], "d42");
    assert!(draft["operationId"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(draft["operationId"], draft["receivedOp"]);

    // 4. verify failed -> isError: true with full structured report
    assert_eq!(replies[3]["result"]["isError"], true);
    assert_eq!(body(3)["status"], "failed");

    // 5. screenshot unsupported -> isError: true + error.kind == "unsupported"
    assert_eq!(replies[4]["result"]["isError"], true);
    assert_eq!(body(4)["error"]["kind"], "unsupported");

    // 6. check error -> preserves error.kind == "base_changed" and caller operationId
    assert_eq!(replies[5]["result"]["isError"], true);
    let check_err = body(5);
    assert_eq!(check_err["error"]["kind"], "base_changed");
    assert_eq!(check_err["operationId"], "op-check-1");

    // 7. artifact read -> returns bounded base64 chunk & metadata
    assert_eq!(replies[6]["result"]["isError"], false);
    let art = body(6);
    assert_eq!(art["artifactId"], "art-01ARZ3NDEKTSV4RRFFQ69G5FAV");
    assert_eq!(art["encoding"], "base64");
    assert_eq!(art["eof"], true);

    // 8. mismatched viewId rejected with denied before hitting host
    assert_eq!(replies[7]["result"]["isError"], true);
    assert_eq!(body(7)["error"]["kind"], "denied");

    let _ = std::fs::remove_dir_all(&xdg);
}
