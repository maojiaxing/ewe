//! 只连接已有端点；不要在这里初始化 AppContext、日志、配置或 Worker。
#[path = "dev_mcp.rs"]
mod mcp;

use ewe_devtools::inspect_socket as ipc;
use ipc::Connection;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tokio::time::timeout;

type Result<T> = std::result::Result<T, String>;

pub(super) struct InvokeError {
    pub kind: String,
    pub operation_id: Option<String>,
}

impl From<String> for InvokeError {
    fn from(kind: String) -> Self {
        Self {
            kind,
            operation_id: None,
        }
    }
}

impl From<&str> for InvokeError {
    fn from(kind: &str) -> Self {
        Self::from(kind.to_owned())
    }
}

fn parse_mcp_target(args: &[String]) -> Option<Result<(Option<&str>, Option<&str>)>> {
    let mut instance = None;
    let mut view = None;
    let mut words = Vec::new();
    let mut bad = false;
    let mut iter = args.iter().map(String::as_str);
    while let Some(word) = iter.next() {
        match word {
            "--instance" if instance.is_none() => match iter.next() {
                Some(v) => instance = Some(v),
                None => bad = true,
            },
            "--view" if view.is_none() => match iter.next() {
                Some(v) => view = Some(v),
                None => bad = true,
            },
            x if x.starts_with('-') => {
                bad = true;
                if matches!(
                    x,
                    "--draft"
                        | "--revision"
                        | "--preview"
                        | "--name"
                        | "--operation-id"
                        | "--block"
                        | "--scope"
                        | "--mod"
                        | "--worktree"
                        | "--fixture"
                        | "--theme"
                        | "--since"
                        | "--test-id"
                        | "--text"
                        | "--expected-text"
                        | "--state"
                        | "--delta-y"
                        | "--timeout-ms"
                        | "--max-depth"
                        | "--max-nodes"
                        | "--run"
                        | "--code"
                        | "--artifact"
                        | "--offset"
                        | "--limit"
                        | "--wait-test-id"
                        | "--width"
                        | "--height"
                        | "--steps"
                ) {
                    let _ = iter.next();
                }
            }
            x => words.push(x),
        }
    }
    if words.as_slice() != ["mcp"] {
        return None;
    }
    if bad {
        Some(Err("invalid_params".into()))
    } else {
        Some(Ok((instance, view)))
    }
}

pub fn run(args: &[String]) -> i32 {
    if let Some(target) = parse_mcp_target(args) {
        let (instance, view) = match target {
            Ok(pair) => pair,
            Err(kind) => {
                eprintln!("{}", json!({"error":{"kind":kind}}));
                return 2;
            }
        };
        let status = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| ())
            .and_then(|rt| {
                rt.block_on(mcp::serve_stdio(instance, view))
                    .map_err(|_| ())
            });
        return if status.is_ok() { 0 } else { 2 };
    }
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "target_unavailable".into())
        .and_then(|rt| rt.block_on(execute(args)));
    let (value, code) = match result {
        Ok(data) if data["status"] == "failed" => (data, 1),
        Ok(data) if matches!(data["status"].as_str(), Some("stale" | "timeout")) => (data, 4),
        Ok(data) => (data, 0),
        Err(kind) => {
            let code = match kind.as_str() {
                "invalid_params" | "unsupported" | "protocol_error" => 2,
                "timeout" | "busy" | "stale" | "base_changed" | "runtime_not_ready"
                | "recovery_required" => 4,
                _ => 3,
            };
            (json!({"error":{"kind":kind}}), code)
        }
    };
    if args.iter().any(|a| a == "--json") {
        println!("{value}");
    } else {
        println!("{value:#}");
    }
    code
}

