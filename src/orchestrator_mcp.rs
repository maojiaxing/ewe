//! 极薄编排 stdio MCP 适配器（`ewe orchestrator mcp`，JSON-RPC 2.0）：
//! - 每次工具列举或调用均从 `EWE_ORCHESTRATOR_HANDLE` 读取宿主原子覆写的短期句柄（`endpoint` + `token`）；
//! - 通过 HTTP/1.1 `POST /rpc` + `Authorization: Bearer <token>` 转发至常开 `OrchestratorEndpoint`；
//! - 解析服务端 `Transfer-Encoding: chunked` NDJSON 心跳流，收到 `{"type":"progress",...}` 且客户端携带
//!   `_meta.progressToken` 时立即转译输出 MCP `notifications/progress`，防止长等待超时；
//! - 零 Sheepcote 依赖、零本地业务裁定，一切权限/模型/路由均由 ewe 宿主权威裁定。

use anyhow::{Context, Result, anyhow, bail};
use ewe_core::orchestrator::OrchestratorHandleFile;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

const DEFAULT_PROTOCOL: &str = "2024-11-05";

pub fn run(args: &[String]) -> i32 {
    let handle_path = args
        .iter()
        .position(|a| a == "--handle")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("EWE_ORCHESTRATOR_HANDLE").map(PathBuf::from));
    let Some(handle_path) = handle_path else {
        eprintln!("ewe orchestrator mcp: missing EWE_ORCHESTRATOR_HANDLE or --handle");
        return 2;
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("ewe orchestrator mcp: tokio runtime init failed: {err}");
            return 1;
        }
    };

    match serve_stdio(&rt, handle_path) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("ewe orchestrator mcp error: {err:#}");
            1
        }
    }
}

fn read_handle(path: &PathBuf) -> Result<OrchestratorHandleFile> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("读取编排句柄失败: {}", path.display()))?;
    serde_json::from_str(&raw).context("解析编排句柄 JSON 失败")
}

fn serve_stdio(rt: &tokio::runtime::Runtime, handle_path: PathBuf) -> Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut reader = std::io::BufReader::new(stdin.lock());
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        // 无 id 为 JSON-RPC 通知（如 notifications/initialized），无需响应
        let Some(id) = id else {
            continue;
        };

        let resp = match method {
            "initialize" => {
                let proto = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(DEFAULT_PROTOCOL);
                rpc_ok(
                    id,
                    json!({
                        "protocolVersion": proto,
                        "capabilities": { "tools": {} },
                        "serverInfo": {
                            "name": "ewe-orchestrator",
                            "version": env!("CARGO_PKG_VERSION"),
                        }
                    }),
                )
            }
            "ping" => rpc_ok(id, json!({})),
            "tools/list" => {
                match rt.block_on(call_endpoint(
                    &handle_path,
                    "tools/list",
                    json!({}),
                    None,
                    &mut stdout,
                )) {
                    Ok(data) => rpc_ok(id, data),
                    Err(err) => rpc_err(id, -32000, &err.to_string()),
                }
            }
            "tools/call" => {
                let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let progress_token = params
                    .get("_meta")
                    .and_then(|m| m.get("progressToken"))
                    .cloned();
                match rt.block_on(call_endpoint(
                    &handle_path,
                    tool_name,
                    args,
                    progress_token.as_ref(),
                    &mut stdout,
                )) {
                    Ok(data) => rpc_ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": data.to_string() }],
                            "isError": false,
                        }),
                    ),
                    Err(err) => rpc_ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": json!({ "error": { "message": err.to_string() } }).to_string() }],
                            "isError": true,
                        }),
                    ),
                }
            }
            other => rpc_err(id, -32601, &format!("method not found: {other}")),
        };

        write_stdout_json(&mut stdout, &resp)?;
    }
    Ok(())
}

