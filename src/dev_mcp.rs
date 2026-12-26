//! Thin stdio MCP (JSON-RPC 2.0) adapter over the local `ewe dev` IPC client.
//! Reuses host auth, target routing, methods, and `error.kind` without duplicating
//! build/preview/verify/activation logic or exposing pairing/approval commands.

use super::{AuthMode, invoke};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

const MAX_LINE: usize = 256 * 1024;
const DEFAULT_PROTOCOL: &str = "2024-11-05";

struct ToolSpec {
    name: &'static str,
    method: &'static str,
    description: &'static str,
    keys: &'static [&'static str],
    required: &'static [&'static str],
    with_view: bool,
}

const TOOLS: &[ToolSpec] = &[
    ToolSpec {
        name: "ewe_dev_instances",
        method: "dev.hello",
        description: "Enumerate running local ewe DevTools instances without starting a host.",
        keys: &[],
        required: &[],
        with_view: false,
    },
    ToolSpec {
        name: "ewe_dev_inspect",
        method: "dev.inspect",
        description: "Inspect host platform, resolved paths, layout layers, and authorized slot.",
        keys: &["blockId"],
        required: &[],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_capabilities",
        method: "dev.capabilities",
        description: "Query granted scopes, implemented methods, SDK path, and unsupported items.",
        keys: &[],
        required: &[],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_mods_list",
        method: "dev.mod.list",
        description: "List observed mod state for the authorized slot.",
        keys: &[],
        required: &[],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_mods_inspect",
        method: "dev.mod.inspect",
        description: "Inspect source, built, and mounted revisions of the authorized mod.",
        keys: &["modKey"],
        required: &["modKey"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_layout_tree",
        method: "dev.layout.tree",
        description: "Inspect authored, effective, and rendered layout layers for the authorized slot.",
        keys: &["blockId"],
        required: &[],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_diagnostics",
        method: "dev.diagnostics.list",
        description: "Read bounded build, mount, and runtime diagnostics from cursor `since`.",
        keys: &["modKey", "since"],
        required: &[],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_events",
        method: "dev.events.subscribe",
        description: "Fetch one bounded page of DevTools events and host call summaries.",
        keys: &["modKey", "since"],
        required: &[],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_telemetry",
        method: "dev.telemetry.summary",
        description: "Read aggregated DevTools/MCP tool call failure counts, latency, and recent failure samples for periodic entropy reduction.",
        keys: &["limit"],
        required: &[],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_draft_create",
        method: "dev.draft.create",
        description: "Create an isolated draft workspace for a new mod in an authorized slot.",
        keys: &["modKey", "blockId", "operationId"],
        required: &["modKey", "blockId"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_draft_status",
        method: "dev.draft.status",
        description: "Query current draft metadata, baseline, scenario, and latest check status.",
        keys: &["draftId"],
        required: &["draftId"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_draft_discard",
        method: "dev.draft.discard",
        description: "Close associated previews and remove a draft workspace without touching production.",
        keys: &["draftId", "operationId"],
        required: &["draftId"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_check",
        method: "dev.build.check",
        description: "Validate draft files, permissions, derived layout, and bundle into an immutable revision.",
        keys: &["draftId", "operationId"],
        required: &["draftId"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_preview_open",
        method: "dev.preview.open",
        description: "Open an isolated preview for a checked draft revision.",
        keys: &["draftId", "revision", "operationId"],
        required: &["draftId", "revision"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_preview_status",
        method: "dev.preview.status",
        description: "Query live mount and visibility status of an isolated preview.",
        keys: &["previewId"],
        required: &["previewId"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_preview_close",
        method: "dev.preview.close",
        description: "Close and destroy an isolated preview instance.",
        keys: &["previewId", "operationId"],
        required: &["previewId"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_worktree_preview",
        method: "dev.preview.worktree",
        description: "Build a single shipped mod or frame from a registered git worktree and return a temporary loopback previewUrl (isolated, no production session access).",
        keys: &["worktreePath", "modKey", "fixture", "theme", "operationId"],
        required: &["worktreePath", "modKey"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_fixture_apply",
        method: "dev.fixture.apply",
        description: "Apply a fixed mock fixture (e.g. two-sessions, three-sessions, empty-sessions, theme-light, theme-dark) to a preview.",
        keys: &["previewId", "name", "operationId"],
        required: &["previewId", "name"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_ui_tree",
        method: "dev.ui.tree",
        description: "Read a bounded UI node tree from an isolated preview.",
        keys: &["previewId", "maxDepth", "maxNodes"],
        required: &["previewId"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_ui_query",
        method: "dev.ui.query",
        description: "Query a node by stable testId inside an isolated preview.",
        keys: &["previewId", "testId"],
        required: &["previewId", "testId"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_ui_interact",
        method: "dev.ui.interact",
        description: "Perform an enumerated UI action (click, input, scroll, wait) on a testId inside a preview.",
        keys: &[
            "previewId",
            "action",
            "testId",
            "text",
            "deltaY",
            "state",
            "expectedText",
            "timeoutMs",
            "operationId",
        ],
        required: &["previewId", "action", "testId"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_screenshot",
        method: "dev.ui.capture",
        description: "Capture a cropped preview PNG (requires capture scope and local Chromium) and return artifactId, dimensions, and digest.",
        keys: &["previewId"],
        required: &["previewId"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_artifact_read",
        method: "dev.artifact.read",
        description: "Read a bounded base64 chunk (<= 128 KiB raw) and metadata of a captured preview artifact by artifactId.",
        keys: &["artifactId", "offset", "limit"],
        required: &["artifactId"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_verify_run",
        method: "dev.verify.run",
        description: "Run the host-owned fixed verification scenario against an isolated preview.",
        keys: &["previewId", "operationId"],
        required: &["previewId"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_verify_status",
        method: "dev.verify.status",
        description: "Query status and evidence of a verification run by runId.",
        keys: &["runId"],
        required: &["runId"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_activate_request",
        method: "dev.activation.request",
        description: "Submit a pending activation proposal for user confirmation on the host interactive terminal (never auto-approves).",
        keys: &["draftId", "revision", "operationId"],
        required: &["draftId", "revision"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_activate_status",
        method: "dev.activation.status",
        description: "Query status of a pending or completed activation proposal by code.",
        keys: &["code"],
        required: &["code"],
        with_view: true,
    },
    ToolSpec {
        name: "ewe_dev_workbench_check",
        method: "dev.workbench.check",
        description: "Dev-defaults only: run a headless Chromium CDP self-check against the loopback workbench (strictly isolated from /__dev/shell/* and top-level approval bar), returning console/runtime errors, step results, and an optional PNG artifactId.",
        keys: &[
            "waitForTestId",
            "width",
            "height",
            "timeoutMs",
            "capture",
            "steps",
        ],
        required: &[],
        with_view: true,
    },
];

fn field_schema(key: &str) -> Value {
    match key {
        "since" | "timeoutMs" | "maxDepth" | "maxNodes" | "offset" | "limit" | "width"
        | "height" => {
            json!({"type": "integer", "minimum": 0})
        }
        "deltaY" => json!({"type": "number"}),
        "capture" => json!({"type": "boolean"}),
        "steps" => json!({
            "type": "array",
            "maxItems": 16,
            "items": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["click", "input", "wait", "press"]},
                    "testId": {"type": "string"},
                    "text": {"type": "string"},
                    "state": {"type": "string", "enum": ["visible", "hidden", "text"]},
                    "expectedText": {"type": "string"},
                    "timeoutMs": {"type": "integer", "minimum": 100},
                    "key": {"type": "string", "enum": ["Escape", "Enter", "Tab", "Backspace"]}
                },
                "required": ["action"]
            }
        }),
        "action" => json!({"type": "string", "enum": ["click", "input", "scroll", "wait"]}),
        _ => json!({"type": "string"}),
    }
}

fn tool_schema(spec: &ToolSpec) -> Value {
    let mut props = Map::new();
    props.insert(
        "instanceId".into(),
        json!({"type": "string", "description": "Optional target DevTools instance ID."}),
    );
    if spec.with_view {
        props.insert(
            "viewId".into(),
            json!({"type": "string", "description": "Optional target view ID."}),
        );
    }
    for &key in spec.keys {
        props.insert(key.into(), field_schema(key));
    }
    let mut schema = json!({
        "type": "object",
        "properties": props,
        "additionalProperties": false,
    });
    if !spec.required.is_empty() {
        schema["required"] = json!(spec.required);
    }
    schema
}

fn tools_list() -> Value {
    let items: Vec<Value> = TOOLS
        .iter()
        .map(|spec| {
            json!({
                "name": spec.name,
                "description": spec.description,
                "inputSchema": tool_schema(spec),
            })
        })
        .collect();
    json!({"tools": items})
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_err(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn tool_result(payload: Value, is_error: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": payload.to_string()}],
        "isError": is_error,
    })
}

fn validate_field(key: &str, value: &Value) -> bool {
    match key {
        "since" | "timeoutMs" | "maxDepth" | "maxNodes" | "offset" | "limit" | "width"
        | "height" => value.as_u64().is_some(),
        "deltaY" => value.as_f64().is_some_and(f64::is_finite),
        "capture" => value.is_boolean(),
        "steps" => value.is_array(),
        "action" => matches!(value.as_str(), Some("click" | "input" | "scroll" | "wait")),
        _ => value.is_string(),
    }
}

fn allowed_keys<'a>(spec: &'a ToolSpec, args: &Map<String, Value>) -> Option<&'a [&'a str]> {
    if spec.method != "dev.ui.interact" {
        return Some(spec.keys);
    }
    match args.get("action").and_then(Value::as_str)? {
        "click" => Some(&["previewId", "action", "testId", "operationId"]),
        "input" => Some(&["previewId", "action", "testId", "text", "operationId"]),
        "scroll" => Some(&["previewId", "action", "testId", "deltaY", "operationId"]),
        "wait" => Some(&[
            "previewId",
            "action",
            "testId",
            "state",
            "expectedText",
            "timeoutMs",
            "operationId",
        ]),
        _ => None,
    }
}

async fn handle_tool_call(
    id: Value,
    params: &Value,
    default_instance: Option<&str>,
    default_view: Option<&str>,
) -> Value {
    let Some(obj) = params.as_object() else {
        return rpc_err(id, -32602, "params must be an object");
    };
    let Some(name) = obj.get("name").and_then(Value::as_str) else {
        return rpc_err(id, -32602, "missing tool name");
    };
    let Some(spec) = TOOLS.iter().find(|t| t.name == name) else {
        return rpc_err(id, -32602, "unknown tool");
    };
    let raw_args = match obj.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return rpc_ok(
                id,
                tool_result(json!({"error": {"kind": "invalid_params"}}), true),
            );
        }
    };

    let mut args = raw_args;
    let instance_owned = match args.remove("instanceId") {
        None => None,
        Some(Value::String(s)) => Some(s),
        Some(_) => {
            return rpc_ok(
                id,
                tool_result(json!({"error": {"kind": "invalid_params"}}), true),
            );
        }
    };
    let view_owned = match args.remove("viewId") {
        None => None,
        Some(Value::String(s)) if spec.with_view => Some(s),
        Some(_) => {
            return rpc_ok(
                id,
                tool_result(json!({"error": {"kind": "invalid_params"}}), true),
            );
        }
    };

    let Some(keys) = allowed_keys(spec, &args) else {
        return rpc_ok(
            id,
            tool_result(json!({"error": {"kind": "invalid_params"}}), true),
        );
    };
    if spec.required.iter().any(|k| !args.contains_key(*k))
        || args
            .iter()
            .any(|(k, v)| !keys.contains(&k.as_str()) || !validate_field(k, v))
    {
        return rpc_ok(
            id,
            tool_result(json!({"error": {"kind": "invalid_params"}}), true),
        );
    }

    let instance = instance_owned.as_deref().or(default_instance);
    let view = view_owned.as_deref().or(default_view);
    match invoke(
        instance,
        view,
        spec.method,
        Value::Object(args),
        keys,
        false,
        false,
        AuthMode::AgentHandle,
    )
    .await
    {
        Ok(data) => {
            let is_err = data["status"] == "failed"
                || matches!(data["status"].as_str(), Some("stale" | "timeout"));
            rpc_ok(id, tool_result(data, is_err))
        }
        Err(err) => {
            let mut payload = json!({"error": {"kind": err.kind}});
            if let Some(op) = err.operation_id {
                payload["operationId"] = json!(op);
            }
            rpc_ok(id, tool_result(payload, true))
        }
    }
}

async fn handle_line(
    line: &[u8],
    default_instance: Option<&str>,
    default_view: Option<&str>,
) -> Option<Value> {
    let req: Value = match serde_json::from_slice(line) {
        Ok(v) => v,
        Err(_) => return Some(rpc_err(Value::Null, -32700, "parse error")),
    };
    let Some(obj) = req.as_object() else {
        return Some(rpc_err(Value::Null, -32600, "invalid request"));
    };
    let Some(id) = obj.get("id").cloned() else {
        // JSON-RPC notifications (e.g. notifications/initialized) do not get responses.
        return None;
    };
    if !matches!(id, Value::String(_) | Value::Number(_) | Value::Null)
        || obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
    {
        return Some(rpc_err(Value::Null, -32600, "invalid request"));
    }
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(rpc_err(id, -32600, "invalid request"));
    };
    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
    Some(match method {
        "initialize" => {
            let requested = params.get("protocolVersion").and_then(Value::as_str);
            let version = match requested {
                Some(v @ ("2024-11-05" | "2025-03-26" | "2025-06-18")) => v,
                _ => DEFAULT_PROTOCOL,
            };
            rpc_ok(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {
                        "name": "ewe-devtools",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
            )
        }
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, tools_list()),
        "tools/call" => handle_tool_call(id, &params, default_instance, default_view).await,
        _ => rpc_err(id, -32601, "method not found"),
    })
}

pub(super) async fn serve<R, W>(
    reader: R,
    mut writer: W,
    default_instance: Option<&str>,
    default_view: Option<&str>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = (&mut reader)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut buf)
            .await?;
        if n == 0 {
            return Ok(());
        }
        if buf.len() > MAX_LINE && !buf.ends_with(b"\n") {
            let reply = rpc_err(Value::Null, -32600, "message too large");
            let mut out = serde_json::to_vec(&reply)?;
            out.push(b'\n');
            writer.write_all(&out).await?;
            writer.flush().await?;
            return Ok(());
        }
        let trimmed = std::str::from_utf8(&buf).map(str::trim);
        if trimmed.is_ok_and(str::is_empty) {
            continue;
        }
        let slice = trimmed.map(str::as_bytes).unwrap_or(&buf);
        if let Some(reply) = handle_line(slice, default_instance, default_view).await {
            let mut out = serde_json::to_vec(&reply)?;
            out.push(b'\n');
            writer.write_all(&out).await?;
            writer.flush().await?;
        }
    }
}

pub(super) async fn serve_stdio(
    default_instance: Option<&str>,
    default_view: Option<&str>,
) -> std::io::Result<()> {
    serve(
        tokio::io::stdin(),
        tokio::io::stdout(),
        default_instance,
        default_view,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn exchange(input: &str) -> Vec<Value> {
        let mut out = Vec::new();
        serve(input.as_bytes(), &mut out, None, None).await.unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn mcp_handshake_tools_and_safety_boundaries() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"unknown/method"}"#,
            "\n",
            "not-json\n",
        );
        let replies = exchange(input).await;
        assert_eq!(replies.len(), 5);
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], "ewe-devtools");
        assert_eq!(replies[1]["id"], 2);
        assert_eq!(replies[1]["result"], json!({}));

        let tools = replies[2]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), TOOLS.len());
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        // Pairing, unpairing, and host approval/rollback are never exposed as MCP tools.
        for forbidden in ["pair", "unpair", "approve", "confirm", "rollback"] {
            assert!(
                !names.iter().any(|n| n.contains(forbidden)),
                "unexpected tool matching {forbidden}: {names:?}"
            );
        }
        assert!(names.contains(&"ewe_dev_instances"));
        assert!(names.contains(&"ewe_dev_verify_run"));
        assert!(names.contains(&"ewe_dev_activate_request"));

        assert_eq!(replies[3]["error"]["code"], -32601);
        assert_eq!(replies[4]["error"]["code"], -32700);
    }

    #[tokio::test]
    async fn mcp_validates_tool_arguments_and_rejects_oversize() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ewe_dev_activate_approve","arguments":{}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ewe_dev_ui_interact","arguments":{"previewId":"p1","action":"click","testId":"t1","text":"extra"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ewe_dev_diagnostics","arguments":{"since":-1}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"ewe_dev_instances","arguments":{"viewId":"v1"}}}"#,
            "\n",
        );
        let replies = exchange(input).await;
        assert_eq!(replies.len(), 4);
        assert_eq!(replies[0]["error"]["code"], -32602);
        for reply in &replies[1..] {
            assert_eq!(reply["result"]["isError"], true);
            let body: Value =
                serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(body["error"]["kind"], "invalid_params");
        }

        let big = vec![b'x'; MAX_LINE + 16];
        let mut out = Vec::new();
        serve(&big[..], &mut out, None, None).await.unwrap();
        let reply: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(reply["error"]["code"], -32600);
    }
}
