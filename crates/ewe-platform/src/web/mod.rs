//! Rust 内置 Web 宿主服务（axum + WebSocket 单一 VM 单渲染树）：
//! - 薄顶层 `index.html`（同源，持有 WS、`shell_nonce`、`#trusted-approval-bar` 与隔离预览停靠区）；
//! - 唯一全屏 `<iframe sandbox="allow-scripts" src="/app-frame.html">` 运行单 WASM `app` 与 Blob 扩展；
//! - 复用 `ewe-core::HostRegistry`、`ewe-shell` 跨端单树构建器与官方 `nsh-platform-web` 静态资产；
//! - 安全加固：非 loopback 地址强制自动鉴权、收紧 CORS，Loopback DevTools 强制校验 `shell_nonce` 与同源请求头。

pub mod runtime_builder;
pub mod host;

use crate::context::PlatformContext;
use anyhow::Result;
use axum::{
    Json,
    body::Body,
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use ewe_core::host::{CommandInvocation, host_methods};
use ewe_devtools::preview::PreviewHub;
use ewe_devtools::preview_http::{self, PreviewHttpResponse};
use ewe_devtools::preview_worker::nsh_runtime_search_dirs;
use ewe_shell::{
    devtools::Observations,
    gateway::{DevToolsPanelProvider, ModSessionGateway},
};
use flate2::read::GzDecoder;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const EMBEDDED_INDEX_HTML: &str = include_str!("../../../../assets/web/index.html");

#[cfg(feature = "embed-web-wasm")]
const EMBEDDED_NSH_WASM_GZ: &[u8] = include_bytes!("../../../../assets/web/nsh/nsh.wasm.gz");
#[cfg(feature = "embed-web-wasm")]
const EMBEDDED_NSH_JS: &str = include_str!("../../../../assets/web/nsh/nsh.js");
#[cfg(feature = "embed-web-wasm")]
const EMBEDDED_NSH_BROWSER_RUNTIME_JS: &str =
    include_str!("../../../../assets/web/nsh/browser/runtime.js");
#[cfg(feature = "embed-web-wasm")]
const EMBEDDED_NSH_BROWSER_REWRITE_JS: &str =
    include_str!("../../../../assets/web/nsh/browser/rewrite.js");
#[cfg(feature = "embed-web-wasm")]
const EMBEDDED_NSH_BROWSER_BOOTSTRAP_JS: &str =
    include_str!("../../../../assets/web/nsh/browser/bootstrap.js");
#[cfg(feature = "embed-web-wasm")]
const EMBEDDED_NSH_BROWSER_PAGE_JS: &str =
    include_str!("../../../../assets/web/nsh/browser/page.js");
#[cfg(feature = "embed-web-wasm")]
const EMBEDDED_NSH_BROWSER_REALM_JS: &str =
    include_str!("../../../../assets/web/nsh/browser/realm.js");
#[cfg(feature = "embed-web-wasm")]
const EMBEDDED_NSH_BROWSER_LOADER_JS: &str =
    include_str!("../../../../assets/web/nsh/browser/loader.js");
#[cfg(feature = "embed-web-wasm")]
const EMBEDDED_NSH_BROWSER_WEB_BRIDGE_JS: &str =
    include_str!("../../../../assets/web/nsh/browser/web-bridge.js");

/// WebSocket 单条消息与单帧上限（32 MiB）：
/// 与 `ewe_core::agent::MAX_TOTAL_ATTACHMENT_BYTES`（20 MiB，Base64 膨胀约 4/3 ≈ 26.7 MiB）
/// 及 JSON/文本开销对齐，防止发送正常高清截图或组合附件时触发断连。
const WS_MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
const _: () = assert!(
    WS_MAX_MESSAGE_BYTES
        >= (ewe_core::agent::MAX_TOTAL_ATTACHMENT_BYTES as usize).div_ceil(3) * 4
            + 4 * 1024 * 1024,
    "WS_MAX_MESSAGE_BYTES 必须覆盖 MAX_TOTAL_ATTACHMENT_BYTES 的 Base64 编码体积与 JSON 余量"
);

pub(crate) struct WebRuntimeProbe;

impl ewe_devtools::WebRuntimeHook for WebRuntimeProbe {
    fn runtime_search_dirs(&self, cache_dir: &Path, public_dir: Option<&Path>) -> Vec<PathBuf> {
        nsh_runtime_search_dirs(cache_dir, public_dir)
    }

    fn browser_js_files(&self) -> &'static [&'static str] {
        runtime_builder::OFFICIAL_BROWSER_JS_FILES
    }

    fn is_ready(&self, cache_dir: &Path, public_dir: Option<&Path>) -> bool {
        is_web_runtime_ready(cache_dir, public_dir)
    }
}

