#![cfg(any(feature = "web", feature = "desktop"))]

use serde_json::Value;
use std::process::Command;

#[cfg(feature = "web")]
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
        (vec!["dev", "inspect", "--block", "right-sidebar"], 3),
        (
            vec![
                "dev",
                "pair",
                "--block",
                "right-sidebar",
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
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"ewe_dev_inspect","arguments":{{"blockId":"right-sidebar"}}}}}}"#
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
            "blockId": "right-sidebar",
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
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ewe_dev_inspect","arguments":{"blockId":"right-sidebar"}}});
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
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ewe_dev_inspect","arguments":{"blockId":"right-sidebar"}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ewe_dev_draft_create","arguments":{"modKey":"session-stats","blockId":"right-sidebar"}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"ewe_dev_verify_run","arguments":{"previewId":"p1"}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"ewe_dev_screenshot","arguments":{"previewId":"p1"}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"ewe_dev_check","arguments":{"draftId":"d42","operationId":"op-check-1"}}}),
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"ewe_dev_artifact_read","arguments":{"artifactId":"art-01ARZ3NDEKTSV4RRFFQ69G5FAV","offset":0,"limit":1024}}}),
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"ewe_dev_inspect","arguments":{"viewId":"01ARZ3NDEKTSV4RRFFQ69G5FAY","blockId":"right-sidebar"}}}),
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
    assert_eq!(body(1)["blockId"], "right-sidebar");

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
