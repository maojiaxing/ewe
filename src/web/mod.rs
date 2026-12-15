//! Rust 内置 Web 宿主服务（axum + WebSocket）：
//! - 薄协议适配层：所有 `v1.*` RPC 直接委派给 `ewe-core::HostRegistry`，与 Desktop 共享同一套实现；
//! - 共享同一份 `ShellEngine` 与领域状态，消除前端与 Rust 内核的双份逻辑分裂；
//! - 默认从编译期内嵌的 `assets/web/` 提供页面，传 `--web-dir <dir>` 时可切换为磁盘目录热调试；
//! - 安全加固：绑定非 loopback 地址时强制要求 Bearer / `?token=` 鉴权并收紧 CORS，防止跨站未认证调用本机 Worker。

use crate::bootstrap::AppContext;
use anyhow::Result;
use axum::{
    Json, Router,
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use ewe_core::host::{CommandInvocation, host_events, host_methods};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use tower_http::{
    cors::{AllowOrigin, CorsLayer},
    services::ServeDir,
};

const EMBEDDED_INDEX_HTML: &str = include_str!("../../assets/web/index.html");
const EMBEDDED_MOD_FRAME_HTML: &str = include_str!("../../assets/web/mod-frame.html");

#[derive(Clone)]
struct WebState {
    ctx: AppContext,
    required_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WsCallFrame {
    #[serde(rename = "callId")]
    call_id: String,
    method: String,
    #[serde(default)]
    data: Value,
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

pub fn router(
    ctx: AppContext,
    web_dir: Option<PathBuf>,
    required_token: Option<String>,
    is_loopback: bool,
) -> Router {
    let state = WebState {
        ctx,
        required_token,
    };
    let base = Router::new()
        .route("/api/health", get(api_health))
        .route("/api/state", get(api_state))
        .route("/api/command", post(api_command))
        .route("/api/layout", post(api_update_layout))
        .route("/ws", get(ws_handler));

    let app = match web_dir {
        Some(dir) => {
            base.fallback_service(ServeDir::new(dir).append_index_html_on_directories(true))
        }
        None => base
            .route("/", get(embedded_index))
            .route("/index.html", get(embedded_index))
            .route("/mod-frame.html", get(embedded_mod_frame)),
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
            "ewe web 服务已启动: http://{}（使用内嵌 assets/web 资源）{}",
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

async fn embedded_mod_frame() -> Html<&'static str> {
    Html(EMBEDDED_MOD_FRAME_HTML)
}

async fn api_health() -> Json<Value> {
    Json(json!({ "ok": true, "service": "ewe-web" }))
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
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(req) = serde_json::from_str::<WsCallFrame>(&text) {
                            let reply = dispatch_ws_call(&state.ctx, &req).await;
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

async fn dispatch_ws_call(ctx: &AppContext, req: &WsCallFrame) -> Value {
    match ctx.registry.call(&req.method, req.data.clone()).await {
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