#[derive(Clone)]
pub(crate) struct WebState {
    pub(crate) ctx: PlatformContext,
    #[allow(dead_code)]
    pub(crate) gateway: Arc<ModSessionGateway>,
    pub(crate) web_dir: Option<PathBuf>,
    pub(crate) bound_addr: Option<SocketAddr>,
    pub(crate) required_token: Option<String>,
    pub(crate) runtime_ready_tx: tokio::sync::broadcast::Sender<()>,
    pub(crate) dev: Option<DevWebState>,
}

#[derive(Clone)]
pub(crate) struct DevWebState {
    pub(crate) addr: SocketAddr,
    pub(crate) obs: Arc<Mutex<Observations>>,
    pub(crate) previews: Arc<PreviewHub>,
    pub(crate) shared: Arc<ewe_devtools::SharedDevTools>,
    /// 仅注入顶层受信任外壳 HTML 的随机一次性会话令牌，供 `/__dev/shell/*` 鉴权（绝不暴露给 iframe 或扩展）。
    pub(crate) shell_nonce: String,
}

#[derive(Debug, Deserialize)]
struct UpdateLayoutRequest {
    raw: String,
}

pub(crate) fn build_web_gateway(
    ctx: &PlatformContext,
    dev: Option<&DevWebState>,
) -> Arc<ModSessionGateway> {
    let provider: DevToolsPanelProvider = {
        let shared = dev.map(|d| d.shared.clone());
        Arc::new(move || match &shared {
            Some(s) => s.panel_snapshot(),
            None => json!({ "enabled": false }),
        })
    };
    Arc::new(ModSessionGateway::new(ctx.gateway_context(), Some(provider)))
}

pub(crate) fn generate_shell_nonce() -> String {
    let mut bytes = [0u8; 32];
    if getrandom::fill(&mut bytes).is_ok() {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    } else {
        format!("{}{}", ulid::Ulid::new(), ulid::Ulid::new())
    }
}

/// 生成强随机鉴权令牌（256-bit CSPRNG，不写入磁盘）。
#[doc(hidden)]
pub fn generate_internal_web_token() -> Result<String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("生成随机鉴权令牌失败: {e}"))?;
    let mut tok = String::with_capacity("ewe_".len() + 64);
    tok.push_str("ewe_");
    for b in raw {
        tok.push_str(&format!("{b:02x}"));
    }
    Ok(tok)
}

pub async fn serve_with_devtools_and_ready(
    addr: SocketAddr,
    ctx: PlatformContext,
    web_dir: Option<PathBuf>,
    auth_token: Option<String>,
    devtools: bool,
    on_ready: Option<Box<dyn FnOnce(SocketAddr) + Send>>,
) -> Result<()> {
    host::serve(addr, ctx, web_dir, auth_token, devtools, on_ready).await
}

