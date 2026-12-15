//! Rust 内置 Web 宿主服务（axum + WebSocket）：
//! - 薄协议适配层：所有 `v1.*` RPC 直接委派给 `ewe-core::HostRegistry`，与 Desktop 共享同一套实现；
//! - 复用 `ewe-shell` 跨端 Bundler（`WebModRegistry`）直接编译并下发真实 Mod（`mods/*` 与 `frame/*`），
//!   消除 Web 端重复手写 UI；
//! - 默认从编译期内嵌的 `assets/web/` 提供页面与浏览器端 NSH 运行时，传 `--web-dir <dir>` 时支持磁盘热调试；
//! - 安全加固：绑定非 loopback 地址时强制要求 Bearer / `?token=` 鉴权、收紧 CORS，并在服务端执行 Mod 能力白名单校验。

pub mod mods;

use crate::bootstrap::AppContext;
use crate::web::mods::WebModRegistry;
use anyhow::Result;
use axum::{
    Json, Router,
    extract::{
        Path as AxumPath, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use ewe_core::{
    copy_store::{CopyId, CopyStorage, fnv1a64},
    host::{CommandInvocation, host_events, host_methods, is_host_method_allowed},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tower_http::{
    cors::{AllowOrigin, CorsLayer},
    services::ServeDir,
};

const EMBEDDED_INDEX_HTML: &str = include_str!("../../assets/web/index.html");
const EMBEDDED_MOD_FRAME_HTML: &str = include_str!("../../assets/web/mod-frame.html");

const EMBEDDED_RT_REACTIVE_JS: &str = include_str!("../../assets/web/runtime/reactive.js");
const EMBEDDED_RT_TAILWIND_JS: &str = include_str!("../../assets/web/runtime/tailwind.js");
const EMBEDDED_RT_NSH_RT_JS: &str = include_str!("../../assets/web/runtime/nsh-rt.js");
const EMBEDDED_RT_NSH_JS: &str = include_str!("../../assets/web/runtime/nsh.js");
const EMBEDDED_RT_NSH_BASE_JS: &str = include_str!("../../assets/web/runtime/nsh-base.js");

const RUNTIME_PLACEHOLDER: &str = "/*__NSH_RUNTIME_SOURCES__*/";

#[derive(Clone)]
struct WebState {
    ctx: AppContext,
    mods: Arc<WebModRegistry>,
    web_dir: Option<PathBuf>,
    required_token: Option<String>,
    copy_storages: Arc<Mutex<HashMap<String, Arc<Mutex<CopyStorage>>>>>,
}

#[derive(Debug, Deserialize)]
struct WsCallFrame {
    #[serde(rename = "callId")]
    call_id: String,
    method: String,
    #[serde(default)]
    data: Value,
    #[serde(default, rename = "modKey")]
    mod_key: Option<String>,
    #[serde(default, rename = "copyId")]
    copy_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UpdateLayoutRequest {
    raw: String,
}

fn is_authorized(
    required_token: Option<&str>,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> bool {
    let Some(expected) = required_token else {
        return true;
    };
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(tok) = auth.strip_prefix("Bearer ").map(str::trim) {
            if tok == expected {
                return true;
            }
        }
    }
    query.get("token").map(String::as_str) == Some(expected)
}

fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "ok": false, "error": "unauthorized: valid bearer token or ?token= required" })),
    )
        .into_response()
}

fn read_text_with_fallback(web_dir: Option<&Path>, rel: &str, embedded: &'static str) -> String {
    if let Some(dir) = web_dir {
        let p = dir.join(rel);
        if let Ok(content) = fs::read_to_string(&p) {
            return content;
        }
    }
    embedded.to_string()
}

fn render_mod_frame_html(web_dir: Option<&Path>) -> String {
    let template = read_text_with_fallback(web_dir, "mod-frame.html", EMBEDDED_MOD_FRAME_HTML);
    let runtime_sources = json!({
        "reactive.js": read_text_with_fallback(web_dir, "runtime/reactive.js", EMBEDDED_RT_REACTIVE_JS),
        "tailwind.js": read_text_with_fallback(web_dir, "runtime/tailwind.js", EMBEDDED_RT_TAILWIND_JS),
        "nsh-rt.js": read_text_with_fallback(web_dir, "runtime/nsh-rt.js", EMBEDDED_RT_NSH_RT_JS),
        "nsh.js": read_text_with_fallback(web_dir, "runtime/nsh.js", EMBEDDED_RT_NSH_JS),
        "nsh-base.js": read_text_with_fallback(web_dir, "runtime/nsh-base.js", EMBEDDED_RT_NSH_BASE_JS),
    });
    // 防止 JS 字符串中出现 `</script>` 提前闭合标签
    let serialized = runtime_sources.to_string().replace("</", "<\\/");
    template.replace(RUNTIME_PLACEHOLDER, &serialized)
}

