//! 只连接已有端点；不要在这里初始化 AppContext、日志、配置或 Worker。
use ewe_platform::devtools::ipc;
use ipc::Connection;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tokio::time::timeout;

type Result<T> = std::result::Result<T, String>;

pub fn run(args: &[String]) -> i32 {
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "target_unavailable".into())
        .and_then(|rt| rt.block_on(execute(args)));
    let (value, code) = match result {
        Ok(data) if data["status"] == "failed" => (data, 1),
        Ok(data) if data["status"] == "stale" => (data, 4),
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
            "--since" if p["since"].is_null() => {
                p["since"] = json!(
                    args.next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or("invalid_params")?
                )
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
                Some("inspect" | "inspect,draft" | "inspect,draft,preview")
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
        ["draft", "create"] if p["blockId"].is_string() && p["modKey"].is_string() => {
            ("dev.draft.create", &["modKey", "blockId", "operationId"])
        }
        ["draft", "status"] if p["draftId"].is_string() => ("dev.draft.status", &["draftId"]),
        ["draft", "discard"] if p["draftId"].is_string() => {
            ("dev.draft.discard", &["draftId", "operationId"])
        }
        ["check"] if p["draftId"].is_string() => ("dev.build.check", &["draftId", "operationId"]),
        ["preview", "open"] if p["draftId"].is_string() && p["revision"].is_string() => (
            "dev.preview.open",
            &["draftId", "revision", "operationId"],
        ),
        ["preview", "status"] if p["previewId"].is_string() => {
            ("dev.preview.status", &["previewId"])
        }
        ["preview", "close"] if p["previewId"].is_string() => {
            ("dev.preview.close", &["previewId", "operationId"])
        }
        ["fixture", "apply"] if p["previewId"].is_string() && p["name"].is_string() => (
            "dev.fixture.apply",
            &["previewId", "name", "operationId"],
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
    let dir = ipc::runtime_dir(false).map_err(|_| "denied")?;
    let mut hosts = Vec::new();
    let mut selected = None;
    for id in ipc::instances(&dir).map_err(|_| "denied")? {
        if instance.is_some_and(|v| v != id) {
            continue;
        }
        match hello(&dir, &id).await {
            Ok((stream, info)) => {
                hosts.push(info);
                selected = Some(stream);
            }
            Err(err) if err == "not_running" => {}
            Err(err) => return Err(err),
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
    let view = match (view, views.as_slice()) {
        (Some(v), _) if views.iter().any(|s| s == v) => v,
        (Some(_), _) | (_, []) => return Err("target_unavailable".into()),
        (None, [v]) => v.as_str().ok_or("protocol_error")?,
        _ => return Err("target_ambiguous".into()),
    };
    p["viewId"] = json!(view);
    let mut stream = selected.ok_or("not_running")?;
    if method == "dev.pair" {
        let mut result = call(&mut stream, 2, method, p).await?;
        let token = result
            .as_object_mut()
            .and_then(|r| r.remove("token"))
            .ok_or("protocol_error")?;
        ipc::save_token(&dir, id, view, token.as_str().ok_or("protocol_error")?)
            .map_err(|_| "denied")?;
        return Ok(result);
    }
    let token = ipc::token(&dir, id, view).map_err(|_| "denied")?;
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
    let operation = p.get("operationId").cloned();
    let mut result = call(&mut stream, 3, method, p).await.inspect_err(|_| {
        if let Some(id) = &operation {
            eprintln!("操作 ID：{id}，请先核对状态，再决定是否用 --operation-id 重试。");
        }
    })?;
    if let Some(id) = operation {
        result["operationId"] = id;
    }
    if method == "dev.unpair" {
        ipc::forget(&dir, id, view).map_err(|_| "denied")?;
    }
    Ok(result)
}