/// 在桌面+Web 同进程模式下预先绑定单树 Web 服务并挂载到同一个 `SharedDevTools`。
#[cfg(feature = "desktop")]
#[doc(hidden)]
pub async fn bind_with_shared_devtools(
    addr: SocketAddr,
    ctx: PlatformContext,
    web_dir: Option<PathBuf>,
    auth_token: Option<String>,
    shared_devtools: Option<Arc<ewe_devtools::SharedDevTools>>,
    _internal_preview_only: bool,
) -> Result<(
    tokio::net::TcpListener,
    SocketAddr,
    axum::Router,
    Arc<dyn std::any::Any + Send + Sync>,
)> {
    host::bind_with_shared_devtools(addr, ctx, web_dir, auth_token, shared_devtools).await
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn verify_shell_trust_headers(headers: &HeaderMap, dev: &DevWebState) -> bool {
    if !is_dev_loopback_host(headers, &dev.addr) {
        return false;
    }
    let Some(nonce) = headers
        .get("x-ewe-shell-nonce")
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    if !ct_eq(nonce, &dev.shell_nonce) {
        return false;
    }
    if let Some(sfs) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if sfs != "same-origin" {
            return false;
        }
    }
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let port = dev.addr.port();
        let ok = origin == format!("http://127.0.0.1:{port}")
            || origin == format!("http://localhost:{port}")
            || origin == format!("http://[::1]:{port}");
        if !ok {
            return false;
        }
    }
    true
}

pub(crate) fn is_authorized(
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
            if ct_eq(tok, expected) {
                return true;
            }
        }
    }
    query
        .get("token")
        .map(String::as_str)
        .is_some_and(|tok| ct_eq(tok, expected))
}

pub(crate) fn is_request_host_allowed(state: &WebState, headers: &HeaderMap) -> bool {
    match state.bound_addr {
        Some(addr) if addr.ip().is_loopback() => is_dev_loopback_host(headers, &addr),
        _ => true,
    }
}

pub(crate) fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(
            json!({ "ok": false, "error": "unauthorized: valid bearer token or ?token= required" }),
        ),
    )
        .into_response()
}

pub(crate) fn authorize_ws(
    state: &WebState,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Result<(), Response> {
    if !is_request_host_allowed(state, headers) {
        return Err(StatusCode::FORBIDDEN.into_response());
    }
    if !is_authorized(state.required_token.as_deref(), headers, query) {
        return Err(unauthorized_response());
    }
    // 无条件校验 Origin 与 Host 同源，防止跨站 WebSocket 劫持 (CSWSH) 和沙箱 iframe (Origin: null) 越权直连。
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let origin_ok = if state.dev.is_some() {
        origin == Some(format!("http://{host}").as_str())
    } else {
        origin == Some(format!("http://{host}").as_str())
            || origin == Some(format!("https://{host}").as_str())
    };
    if host.is_empty() || !origin_ok {
        return Err(StatusCode::FORBIDDEN.into_response());
    }
    Ok(())
}

pub(crate) fn read_text_with_fallback(
    web_dir: Option<&Path>,
    rel: &str,
    embedded: &'static str,
) -> String {
    if let Some(dir) = web_dir {
        let p = dir.join(rel);
        if let Ok(content) = fs::read_to_string(&p) {
            return content;
        }
    }
    embedded.to_string()
}

fn public_js_response(content: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/javascript; charset=utf-8")
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        // 公开静态引擎脚本（不含任何用户数据或凭证），允许 sandbox="allow-scripts" (Origin: null) 加载
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Body::from(content))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(crate) fn shell_html(html: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_FRAME_OPTIONS, "SAMEORIGIN")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; connect-src 'self' ws: wss:; img-src 'self' data: blob:; frame-src 'self'; frame-ancestors 'self'; base-uri 'none'; form-action 'none'",
        )
        .body(Body::from(html))
        .unwrap_or_else(|_| Html(EMBEDDED_INDEX_HTML).into_response())
}

fn sanitize_host_for_csp(headers: &HeaderMap) -> Option<String> {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)?;
    if host.is_empty()
        || host.len() > 253
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    {
        return None;
    }
    Some(host.to_string())
}