pub fn router(
    ctx: AppContext,
    web_dir: Option<PathBuf>,
    required_token: Option<String>,
    is_loopback: bool,
) -> Router {
    let mods = WebModRegistry::new(
        ctx.user_mods_dir.clone(),
        ctx.user_frame_dir.clone(),
        ctx.cache_dir.clone(),
    );
    mods.start_watcher();

    let state = WebState {
        ctx,
        mods,
        web_dir: web_dir.clone(),
        required_token,
        copy_storages: Arc::new(Mutex::new(HashMap::new())),
    };
    let base = Router::new()
        .route("/api/health", get(api_health))
        .route("/api/state", get(api_state))
        .route("/api/command", post(api_command))
        .route("/api/layout", post(api_update_layout))
        .route("/api/mods", get(api_mods_list))
        .route("/api/mods/{*key}", get(api_mod_bundle))
        .route("/mod-frame.html", get(serve_mod_frame))
        .route("/ws", get(ws_handler));

    let app = match web_dir {
        Some(dir) => {
            base.fallback_service(ServeDir::new(dir).append_index_html_on_directories(true))
        }
        None => base
            .route("/", get(embedded_index))
            .route("/index.html", get(embedded_index)),
    };

    // 非 loopback 绑定禁止 permissive CORS；loopback 仅放行 localhost / 127.0.0.1 来源
    let cors = if is_loopback {
        CorsLayer::new()
            .allow_origin(AllowOrigin::predicate(|origin, _| {
                let s = origin.to_str().unwrap_or("");
                s.starts_with("http://127.0.0.1")
                    || s.starts_with("http://localhost")
                    || s.starts_with("http://[::1]")
            }))
            .allow_methods(tower_http::cors::Any)
            .allow_headers(tower_http::cors::Any)
    } else {
        CorsLayer::new()
    };

    app.layer(cors).with_state(state)
}

pub async fn serve(
    addr: SocketAddr,
    ctx: AppContext,
    web_dir: Option<PathBuf>,
    auth_token: Option<String>,
) -> Result<()> {
    let is_loopback = addr.ip().is_loopback();
    let required_token = match auth_token.filter(|t| !t.trim().is_empty()) {
        Some(tok) => Some(tok),
        None if !is_loopback => {
            let generated = format!("ewe_{}", ulid::Ulid::new());
            log::warn!(
                "[web-security] 监听非 loopback 地址 {addr} 且未配置 --web-token / EWE_WEB_TOKEN，已自动生成一次性访问令牌: {generated}"
            );
            Some(generated)
        }
        None => None,
    };

    let app = router(ctx, web_dir.clone(), required_token.clone(), is_loopback);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let token_hint = match &required_token {
        Some(tok) => format!("，浏览器访问链接: http://{addr}/?token={tok}"),
        None => "（仅本机免鉴权）".to_string(),
    };
    match &web_dir {
        Some(dir) => log::info!(
            "ewe web 服务已启动: http://{}（静态目录: {}）{}",
            addr,
            dir.display(),
            token_hint
        ),
        None => log::info!(
            "ewe web 服务已启动: http://{}（使用内嵌 assets/web 与实时 Mod 编译服务）{}",
            addr,
            token_hint
        ),
    }
    axum::serve(listener, app).await?;
    Ok(())
}

async fn embedded_index() -> Html<&'static str> {
    Html(EMBEDDED_INDEX_HTML)
}

async fn serve_mod_frame(State(state): State<WebState>) -> Html<String> {
    Html(render_mod_frame_html(state.web_dir.as_deref()))
}

async fn api_health() -> Json<Value> {
    Json(json!({ "ok": true, "service": "ewe-web" }))
}

async fn api_mods_list(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !is_authorized(state.required_token.as_deref(), &headers, &query) {
        return unauthorized_response();
    }
    let items = state.mods.list_summaries().await;
    Json(json!({ "ok": true, "mods": items })).into_response()
}

