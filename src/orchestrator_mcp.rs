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
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

const DEFAULT_PROTOCOL: &str = "2024-11-05";
/// 单条 NDJSON 帧 / 单 HTTP chunk / 单次响应的最大允许字节数（16 MiB）。
const MAX_NDJSON_FRAME_BYTES: usize = 16 * 1024 * 1024;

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
        return read_chunked_ndjson_result(&mut reader, progress_token, stdout).await;
    }

    let mut raw = Vec::new();
    if let Some(len) = content_length {
        if len > MAX_NDJSON_FRAME_BYTES {
            bail!("Orchestrator Endpoint 响应超过上限 ({MAX_NDJSON_FRAME_BYTES} bytes)");
        }
        raw.resize(len, 0);
        reader.read_exact(&mut raw).await?;
    } else {
        let mut limited = reader.take((MAX_NDJSON_FRAME_BYTES as u64) + 1);
        limited.read_to_end(&mut raw).await?;
        if raw.len() > MAX_NDJSON_FRAME_BYTES {
            bail!("Orchestrator Endpoint 响应超过上限 ({MAX_NDJSON_FRAME_BYTES} bytes)");
        }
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

async fn read_chunked_ndjson_result<R, W>(
    reader: &mut R,
    progress_token: Option<&Value>,
    stdout: &mut W,
) -> Result<Value>
where
    R: AsyncBufRead + Unpin,
    W: Write,
{
    read_chunked_ndjson_result_with_limit(reader, progress_token, stdout, MAX_NDJSON_FRAME_BYTES)
        .await
}

/// 跨 HTTP chunk 的字节级行缓冲解析器（按 `\n` 切帧），保留多字节 UTF-8 完整性并限制单帧最大长度。
async fn read_chunked_ndjson_result_with_limit<R, W>(
    reader: &mut R,
    progress_token: Option<&Value>,
    stdout: &mut W,
    max_frame_bytes: usize,
) -> Result<Value>
where
    R: AsyncBufRead + Unpin,
    W: Write,
{
    let mut line_buf: Vec<u8> = Vec::new();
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
        if chunk_len > max_frame_bytes {
            bail!("Orchestrator chunk 长度超出上限 ({max_frame_bytes} bytes)");
        }
        let mut chunk = vec![0u8; chunk_len];
        reader.read_exact(&mut chunk).await?;
        // 消耗 chunk 尾部的 CRLF（兼容 LF）
        let mut crlf = String::new();
        let _ = reader.read_line(&mut crlf).await;

        let mut slice = chunk.as_slice();
        while let Some(nl_pos) = slice.iter().position(|&b| b == b'\n') {
            let head = &slice[..nl_pos];
            if line_buf.len().saturating_add(head.len()) > max_frame_bytes {
                bail!("Orchestrator NDJSON 单帧长度超过上限 ({max_frame_bytes} bytes)");
            }
            line_buf.extend_from_slice(head);
            slice = &slice[nl_pos + 1..];
            if let Some(result) = process_ndjson_frame(&line_buf, progress_token, stdout)? {
                return Ok(result);
            }
            line_buf.clear();
        }
        if !slice.is_empty() {
            if line_buf.len().saturating_add(slice.len()) > max_frame_bytes {
                bail!("Orchestrator NDJSON 单帧长度超过上限 ({max_frame_bytes} bytes)");
            }
            line_buf.extend_from_slice(slice);
        }
    }

    if !line_buf.is_empty()
        && let Some(result) = process_ndjson_frame(&line_buf, progress_token, stdout)?
    {
        return Ok(result);
    }

    bail!("Orchestrator Endpoint 流结束但未返回结果");
}