/// 通过 HTTP/1.1 POST + Chunked NDJSON 心跳流调用本机 `OrchestratorEndpoint`。
async fn call_endpoint(
    handle_path: &PathBuf,
    method: &str,
    params: Value,
    progress_token: Option<&Value>,
    stdout: &mut std::io::Stdout,
) -> Result<Value> {
    let handle = read_handle(handle_path)?;
    let addr = parse_loopback_endpoint(&handle.endpoint)?;
    let mut stream = TcpStream::connect(&addr)
        .await
        .with_context(|| format!("连接 Orchestrator Endpoint ({addr}) 失败"))?;

    let body = serde_json::to_vec(&json!({
        "method": method,
        "params": params,
    }))?;
    let req_head = format!(
        "POST /rpc HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        handle.token,
        body.len()
    );
    stream.write_all(req_head.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    if reader.read_line(&mut status_line).await? == 0 {
        bail!("Orchestrator Endpoint 提前关闭连接");
    }
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    loop {
        let mut h = String::new();
        let n = reader.read_line(&mut h).await?;
        if n == 0 || h == "\r\n" || h == "\n" {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_ascii_lowercase();
            if key == "transfer-encoding" && val.contains("chunked") {
                is_chunked = true;
            } else if key == "content-length" {
                content_length = val.parse().ok();
            }
        }
    }

    if status_code != 200 {
        let mut err_buf = String::new();
        let _ = reader.read_to_string(&mut err_buf).await;
        bail!("Orchestrator Endpoint 返回 HTTP {status_code}: {}", err_buf.trim());
    }

    if is_chunked {
        loop {
            let mut size_line = String::new();
            if reader.read_line(&mut size_line).await? == 0 {
                break;
            }
            let size_hex = size_line.split(';').next().unwrap_or("").trim();
            if size_hex.is_empty() {
                continue;
            }
            let chunk_len = usize::from_str_radix(size_hex, 16)
                .with_context(|| format!("无效 chunk 长度: {size_hex}"))?;
            if chunk_len == 0 {
                break;
            }
            let mut chunk = vec![0u8; chunk_len];
            reader.read_exact(&mut chunk).await?;
            // 消耗 chunk 尾部的 CRLF
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf).await;

            for raw_line in String::from_utf8_lossy(&chunk).lines() {
                let trimmed = raw_line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(frame) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                match frame.get("type").and_then(Value::as_str) {
                    Some("progress") => {
                        if let Some(ptok) = progress_token {
                            let notif = json!({
                                "jsonrpc": "2.0",
                                "method": "notifications/progress",
                                "params": {
                                    "progressToken": ptok,
                                    "progress": frame.get("progress").cloned().unwrap_or(json!(1)),
                                    "message": frame.get("message").cloned().unwrap_or(json!("running")),
                                }
                            });
                            let _ = write_stdout_json(stdout, &notif);
                        }
                    }
                    Some("result") => {
                        if frame.get("ok").and_then(Value::as_bool) == Some(true) {
                            return Ok(frame.get("data").cloned().unwrap_or(Value::Null));
                        }
                        let msg = frame
                            .get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(Value::as_str)
                            .unwrap_or("orchestrator error");
                        bail!("{msg}");
                    }
                    _ => {}
                }
            }
        }
        bail!("Orchestrator Endpoint 流结束但未返回结果");
    }

    let mut raw = Vec::new();
    if let Some(len) = content_length {
        raw.resize(len, 0);
        reader.read_exact(&mut raw).await?;
    } else {
        reader.read_to_end(&mut raw).await?;
    }
    let frame: Value = serde_json::from_slice(&raw)?;
    if frame.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(frame.get("data").cloned().unwrap_or(Value::Null))
    } else {
        Err(anyhow!(
            "{}",
            frame
                .get("error")
                .and_then(|e| e.as_str().or_else(|| e.get("message").and_then(Value::as_str)))
                .unwrap_or("orchestrator error")
        ))
    }
}

fn parse_loopback_endpoint(url: &str) -> Result<String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("仅支持本机 http:// 编排端点: {url}"))?;
    let host_port = rest.split('/').next().unwrap_or("");
    if !host_port.starts_with("127.0.0.1:") && !host_port.starts_with("[::1]:") {
        bail!("编排端点必须为 loopback 地址: {url}");
    }
    Ok(host_port.to_string())
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_err(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn write_stdout_json(stdout: &mut std::io::Stdout, val: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(val)?;
    line.push(b'\n');
    stdout.write_all(&line)?;
    stdout.flush()?;
    Ok(())
}