async fn call(stream: &mut Connection, id: u32, method: &str, params: Value) -> Result<Value> {
    let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    let pairing = method == "dev.pair";
    let seconds = if pairing {
        65
    } else if method == "dev.build.check" {
        60
    } else if method == "dev.workbench.check" {
        45
    } else if method == "dev.verify.run" {
        40
    } else if method == "dev.ui.capture" {
        30
    } else if method == "dev.ui.interact" {
        15
    } else {
        5
    };
    timeout(Duration::from_secs(seconds), async {
        ipc::write(stream, &request)
            .await
            .map_err(|_| "target_unavailable")?;
        let mut reply = ipc::read(stream).await.map_err(|_| "protocol_error")?;
        if pairing && reply["method"] == "dev.pair.pending" {
            eprintln!(
                "请核对宿主终端上的配对码 {}，并在宿主终端确认。",
                reply["params"]["code"]
            );
            reply = ipc::read(stream).await.map_err(|_| "protocol_error")?;
        }
        if reply["jsonrpc"] != "2.0" || reply["id"] != id {
            return Err("protocol_error".into());
        }
        if let Some(result) = reply.get_mut("result") {
            return Ok(result.take());
        }
        Err(reply["error"]["data"]["kind"]
            .as_str()
            .unwrap_or("protocol_error")
            .into())
    })
    .await
    .map_err(|_| "timeout")?
}

async fn hello(dir: &Path, id: &str) -> Result<(Connection, Value)> {
    let mut stream = timeout(Duration::from_secs(1), ipc::connect(dir, id))
        .await
        .map_err(|_| "timeout")?
        .map_err(|_| "not_running")?;
    let data = call(
        &mut stream,
        1,
        "dev.hello",
        json!({"protocol":1,"instanceId":id}),
    )
    .await?;
    if data["protocol"] != 1 || data["instanceId"] != id {
        return Err("protocol_error".into());
    }
    Ok((stream, data))
}