pub(crate) fn sandbox_html(headers: &HeaderMap, html: String) -> Response {
    // sandbox="allow-scripts" 的 iframe 为 opaque origin (null)，需显式放行宿主 `/nsh/` 静态运行时并阻断 `/api/*`、`/ws` 与外网。
    let nsh_sources = match sanitize_host_for_csp(headers) {
        Some(host) => format!("http://{host}/nsh/ https://{host}/nsh/"),
        None => "'self'".to_string(),
    };
    let csp = format!(
        "default-src 'none'; script-src {nsh_sources} 'unsafe-inline' blob: 'wasm-unsafe-eval'; style-src 'unsafe-inline'; connect-src {nsh_sources} blob:; img-src data: blob:; font-src data: {nsh_sources}; base-uri 'none'; form-action 'none'; frame-ancestors 'self'"
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::X_FRAME_OPTIONS, "SAMEORIGIN")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::CONTENT_SECURITY_POLICY, csp)
        .body(Body::from(html))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(crate) fn is_dev_loopback_host(headers: &HeaderMap, addr: &SocketAddr) -> bool {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    host == Some(addr.to_string().as_str())
        || preview_http::is_dev_loopback_host(host, addr.port())
}

/// 检查官方 `nsh-platform-web` Web 运行时是否已就绪（仍在后台构建或缺失资产时返回 `false`）。
pub(crate) fn is_web_runtime_ready(cache_dir: &Path, web_dir: Option<&Path>) -> bool {
    if runtime_builder::is_runtime_building() {
        return false;
    }
    #[cfg(feature = "embed-web-wasm")]
    {
        let _ = (cache_dir, web_dir);
        true
    }
    #[cfg(not(feature = "embed-web-wasm"))]
    {
        ewe_devtools::preview_worker::is_disk_web_runtime_ready(cache_dir, web_dir)
    }
}

fn preview_response_into_axum(resp: PreviewHttpResponse) -> Response {
    let mut builder = Response::builder().status(
        StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
    );
    for (k, v) in resp.headers {
        builder = builder.header(k, v);
    }
    builder
        .body(Body::from(resp.body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_dev_shell_approvals(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some(dev) = &state.dev else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !verify_shell_trust_headers(&headers, dev) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut payload = dev.shared.pending_approvals_for_host_shell();
    let untrusted = state.ctx.trust.lock().unwrap().pending_untrusted();
    let (active_conv_id, active_dev_grants) = {
        let agents = state.ctx.agents.lock().unwrap();
        let active_id = agents.active_conversation_id().to_string();
        let grants: Vec<Value> = agents
            .all_dev_session_contexts()
            .into_iter()
            .map(|(sid, ctx)| {
                json!({
                    "sessionId": sid,
                    "viewId": ctx.view_id,
                    "blockId": ctx.block_id,
                    "scope": ctx.scope,
                })
            })
            .collect();
        (active_id, grants)
    };
    let active_dev_grant = active_dev_grants
        .iter()
        .find(|g| g["sessionId"].as_str() == Some(active_conv_id.as_str()))
        .or_else(|| active_dev_grants.first())
        .cloned();
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("untrustedProjects".into(), json!(untrusted));
        obj.insert("activeConversationId".into(), json!(active_conv_id));
        obj.insert("activeAgentGrant".into(), json!(active_dev_grant));
        obj.insert("activeAgentGrants".into(), json!(active_dev_grants));
    }
    (StatusCode::OK, Json(payload)).into_response()
}

async fn serve_dev_shell_decide(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(dev) = &state.dev else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !verify_shell_trust_headers(&headers, dev) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let kind = body["kind"].as_str().unwrap_or_default();
    let code = body["code"].as_str().unwrap_or_default();
    let allow = body["allow"].as_bool().unwrap_or(false);
    match kind {
        "pair" => {
            let ok = dev.shared.decide_pair_from_host(code, allow);
            (StatusCode::OK, Json(json!({ "ok": ok }))).into_response()
        }
        "activate" => {
            if allow {
                match dev.shared.confirm_activation_from_host(code).await {
                    Ok(res) => {
                        (StatusCode::OK, Json(json!({ "ok": true, "result": res }))).into_response()
                    }
                    Err(err) => (
                        StatusCode::CONFLICT,
                        Json(json!({ "ok": false, "error": err })),
                    )
                        .into_response(),
                }
            } else {
                let ok = dev.shared.reject_activation_from_host(code);
                (StatusCode::OK, Json(json!({ "ok": ok }))).into_response()
            }
        }
        "rollback" => match dev.shared.rollback_last_from_host() {
            Ok(res) => (StatusCode::OK, Json(json!({ "ok": true, "result": res }))).into_response(),
            Err(err) => (
                StatusCode::CONFLICT,
                Json(json!({ "ok": false, "error": err })),
            )
                .into_response(),
        },
        "revoke_all" => {
            dev.shared.revoke_all_from_host();
            (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
        }
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "invalid_kind" })),
        )
            .into_response(),
    }
}