fn process_ndjson_frame<W: Write>(
    raw: &[u8],
    progress_token: Option<&Value>,
    stdout: &mut W,
) -> Result<Option<Value>> {
    let trimmed = trim_ascii_bytes(raw);
    if trimmed.is_empty() {
        return Ok(None);
    }
    let text = std::str::from_utf8(trimmed).context("Orchestrator NDJSON 帧包含非法 UTF-8")?;
    let frame: Value =
        serde_json::from_str(text).context("解析 Orchestrator NDJSON 帧 JSON 失败")?;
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
                let _ = write_json_line(stdout, &notif);
            }
            Ok(None)
        }
        Some("result") => {
            if frame.get("ok").and_then(Value::as_bool) == Some(true) {
                Ok(Some(frame.get("data").cloned().unwrap_or(Value::Null)))
            } else {
                let msg = frame
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("orchestrator error");
                bail!("{msg}");
            }
        }
        _ => Ok(None),
    }
}

fn trim_ascii_bytes(mut bytes: &[u8]) -> &[u8] {
    while let Some((first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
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

fn write_json_line<W: Write>(out: &mut W, val: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(val)?;
    line.push(b'\n');
    out.write_all(&line)?;
    out.flush()?;
    Ok(())
}

fn write_stdout_json(stdout: &mut std::io::Stdout, val: &Value) -> Result<()> {
    write_json_line(stdout, val)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_chunks(chunks: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for c in chunks {
            out.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
            out.extend_from_slice(c);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"0\r\n\r\n");
        out
    }

    #[tokio::test]
    async fn chunked_ndjson_reassembles_cross_chunk_utf8_and_progress_frames() {
        let progress_line =
            r#"{"type":"progress","progress":1,"message":"正在验收中"}"#.as_bytes();
        let mut stream_bytes = Vec::new();
        stream_bytes.extend_from_slice(progress_line);
        stream_bytes.push(b'\n');
        let result_line =
            r#"{"type":"result","ok":true,"data":{"summary":"中文编排响应完整保留"}}"#.as_bytes();
        stream_bytes.extend_from_slice(result_line);
        stream_bytes.push(b'\n');

        // 故意在中文 3 字节 UTF-8 字符中间切分多个 chunk
        let zh_pos = stream_bytes
            .windows("中".len())
            .position(|w| w == "中".as_bytes())
            .expect("contains 中文");
        let second_zh = stream_bytes[zh_pos + 3..]
            .windows("中".len())
            .position(|w| w == "中".as_bytes())
            .map(|p| zh_pos + 3 + p)
            .expect("contains second 中文");
        let chunk1 = &stream_bytes[..zh_pos + 1]; // 切断第一个“中”的第 1 字节
        let chunk2 = &stream_bytes[zh_pos + 1..second_zh + 2]; // 切断第二个“中”的第 2 字节
        let chunk3 = &stream_bytes[second_zh + 2..];
        let body = encode_chunks(&[chunk1, chunk2, chunk3]);

        let mut reader = BufReader::new(std::io::Cursor::new(body));
        let mut out = Vec::new();
        let ptok = json!("tok-1");
        let data = read_chunked_ndjson_result(&mut reader, Some(&ptok), &mut out)
            .await
            .unwrap();
        assert_eq!(data["summary"], "中文编排响应完整保留");

        let progress_out = String::from_utf8(out).unwrap();
        let notif: Value = serde_json::from_str(progress_out.trim()).unwrap();
        assert_eq!(notif["method"], "notifications/progress");
        assert_eq!(notif["params"]["progressToken"], "tok-1");
        assert_eq!(notif["params"]["message"], "正在验收中");
    }

    #[tokio::test]
    async fn chunked_ndjson_rejects_oversized_frame_and_handles_missing_trailing_newline() {
        // 1a. 单个 chunk 未超限，但跨 chunk 累积单帧超过上限必须报错
        let big = format!(
            "{{\"type\":\"result\",\"ok\":true,\"data\":\"{}\"}}\n",
            "x".repeat(80)
        );
        let chunks: Vec<&[u8]> = big.as_bytes().chunks(32).collect();
        let body_big = encode_chunks(&chunks);
        let mut reader = BufReader::new(std::io::Cursor::new(body_big));
        let mut out = Vec::new();
        let err = read_chunked_ndjson_result_with_limit(&mut reader, None, &mut out, 64)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("单帧长度超过上限"), "err={err}");

        // 1b. 单个 chunk 自身超过上限必须立即拒绝，避免先分配超大缓冲
        let body_huge_chunk = encode_chunks(&[big.as_bytes()]);
        let mut reader_chunk = BufReader::new(std::io::Cursor::new(body_huge_chunk));
        let mut out_chunk = Vec::new();
        let err_chunk =
            read_chunked_ndjson_result_with_limit(&mut reader_chunk, None, &mut out_chunk, 64)
                .await
                .unwrap_err();
        assert!(
            err_chunk.to_string().contains("chunk 长度超出上限"),
            "err_chunk={err_chunk}"
        );

        // 2. 末尾帧无尾随 \n 时在 0-chunk 结束时同样可正确解析
        let no_nl = br#"{"type":"result","ok":true,"data":{"ok":1}}"#;
        let body_no_nl = encode_chunks(&[&no_nl[..15], &no_nl[15..]]);
        let mut reader2 = BufReader::new(std::io::Cursor::new(body_no_nl));
        let mut out2 = Vec::new();
        let data = read_chunked_ndjson_result(&mut reader2, None, &mut out2)
            .await
            .unwrap();
        assert_eq!(data["ok"], 1);
    }

    #[tokio::test]
    async fn loopback_validation_chunk_extensions_and_error_frames() {
        // 1. 仅放行 http://127.0.0.1:<port> 与 http://[::1]:<port>
        assert_eq!(
            parse_loopback_endpoint("http://127.0.0.1:4321/rpc").unwrap(),
            "127.0.0.1:4321"
        );
        assert_eq!(
            parse_loopback_endpoint("http://[::1]:4321/rpc").unwrap(),
            "[::1]:4321"
        );
        assert!(parse_loopback_endpoint("https://127.0.0.1:4321/rpc").is_err());
        assert!(parse_loopback_endpoint("http://192.168.1.10:4321/rpc").is_err());
        assert!(parse_loopback_endpoint("http://localhost:4321/rpc").is_err());

        // 2. 兼容 RFC 9112 chunk extension（;ext=val），并正确传播 ok=false 的业务错误
        let err_frame = br#"{"type":"result","ok":false,"error":{"message":"permission denied"}}"#;
        let mut ext_body = Vec::new();
        ext_body.extend_from_slice(format!("{:x};ext=keep\r\n", err_frame.len()).as_bytes());
        ext_body.extend_from_slice(err_frame);
        ext_body.extend_from_slice(b"\r\n0;last=1\r\n\r\n");
        let mut reader = BufReader::new(std::io::Cursor::new(ext_body));
        let mut out = Vec::new();
        let err = read_chunked_ndjson_result(&mut reader, None, &mut out)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("permission denied"), "err={err}");

        // 3. 非法十六进制 chunk 长度必须报错
        let mut bad_hex = BufReader::new(std::io::Cursor::new(b"zz\r\nhello\r\n0\r\n\r\n".to_vec()));
        let mut out2 = Vec::new();
        assert!(
            read_chunked_ndjson_result(&mut bad_hex, None, &mut out2)
                .await
                .is_err()
        );

        // 4. 非法 UTF-8 帧必须报错
        let bad_utf8 = encode_chunks(&[&[0xff, 0xfe, b'\n']]);
        let mut bad_utf8_reader = BufReader::new(std::io::Cursor::new(bad_utf8));
        let mut out3 = Vec::new();
        let utf8_err = read_chunked_ndjson_result(&mut bad_utf8_reader, None, &mut out3)
            .await
            .unwrap_err();
        assert!(utf8_err.to_string().contains("UTF-8"), "err={utf8_err}");

        // 5. 流提前结束且无 result 帧必须报错
        let progress_only = encode_chunks(&[br#"{"type":"progress","progress":1,"message":"hi"}"#]);
        let mut eof_reader = BufReader::new(std::io::Cursor::new(progress_only));
        let mut out4 = Vec::new();
        let eof_err = read_chunked_ndjson_result(&mut eof_reader, None, &mut out4)
            .await
            .unwrap_err();
        assert!(eof_err.to_string().contains("未返回结果"), "err={eof_err}");
    }
}