async fn execute(args: &[String]) -> Result<Value> {
    let mut instance = None;
    let mut view = None;
    let mut words = Vec::new();
    let mut follow = false;
    let mut p = json!({});
    let mut args = args.iter().map(String::as_str);
    while let Some(word) = args.next() {
        match word {
            "--json" => {}
            "--instance" if instance.is_none() => {
                instance = Some(args.next().ok_or("invalid_params")?)
            }
            "--view" if view.is_none() => view = Some(args.next().ok_or("invalid_params")?),
            "--follow" if !follow => follow = true,
            "--draft" if p["draftId"].is_null() => {
                p["draftId"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--revision" if p["revision"].is_null() => {
                p["revision"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--preview" if p["previewId"].is_null() => {
                p["previewId"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--name" if p["name"].is_null() => {
                p["name"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--operation-id" if p["operationId"].is_null() => {
                p["operationId"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--block" if p["blockId"].is_null() => {
                p["blockId"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--scope" if p["scope"].is_null() => {
                p["scope"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--mod" if p["modKey"].is_null() => {
                p["modKey"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--worktree" if p["worktreePath"].is_null() => {
                p["worktreePath"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--fixture" if p["fixture"].is_null() => {
                p["fixture"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--theme" if p["theme"].is_null() => {
                p["theme"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--since" if p["since"].is_null() => {
                p["since"] = json!(
                    args.next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or("invalid_params")?
                )
            }
            "--test-id" if p["testId"].is_null() => {
                p["testId"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--text" if p["text"].is_null() => {
                p["text"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--expected-text" if p["expectedText"].is_null() => {
                p["expectedText"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--state" if p["state"].is_null() => {
                p["state"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--delta-y" if p["deltaY"].is_null() => {
                p["deltaY"] = json!(
                    args.next()
                        .and_then(|n| n.parse::<f64>().ok())
                        .filter(|n| n.is_finite())
                        .ok_or("invalid_params")?
                )
            }
            "--timeout-ms" if p["timeoutMs"].is_null() => {
                p["timeoutMs"] = json!(
                    args.next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or("invalid_params")?
                )
            }
            "--max-depth" if p["maxDepth"].is_null() => {
                p["maxDepth"] = json!(
                    args.next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or("invalid_params")?
                )
            }
            "--max-nodes" if p["maxNodes"].is_null() => {
                p["maxNodes"] = json!(
                    args.next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or("invalid_params")?
                )
            }
            "--run" if p["runId"].is_null() => {
                p["runId"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--code" if p["code"].is_null() => {
                p["code"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--artifact" if p["artifactId"].is_null() => {
                p["artifactId"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--offset" if p["offset"].is_null() => {
                p["offset"] = json!(
                    args.next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or("invalid_params")?
                )
            }
            "--limit" if p["limit"].is_null() => {
                p["limit"] = json!(
                    args.next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or("invalid_params")?
                )
            }
            "--wait-test-id" if p["waitForTestId"].is_null() => {
                p["waitForTestId"] = json!(args.next().ok_or("invalid_params")?)
            }
            "--width" if p["width"].is_null() => {
                p["width"] = json!(
                    args.next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or("invalid_params")?
                )
            }
            "--height" if p["height"].is_null() => {
                p["height"] = json!(
                    args.next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or("invalid_params")?
                )
            }
            "--no-capture" if p["capture"].is_null() => {
                p["capture"] = json!(false);
            }
            "--steps" if p["steps"].is_null() => {
                let raw = args.next().ok_or("invalid_params")?;
                let parsed: Value = serde_json::from_str(raw).map_err(|_| "invalid_params")?;
                if !parsed.is_array() {
                    return Err("invalid_params".into());
                }
                p["steps"] = parsed;
            }
            x if x.starts_with('-') => return Err("invalid_params".into()),
            x => words.push(x),
        }
    }
    let (method, keys): (&str, &[&str]) = match words.as_slice() {
        ["instances"] => ("dev.hello", &[]),
        ["pair"]
            if matches!(
                p["scope"].as_str(),
                Some(
                    "inspect"
                        | "inspect,draft"
                        | "inspect,draft,preview"
                        | "inspect,draft,preview,capture"
                )
            ) && p["blockId"].is_string() =>
        {
            ("dev.pair", &["scope", "blockId"])
        }
        ["unpair"] => ("dev.unpair", &[]),
        ["inspect"] => ("dev.inspect", &["blockId"]),
        ["capabilities"] => ("dev.capabilities", &[]),
        ["mods", "list"] => ("dev.mod.list", &[]),
        ["mods", "inspect", name] if p["modKey"].is_null() => {
            p["modKey"] = json!(name);
            ("dev.mod.inspect", &["modKey"])
        }
        ["layout", "tree"] => ("dev.layout.tree", &["blockId"]),
        ["diagnostics"] => ("dev.diagnostics.list", &["modKey", "since"]),
        ["events"] => ("dev.events.subscribe", &["modKey", "since"]),
        ["telemetry"] => ("dev.telemetry.summary", &["limit"]),
        ["draft", "create"] if p["blockId"].is_string() && p["modKey"].is_string() => {
            ("dev.draft.create", &["modKey", "blockId", "operationId"])
        }
        ["draft", "status"] if p["draftId"].is_string() => ("dev.draft.status", &["draftId"]),
        ["draft", "discard"] if p["draftId"].is_string() => {
            ("dev.draft.discard", &["draftId", "operationId"])
        }
        ["check"] if p["draftId"].is_string() => ("dev.build.check", &["draftId", "operationId"]),
        ["preview", "open"] if p["draftId"].is_string() && p["revision"].is_string() => {
            ("dev.preview.open", &["draftId", "revision", "operationId"])
        }
        ["preview", "status"] if p["previewId"].is_string() => {
            ("dev.preview.status", &["previewId"])
        }
        ["preview", "close"] if p["previewId"].is_string() => {
            ("dev.preview.close", &["previewId", "operationId"])
        }
        ["preview", "worktree"] if p["worktreePath"].is_string() && p["modKey"].is_string() => (
            "dev.preview.worktree",
            &["worktreePath", "modKey", "fixture", "theme", "operationId"],
        ),
        ["fixture", "apply"] if p["previewId"].is_string() && p["name"].is_string() => {
            ("dev.fixture.apply", &["previewId", "name", "operationId"])
        }
        ["ui", "tree"] if p["previewId"].is_string() => {
            ("dev.ui.tree", &["previewId", "maxDepth", "maxNodes"])
        }
        ["ui", "get"] if p["previewId"].is_string() && p["testId"].is_string() => {
            ("dev.ui.query", &["previewId", "testId"])
        }
        ["ui", action @ ("click" | "input" | "scroll" | "wait")]
            if p["previewId"].is_string() && p["testId"].is_string() =>
        {
            p["action"] = json!(action);
            (
                "dev.ui.interact",
                match *action {
                    "click" => &["previewId", "action", "testId", "operationId"][..],
                    "input" => &["previewId", "action", "testId", "text", "operationId"][..],
                    "scroll" => &["previewId", "action", "testId", "deltaY", "operationId"][..],
                    "wait" => &[
                        "previewId",
                        "action",
                        "testId",
                        "state",
                        "expectedText",
                        "timeoutMs",
                        "operationId",
                    ][..],
                    _ => unreachable!(),
                },
            )
        }
        ["screenshot"] if p["previewId"].is_string() => ("dev.ui.capture", &["previewId"]),
        ["artifact", "read"] if p["artifactId"].is_string() => {
            ("dev.artifact.read", &["artifactId", "offset", "limit"])
        }
        ["verify"] if p["previewId"].is_string() => {
            ("dev.verify.run", &["previewId", "operationId"])
        }
        ["verify", "status"] if p["runId"].is_string() => ("dev.verify.status", &["runId"]),
        ["activate", "request"] if p["draftId"].is_string() && p["revision"].is_string() => (
            "dev.activation.request",
            &["draftId", "revision", "operationId"],
        ),
        ["activate", "status"] if p["code"].is_string() => ("dev.activation.status", &["code"]),
        ["workbench", "check"] => (
            "dev.workbench.check",
            &[
                "waitForTestId",
                "width",
                "height",
                "timeoutMs",
                "capture",
                "steps",
            ],
        ),
        _ => return Err("invalid_params".into()),
    };
    if (follow && method != "dev.events.subscribe")
        || p.as_object()
            .unwrap()
            .keys()
            .any(|k| !keys.contains(&k.as_str()))
    {
        return Err("invalid_params".into());
    }
    invoke(
        instance,
        view,
        method,
        p,
        keys,
        follow,
        true,
        AuthMode::HumanCli,
    )
    .await
    .map_err(|err| err.kind)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AuthMode {
    HumanCli,
    AgentHandle,
}

fn load_agent_handle_target() -> std::result::Result<(String, String, String), InvokeError> {
    let path = std::env::var_os(ipc::AGENT_HANDLE_ENV)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| InvokeError::from("denied"))?;
    let val = ipc::read_agent_handle(Path::new(&path)).map_err(|_| InvokeError::from("denied"))?;
    let instance_id = val["instanceId"]
        .as_str()
        .ok_or_else(|| InvokeError::from("denied"))?
        .to_owned();
    let view_id = val["viewId"]
        .as_str()
        .ok_or_else(|| InvokeError::from("denied"))?
        .to_owned();
    let token = val["token"]
        .as_str()
        .ok_or_else(|| InvokeError::from("denied"))?
        .to_owned();
    Ok((instance_id, view_id, token))
}

pub(super) async fn invoke(
    instance: Option<&str>,
    view: Option<&str>,
    method: &str,
    mut p: Value,
    keys: &[&str],
    follow: bool,
    cli_stderr: bool,
    auth_mode: AuthMode,
) -> std::result::Result<Value, InvokeError> {
    // 若已传入 Agent 会话句柄，先解析并用于定向路由；未传句柄时仍先探测本机宿主，
    // 无实例返回 `not_running`，有实例再在鉴权阶段拒绝（`denied`），且绝不回退人类 CLI token。
    let agent_binding = if auth_mode == AuthMode::AgentHandle && method != "dev.hello" {
        if std::env::var_os(ipc::AGENT_HANDLE_ENV).is_some_and(|v| !v.is_empty()) {
            let (h_instance, h_view, h_token) = load_agent_handle_target()?;
            if instance.is_some_and(|v| v != h_instance) || view.is_some_and(|v| v != h_view) {
                return Err("denied".into());
            }
            Some((h_instance, h_view, h_token))
        } else {
            None
        }
    } else {
        None
    };
    let effective_instance = agent_binding
        .as_ref()
        .map(|(i, _, _)| i.as_str())
        .or(instance);
    let effective_view = agent_binding.as_ref().map(|(_, v, _)| v.as_str()).or(view);

    let dir = ipc::runtime_dir(false).map_err(|_| "denied")?;
    let mut hosts = Vec::new();
    let mut selected = None;
    for id in ipc::instances(&dir).map_err(|_| "denied")? {
        if effective_instance.is_some_and(|v| v != id) {
            continue;
        }
        match hello(&dir, &id).await {
            Ok((stream, info)) => {
                hosts.push(info);
                selected = Some(stream);
            }
            Err(err) if err == "not_running" => {}
            Err(err) => return Err(err.into()),
        }
    }
    if method == "dev.hello" {
        return Ok(json!({"instances":hosts}));
    }
    let info = match hosts.as_slice() {
        [] => return Err("not_running".into()),
        [host] => host,
        _ => return Err("target_ambiguous".into()),
    };
    let id = info["instanceId"].as_str().ok_or("protocol_error")?;
    let views = info["views"].as_array().ok_or("protocol_error")?;
    let view = match (effective_view, views.as_slice()) {
        (Some(v), _) if views.iter().any(|s| s == v) => v,
        (Some(_), _) | (_, []) => return Err("target_unavailable".into()),
        (None, [v]) => v.as_str().ok_or("protocol_error")?,
        _ => return Err("target_ambiguous".into()),
    };
    p["viewId"] = json!(view);
    let mut stream = selected.ok_or("not_running")?;
    if method == "dev.pair" {
        if auth_mode == AuthMode::AgentHandle {
            return Err("denied".into());
        }
        let mut result = call(&mut stream, 2, method, p).await?;
        let token = result
            .as_object_mut()
            .and_then(|r| r.remove("token"))
            .ok_or("protocol_error")?;
        ipc::save_token(&dir, id, view, token.as_str().ok_or("protocol_error")?)
            .map_err(|_| "denied")?;
        return Ok(result);
    }
    let token = match auth_mode {
        AuthMode::AgentHandle => match &agent_binding {
            Some((_, _, t)) => t.clone(),
            None => return Err("denied".into()),
        },
        AuthMode::HumanCli => ipc::token(&dir, id, view).map_err(|_| "denied")?,
    };
    call(
        &mut stream,
        2,
        "dev.auth",
        json!({"token":token,"viewId":view}),
    )
    .await?;
    if keys.contains(&"operationId") && p["operationId"].is_null() {
        p["operationId"] = json!(ipc::operation_id());
    }
    if follow {
        // 每次取一页都重新检查授权和游标，断开 CLI 不会留下宿主订阅任务。
        loop {
            let page = call(&mut stream, 3, method, p.clone()).await?;
            if page["gap"] == true {
                println!("{}", json!({"gap":true,"earliest":page["earliest"]}));
            }
            for event in page["items"].as_array().ok_or("protocol_error")? {
                println!("{event}");
            }
            p["since"] = page["next"].clone();
            if page["more"] != true {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
    }
    let operation = p
        .get("operationId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut result = call(&mut stream, 3, method, p).await.map_err(|kind| {
        if cli_stderr && let Some(id) = &operation {
            eprintln!("操作 ID：{id}，请先核对状态，再决定是否用 --operation-id 重试。");
        }
        InvokeError {
            kind,
            operation_id: operation.clone(),
        }
    })?;
    if let Some(id) = operation {
        result["operationId"] = json!(id);
    }
    if method == "dev.unpair" && auth_mode == AuthMode::HumanCli {
        ipc::forget(&dir, id, view).map_err(|_| "denied")?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn parse_mcp_target_parses_flags_and_rejects_invalid_options() {
        assert_eq!(parse_mcp_target(&s(&["mcp"])), Some(Ok((None, None))));
        assert_eq!(
            parse_mcp_target(&s(&["--instance", "inst-1", "mcp", "--view", "view-1"])),
            Some(Ok((Some("inst-1"), Some("view-1"))))
        );
        // 非 mcp 子命令返回 None，交给普通 CLI 路径
        assert_eq!(parse_mcp_target(&s(&["instances"])), None);
        assert_eq!(parse_mcp_target(&s(&["inspect", "--block", "b1"])), None);

        // 缺少参数值或附带不支持的选项必须返回 invalid_params
        assert_eq!(
            parse_mcp_target(&s(&["mcp", "--instance"])),
            Some(Err("invalid_params".into()))
        );
        assert_eq!(
            parse_mcp_target(&s(&["mcp", "--view"])),
            Some(Err("invalid_params".into()))
        );
        assert_eq!(
            parse_mcp_target(&s(&["mcp", "--draft", "d1"])),
            Some(Err("invalid_params".into()))
        );
        assert_eq!(
            parse_mcp_target(&s(&["mcp", "--unknown"])),
            Some(Err("invalid_params".into()))
        );
        // 重复 --instance 会退回普通 CLI 解析并由 execute 拒绝
        assert_eq!(
            parse_mcp_target(&s(&["mcp", "--instance", "a", "--instance", "b"])),
            None
        );
    }

    #[tokio::test]
    async fn execute_rejects_invalid_cli_arguments_before_ipc() {
        let invalid_cases: &[&[&str]] = &[
            &[],
            &["unknown-cmd"],
            &["pair", "--scope", "inspect"],
            &["pair", "--scope", "admin", "--block", "panel-toolbox"],
            &["draft", "create", "--block", "workspace-side"],
            &["preview", "open", "--draft", "d1"],
            &["ui", "click", "--preview", "p1"],
            &["ui", "click", "--preview", "p1", "--test-id", "btn", "--text", "extra"],
            &["ui", "scroll", "--preview", "p1", "--test-id", "list", "--delta-y", "NaN"],
            &["ui", "scroll", "--preview", "p1", "--test-id", "list", "--delta-y", "inf"],
            &["diagnostics", "--since", "not-a-number"],
            &["inspect", "--follow"],
            &["instances", "--draft", "d1"],
            &["--instance", "a", "--instance", "b", "instances"],
            &["--unknown-flag", "instances"],
            &["activate", "request", "--draft", "d1"],
            &["activate", "status"],
        ];

        for case in invalid_cases {
            let err = execute(&s(case))
                .await
                .expect_err(&format!("expected invalid_params for {case:?}"));
            assert_eq!(err, "invalid_params", "unexpected error for {case:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invoke_agent_handle_enforces_binding_blocks_pairing_and_never_falls_back_to_cli_token()
    {
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Mutex, OnceLock};

        static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let _env_guard = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();

        struct EnvRestore {
            xdg: Option<OsString>,
            handle: Option<OsString>,
            root: std::path::PathBuf,
        }
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                unsafe {
                    match &self.xdg {
                        Some(v) => std::env::set_var("XDG_RUNTIME_DIR", v),
                        None => std::env::remove_var("XDG_RUNTIME_DIR"),
                    }
                    match &self.handle {
                        Some(v) => std::env::set_var(ipc::AGENT_HANDLE_ENV, v),
                        None => std::env::remove_var(ipc::AGENT_HANDLE_ENV),
                    }
                }
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        let instance_id = ipc::operation_id();
        let view_id = ipc::operation_id();
        let other_view_id = ipc::operation_id();
        let root = std::env::temp_dir().join(format!("ewe-dev-cli-{}", instance_id));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();

        let _restore = EnvRestore {
            xdg: std::env::var_os("XDG_RUNTIME_DIR"),
            handle: std::env::var_os(ipc::AGENT_HANDLE_ENV),
            root: root.clone(),
        };
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", &root);
            std::env::remove_var(ipc::AGENT_HANDLE_ENV);
        }

        let runtime_dir = ipc::runtime_dir(true).unwrap();
        // 预先落盘一个人类 CLI token，确保 AgentHandle 模式绝不回退使用它
        ipc::save_token(&runtime_dir, &instance_id, &view_id, "human-cli-secret").unwrap();

        let (mut listener, _endpoint) = ipc::listen(&runtime_dir, &instance_id).unwrap();
        let inst_srv = instance_id.clone();
        let view_srv = view_id.clone();
        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let inst_c = inst_srv.clone();
                let view_c = view_srv.clone();
                tokio::spawn(async move {
                    let mut conn = ipc::Connection::new(stream);
                    loop {
                        let Ok(req) = ipc::read(&mut conn).await else {
                            break;
                        };
                        let id = req["id"].clone();
                        let method = req["method"].as_str().unwrap_or("");
                        let resp = match method {
                            "dev.hello" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocol": 1,
                                    "instanceId": inst_c,
                                    "views": [view_c],
                                }
                            }),
                            "dev.auth" => {
                                let tok = req["params"]["token"].as_str().unwrap_or("");
                                if tok == "agent-handle-secret" {
                                    json!({ "jsonrpc": "2.0", "id": id, "result": { "ok": true } })
                                } else {
                                    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": "denied", "data": { "kind": "denied" } } })
                                }
                            }
                            "dev.inspect" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "status": "ok", "authedAs": "agent" }
                            }),
                            _ => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "unsupported", "data": { "kind": "unsupported" } } }),
                        };
                        if ipc::write(&mut conn, &resp).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        // 1. 无 EWE_DEV_AGENT_HANDLE 时：拒绝且绝不回退人类 CLI token
        let no_handle_err = invoke(
            None,
            None,
            "dev.inspect",
            json!({}),
            &[],
            false,
            false,
            AuthMode::AgentHandle,
        )
        .await
        .err()
        .expect("missing agent handle must be denied");
        assert_eq!(no_handle_err.kind, "denied");

        // 写入有效 AgentHandle 文件（dev-agent-<ULID>.handle + 0600 私有权限）
        let handle_path = root.join(format!("dev-agent-{}.handle", ipc::operation_id()));
        std::fs::write(
            &handle_path,
            serde_json::to_vec(&json!({
                "instanceId": instance_id,
                "viewId": view_id,
                "token": "agent-handle-secret",
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::set_permissions(&handle_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        unsafe {
            std::env::set_var(ipc::AGENT_HANDLE_ENV, &handle_path);
        }

        // 2. 指定与句柄不匹配的 instance 或 view 时立即拒绝
        let bad_inst_err = invoke(
            Some("01OTHER0000000000000000000"),
            None,
            "dev.inspect",
            json!({}),
            &[],
            false,
            false,
            AuthMode::AgentHandle,
        )
        .await
        .err()
        .expect("mismatched instance must be denied");
        assert_eq!(bad_inst_err.kind, "denied");

        let bad_view_err = invoke(
            None,
            Some(&other_view_id),
            "dev.inspect",
            json!({}),
            &[],
            false,
            false,
            AuthMode::AgentHandle,
        )
        .await
        .err()
        .expect("mismatched view must be denied");
        assert_eq!(bad_view_err.kind, "denied");

        // 3. AgentHandle 模式禁止调用 dev.pair
        let pair_err = invoke(
            None,
            None,
            "dev.pair",
            json!({ "scope": "inspect", "blockId": "panel-toolbox" }),
            &["scope", "blockId"],
            false,
            false,
            AuthMode::AgentHandle,
        )
        .await
        .err()
        .expect("AgentHandle must never be allowed to call dev.pair");
        assert_eq!(pair_err.kind, "denied");

        // 4. 有效 AgentHandle 调用 dev.inspect 走独立 agent token 成功
        let ok = invoke(
            None,
            None,
            "dev.inspect",
            json!({}),
            &[],
            false,
            false,
            AuthMode::AgentHandle,
        )
        .await
        .unwrap_or_else(|e| panic!("expected AgentHandle inspect to succeed, got {}", e.kind));
        assert_eq!(ok["authedAs"], "agent");

        server.abort();
    }
}