async fn serve_dev_shell_agent_grant(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(dev) = &state.dev else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !verify_shell_trust_headers(&headers, dev) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let action = body["action"].as_str().unwrap_or_default();
    let session_id = body["sessionId"].as_str().unwrap_or_default();
    match action {
        "grant" => {
            let view_id = body["viewId"].as_str().unwrap_or_default();
            let block_id = body["blockId"].as_str().unwrap_or("toolbox");
            let scope = body["scope"]
                .as_str()
                .unwrap_or("inspect,draft,preview,capture");
            match dev
                .shared
                .grant_agent_session_from_host(session_id, view_id, block_id, scope)
            {
                Ok(handle) => (
                    StatusCode::OK,
                    Json(json!({
                        "ok": true,
                        "grantId": handle.grant_id,
                        "sessionId": handle.session_id,
                        "viewId": handle.view_id,
                        "blockId": handle.block_id,
                        "scope": handle.scope,
                        "expiresInSecs": handle.expires_in_secs,
                    })),
                )
                    .into_response(),
                Err(err) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err.to_string() })),
                )
                    .into_response(),
            }
        }
        "revoke" => {
            let ok = dev.shared.revoke_agent_session_from_host(session_id);
            (StatusCode::OK, Json(json!({ "ok": ok }))).into_response()
        }
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "invalid_action" })),
        )
            .into_response(),
    }
}

async fn serve_dev_preview_html(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(dev) = &state.dev else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !is_dev_loopback_host(&headers, &dev.addr) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let ready = is_web_runtime_ready(&state.ctx.cache_dir, state.web_dir.as_deref());
    let resp = preview_http::handle_preview_html(
        dev.previews.standalone_tickets(),
        ready,
        query.get("ticket").map(String::as_str),
        state.web_dir.as_deref(),
    );
    preview_response_into_axum(resp)
}

async fn serve_dev_preview_bundle(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(dev) = &state.dev else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !is_dev_loopback_host(&headers, &dev.addr) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let resp = preview_http::handle_preview_bundle(
        dev.previews.standalone_tickets(),
        query.get("ticket").map(String::as_str),
    );
    preview_response_into_axum(resp)
}

async fn serve_dev_preview_harness(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(dev) = &state.dev else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !is_dev_loopback_host(&headers, &dev.addr) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let resp = preview_http::handle_preview_harness(
        dev.previews.standalone_tickets(),
        query.get("ticket").map(String::as_str),
    );
    preview_response_into_axum(resp)
}

async fn serve_dev_preview_state(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    body: Body,
) -> Response {
    let Some(dev) = &state.dev else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !is_dev_loopback_host(&headers, &dev.addr) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(bytes) = axum::body::to_bytes(body, preview_http::MAX_PREVIEW_STATE_BODY_BYTES).await
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let (resp, _) = preview_http::handle_preview_state(
        dev.previews.standalone_tickets(),
        query.get("ticket").map(String::as_str),
        &bytes,
    );
    preview_response_into_axum(resp)
}

async fn serve_dev_preview_cmd(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(dev) = &state.dev else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !is_dev_loopback_host(&headers, &dev.addr) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let resp = preview_http::handle_preview_cmd(
        dev.previews.standalone_tickets(),
        query.get("ticket").map(String::as_str),
    )
    .await;
    preview_response_into_axum(resp)
}

fn web_runtime_missing_response() -> Response {
    if runtime_builder::is_runtime_building() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
                (header::RETRY_AFTER, "3"),
            ],
            "ewe web runtime (nsh.wasm) is building automatically in the background; retrying shortly...",
        )
            .into_response();
    }
    let detail = runtime_builder::last_build_error()
        .map(|e| format!("nsh-platform-web runtime auto-build failed: {e}"))
        .unwrap_or_else(|| {
            "nsh-platform-web runtime (nsh.wasm.gz / nsh.js) is unavailable.".to_string()
        });
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        ],
        detail,
    )
        .into_response()
}