async fn api_mod_bundle(
    State(state): State<WebState>,
    AxumPath(key): AxumPath<String>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !is_authorized(state.required_token.as_deref(), &headers, &query) {
        return unauthorized_response();
    }
    match state.mods.get_or_compile(&key).await {
        Ok(bundle) => {
            let etag = format!("\"{}\"", bundle.fingerprint);
            if headers
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok())
                == Some(etag.as_str())
            {
                return StatusCode::NOT_MODIFIED.into_response();
            }
            let mut resp = Json(json!({
                "ok": true,
                "key": bundle.key,
                "modId": bundle.mod_id,
                "name": bundle.name,
                "version": bundle.version,
                "fingerprint": bundle.fingerprint,
                "allowedMethods": bundle.allowed_methods,
                "jsCode": bundle.js_code,
            }))
            .into_response();
            if let Ok(val) = HeaderValue::from_str(&etag) {
                resp.headers_mut().insert(header::ETAG, val);
            }
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-cache"),
            );
            resp
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_state(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !is_authorized(state.required_token.as_deref(), &headers, &query) {
        return unauthorized_response();
    }
    let guard = state.ctx.shell.lock().unwrap();
    let connection = state.ctx.connection.lock().unwrap().clone();
    let agent_profiles = state.ctx.agent_profiles.lock().unwrap().clone();
    let terminals = state.ctx.terminals.lock().unwrap().list();
    Json(json!({
        "state": guard.snapshot(),
        "theme": guard.resolve_theme(),
        "settings": guard.settings,
        "keys": guard.keys,
        "layout": guard.effective_layout(),
        "authored_layout": guard.active_layout(),
        "connection": connection,
        "agent_profiles": agent_profiles,
        "terminals": terminals,
        "methods": state.ctx.registry.method_names(),
    }))
    .into_response()
}

async fn api_command(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    Json(cmd): Json<CommandInvocation>,
) -> Response {
    if !is_authorized(state.required_token.as_deref(), &headers, &query) {
        return unauthorized_response();
    }
    match state
        .ctx
        .registry
        .call(host_methods::COMMAND_RUN, json!(cmd))
        .await
    {
        Ok(val) => (StatusCode::OK, Json(json!({ "ok": true, "data": val }))).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_update_layout(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    Json(body): Json<UpdateLayoutRequest>,
) -> Response {
    if !is_authorized(state.required_token.as_deref(), &headers, &query) {
        return unauthorized_response();
    }
    let res = state.ctx.shell.lock().unwrap().apply_layout_json(&body.raw);
    state.ctx.notify_state_changed();
    match res {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !is_authorized(state.required_token.as_deref(), &headers, &query) {
        return unauthorized_response();
    }
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(mut socket: WebSocket, state: WebState) {
    let mut state_rx = state.ctx.state_tx.subscribe();
    let mut mod_rx = state.mods.subscribe_reload();

    if send_full_state(&mut socket, &state.ctx).await.is_err() {
        return;
    }

    loop {
        tokio::select! {
            changed = state_rx.recv() => {
                match changed {
                    Ok(()) => {
                        if send_full_state(&mut socket, &state.ctx).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if send_full_state(&mut socket, &state.ctx).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            reloaded = mod_rx.recv() => {
                match reloaded {
                    Ok(ev) => {
                        let frame = json!({
                            "type": "nsh:host:event",
                            "name": host_events::MOD_RELOADED,
                            "payload": ev,
                        });
                        if socket.send(Message::Text(frame.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(req) = serde_json::from_str::<WsCallFrame>(&text) {
                            let reply = dispatch_ws_call(&state, &req).await;
                            if socket.send(Message::Text(reply.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
}

async fn send_full_state(socket: &mut WebSocket, ctx: &AppContext) -> Result<(), axum::Error> {
    let (snap, theme, settings, keys, effective_layout, authored_layout) = {
        let guard = ctx.shell.lock().unwrap();
        (
            guard.snapshot(),
            guard.resolve_theme(),
            guard.settings.clone(),
            guard.keys.clone(),
            guard.effective_layout(),
            guard.active_layout().clone(),
        )
    };
    let agent_state = ctx.agents.lock().unwrap().active_state_json();
    let projects = json!(ctx.projects.lock().unwrap().list());
    let bots = json!(ctx.bots.lock().unwrap().list());
    let terminals = json!(ctx.terminals.lock().unwrap().list());
    let connection = json!(ctx.connection.lock().unwrap().clone());
    let agent_profiles = ctx.agent_profiles.lock().unwrap().clone();
    let events = [
        (
            host_events::LAYOUT_CHANGED,
            json!({ "effective": effective_layout, "authored": authored_layout }),
        ),
        (host_events::THEME_CHANGED, json!(theme)),
        (host_events::SETTINGS_CHANGED, json!(settings)),
        (host_events::KEYS_CHANGED, json!(keys)),
        (host_events::STATE_CHANGED, json!(snap)),
        (host_events::AGENT_CHANGED, agent_state),
        (host_events::PROJECTS_CHANGED, projects),
        (host_events::BOTS_CHANGED, bots),
        (host_events::TERMINALS_CHANGED, terminals),
        (host_events::CONNECTION_CHANGED, connection),
        (host_events::AGENT_PROFILES_CHANGED, agent_profiles),
    ];
    for (name, payload) in events {
        let frame = json!({
            "type": "nsh:host:event",
            "name": name,
            "payload": payload,
        });
        socket.send(Message::Text(frame.to_string().into())).await?;
    }
    Ok(())
}

fn get_or_open_copy_storage(
    state: &WebState,
    mod_key: &str,
    copy_key: &str,
) -> Result<Arc<Mutex<CopyStorage>>> {
    let cache_key = format!("{mod_key}::{copy_key}");
    let mut map = state.copy_storages.lock().unwrap();
    if let Some(existing) = map.get(&cache_key) {
        return Ok(Arc::clone(existing));
    }
    let storage = CopyStorage::open(
        &state.ctx.data_dir,
        mod_key,
        &json!({ "copyId": copy_key }),
    )?;
    let arc = Arc::new(Mutex::new(storage));
    map.insert(cache_key, Arc::clone(&arc));
    Ok(arc)
}

async fn dispatch_ws_call(state: &WebState, req: &WsCallFrame) -> Value {
    // 1. 服务端能力白名单二次校验（来自 Mod 自身的 mod.json capabilities）
    if let Some(mod_key) = req.mod_key.as_deref().filter(|s| !s.is_empty()) {
        match state.mods.allowed_methods_for(mod_key).await {
            Ok(allowed) => {
                if !is_host_method_allowed(&req.method, &allowed) {
                    return json!({
                        "type": "nsh:host:reply",
                        "callId": req.call_id,
                        "ok": false,
                        "error": format!("ERR_ACCESS_DENIED: `{}` is not allowed for mod `{}`", req.method, mod_key),
                    });
                }
            }
            Err(err) => {
                return json!({
                    "type": "nsh:host:reply",
                    "callId": req.call_id,
                    "ok": false,
                    "error": err.to_string(),
                });
            }
        }
    }

    // 2. 副本级运行时能力（v1.snapshot.read / v1.storage.*），与 Desktop bridge 齐平
    let copy_key = req
        .copy_id
        .as_deref()
        .or(req.mod_key.as_deref())
        .unwrap_or("web-shell");

    if req.method == host_methods::SNAPSHOT_READ {
        let topic = req.data["topic"].as_str().unwrap_or("");
        if topic.is_empty() {
            return json!({
                "type": "nsh:host:reply",
                "callId": req.call_id,
                "ok": false,
                "error": "missing topic",
            });
        }
        let val = state
            .ctx
            .snapshots
            .lock()
            .unwrap()
            .read(CopyId(fnv1a64(copy_key.as_bytes())), topic);
        return json!({
            "type": "nsh:host:reply",
            "callId": req.call_id,
            "ok": true,
            "data": val,
        });
    }

    if matches!(
        req.method.as_str(),
        host_methods::STORAGE_GET | host_methods::STORAGE_SET | host_methods::STORAGE_REMOVE
    ) {
        let mod_name = req.mod_key.as_deref().unwrap_or("web-shell");
        let res = (|| -> Result<Value> {
            let storage = get_or_open_copy_storage(state, mod_name, copy_key)?;
            let mut guard = storage.lock().unwrap();
            let key = req.data["key"].as_str().unwrap_or("");
            if key.is_empty() {
                anyhow::bail!("missing key");
            }
            match req.method.as_str() {
                host_methods::STORAGE_GET => Ok(guard.get(key).unwrap_or(Value::Null)),
                host_methods::STORAGE_SET => {
                    guard.set(key, req.data["value"].clone())?;
                    Ok(json!({ "ok": true }))
                }
                host_methods::STORAGE_REMOVE => {
                    guard.remove(key)?;
                    Ok(json!({ "ok": true }))
                }
                _ => unreachable!(),
            }
        })();
        return match res {
            Ok(data) => json!({
                "type": "nsh:host:reply",
                "callId": req.call_id,
                "ok": true,
                "data": data,
            }),
            Err(err) => json!({
                "type": "nsh:host:reply",
                "callId": req.call_id,
                "ok": false,
                "error": err.to_string(),
            }),
        };
    }

    // 3. 共享 HostRegistry RPC 透传
    match state.ctx.registry.call(&req.method, req.data.clone()).await {
        Ok(data) => json!({
            "type": "nsh:host:reply",
            "callId": req.call_id,
            "ok": true,
            "data": data,
        }),
        Err(error) => json!({
            "type": "nsh:host:reply",
            "callId": req.call_id,
            "ok": false,
            "error": error.to_string(),
        }),
    }
}