async fn serve_nsh_wasm(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let accepts_gzip = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("gzip"));

    for base in nsh_runtime_search_dirs(&state.ctx.cache_dir, state.web_dir.as_deref()) {
        let raw_path = base.join("nsh.wasm");
        if let Ok(bytes) = fs::read(&raw_path) {
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/wasm")
                .header(header::CACHE_CONTROL, "public, max-age=86400")
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        let gz_path = base.join("nsh.wasm.gz");
        if let Ok(gz_bytes) = fs::read(&gz_path) {
            return serve_gzipped_wasm(gz_bytes, accepts_gzip);
        }
    }

    #[cfg(feature = "embed-web-wasm")]
    {
        serve_gzipped_wasm(EMBEDDED_NSH_WASM_GZ.to_vec(), accepts_gzip)
    }
    #[cfg(not(feature = "embed-web-wasm"))]
    {
        web_runtime_missing_response()
    }
}

fn serve_gzipped_wasm(gz_bytes: Vec<u8>, accepts_gzip: bool) -> Response {
    if accepts_gzip {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/wasm")
            .header(header::CONTENT_ENCODING, "gzip")
            .header(header::VARY, "Accept-Encoding")
            .header(header::CACHE_CONTROL, "public, max-age=86400")
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .body(Body::from(gz_bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let mut decoder = GzDecoder::new(gz_bytes.as_slice());
    let mut raw = Vec::new();
    if decoder.read_to_end(&mut raw).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/wasm")
        .header(header::VARY, "Accept-Encoding")
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Body::from(raw))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn read_nsh_asset_with_fallback(
    state: &WebState,
    rel_under_nsh: &str,
    embedded: Option<&'static str>,
) -> Option<String> {
    for base in nsh_runtime_search_dirs(&state.ctx.cache_dir, state.web_dir.as_deref()) {
        if let Ok(content) = fs::read_to_string(base.join(rel_under_nsh)) {
            return Some(content);
        }
    }
    embedded.map(str::to_string)
}

async fn serve_nsh_js(State(state): State<WebState>) -> Response {
    #[cfg(feature = "embed-web-wasm")]
    let embedded = Some(EMBEDDED_NSH_JS);
    #[cfg(not(feature = "embed-web-wasm"))]
    let embedded = None;

    match read_nsh_asset_with_fallback(&state, "nsh.js", embedded) {
        Some(content) => public_js_response(content),
        None => web_runtime_missing_response(),
    }
}

async fn serve_nsh_browser_js(
    State(state): State<WebState>,
    AxumPath(file): AxumPath<String>,
) -> Response {
    if !runtime_builder::OFFICIAL_BROWSER_JS_FILES.contains(&file.as_str()) {
        return StatusCode::NOT_FOUND.into_response();
    }

    #[cfg(feature = "embed-web-wasm")]
    let embedded = match file.as_str() {
        "runtime.js" => Some(EMBEDDED_NSH_BROWSER_RUNTIME_JS),
        "rewrite.js" => Some(EMBEDDED_NSH_BROWSER_REWRITE_JS),
        "bootstrap.js" => Some(EMBEDDED_NSH_BROWSER_BOOTSTRAP_JS),
        "page.js" => Some(EMBEDDED_NSH_BROWSER_PAGE_JS),
        "realm.js" => Some(EMBEDDED_NSH_BROWSER_REALM_JS),
        "loader.js" => Some(EMBEDDED_NSH_BROWSER_LOADER_JS),
        "web-bridge.js" => Some(EMBEDDED_NSH_BROWSER_WEB_BRIDGE_JS),
        _ => None,
    };
    #[cfg(not(feature = "embed-web-wasm"))]
    let embedded = None;

    let rel = format!("browser/{file}");
    match read_nsh_asset_with_fallback(&state, &rel, embedded) {
        Some(content) => public_js_response(content),
        None => web_runtime_missing_response(),
    }
}

async fn api_health() -> Json<Value> {
    Json(json!({ "ok": true, "service": "ewe-web" }))
}

async fn api_state(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !is_request_host_allowed(&state, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !is_authorized(state.required_token.as_deref(), &headers, &query) {
        return unauthorized_response();
    }
    let (snap, theme, settings, keys, layout, authored_layout) = {
        let guard = state.ctx.shell.lock().unwrap();
        (
            guard.snapshot(),
            guard.resolve_theme(),
            guard.settings.clone(),
            guard.keys.clone(),
            guard.effective_layout(),
            guard.active_layout().clone(),
        )
    };
    let connection = state.ctx.connection.lock().unwrap().clone();
    let agent_profiles = state.ctx.agent_profiles.lock().unwrap().clone();
    let terminals = state.ctx.terminals.lock().unwrap().list();
    Json(json!({
        "state": snap,
        "theme": theme,
        "settings": settings,
        "keys": keys,
        "layout": layout,
        "authored_layout": authored_layout,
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
    if !is_request_host_allowed(&state, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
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
    if !is_request_host_allowed(&state, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use ewe_shell::mods::{
        builder::extension::{ExtensionBuilder, Target},
        extensions::{ExtensionSnapshot, ExtensionSource},
    };

    #[tokio::test]
    async fn compiles_all_shipped_mods_and_frames_for_web() {
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("defaults");

        let mut builder = ExtensionBuilder::default();
        let app = builder
            .app(&defaults_dir.join("app"), Target::Web)
            .await
            .expect("defaults/app web bundle should compile");
        assert!(!app.code.is_empty());

        let mut count = 0usize;
        for (sub, source) in [
            ("extensions", ExtensionSource::Builtin),
            ("frame", ExtensionSource::Frame),
        ] {
            for entry in fs::read_dir(defaults_dir.join(sub)).unwrap() {
                let path = entry.unwrap().path();
                if !path.join("extension.json").is_file() {
                    continue;
                }
                let name = path.file_name().unwrap().to_str().unwrap();
                let snap = ExtensionSnapshot::read(&path, source)
                    .unwrap_or_else(|e| panic!("failed to read {sub}/{name}: {e}"));
                let grant = snap.approval();
                let auth = snap.authorize(&[grant]).unwrap();
                let built = ExtensionBuilder::default()
                    .extension(&auth, Target::Web)
                    .await
                    .unwrap_or_else(|e| panic!("failed to compile {sub}/{name} for web: {e}"));
                assert!(!built.code.is_empty(), "{sub}/{name} produced empty JS");
                count += 1;
            }
        }
        assert_eq!(count, 16, "expected 10 extensions + 6 frames under defaults/");
    }

    #[test]
    fn shell_and_sandbox_html_enforce_strict_csp_and_isolation() {
        use axum::http::HeaderValue;
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8080"));
        let shell = shell_html("<html></html>".into());
        assert_eq!(shell.status(), StatusCode::OK);
        let shell_csp = shell
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(shell_csp.contains("frame-src 'self'"));

        let sandbox = sandbox_html(&headers, "<html></html>".into());
        assert_eq!(sandbox.status(), StatusCode::OK);
        let sandbox_csp = sandbox
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(sandbox_csp.contains("http://127.0.0.1:8080/nsh/"));
        assert!(sandbox_csp.contains("blob:"));
        assert!(sandbox_csp.contains("default-src 'none'"));
    }

    #[test]
    fn authorization_and_ws_origin_checks_block_invalid_requests() {
        use axum::http::HeaderValue;
        let mut headers = HeaderMap::new();
        let query = HashMap::new();
        assert!(!is_authorized(Some("secret"), &headers, &query));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret"),
        );
        assert!(is_authorized(Some("secret"), &headers, &query));

        let addr: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("127.0.0.1:9000"));
        assert!(is_dev_loopback_host(&h, &addr));
        h.insert(header::HOST, HeaderValue::from_static("evil.example:9000"));
        assert!(!is_dev_loopback_host(&h, &addr));
    }
}
