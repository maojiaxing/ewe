//! Default Web workbench host (supports both `--dev-defaults` and standard XDG user configs).
//! Serves a thin top-level shell (`index.html`) with one full-screen opaque-origin sandbox
//! iframe (`app-frame.html`) running a single WASM `app` + Blob-loaded extensions.
//! When `--devtools` is enabled (loopback only), mounts top-level `#trusted-approval-bar` +
//! `shell_nonce` endpoints (`/__dev/shell/*`) and isolated Preview Harness (`/__dev/preview.*`).
use super::*;
use axum::{
    Router,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    routing::{get, post},
};
use tower_http::cors::{AllowOrigin, CorsLayer};
use ewe_shell::gateway::WebEventCursor;
use crate::workbench::{
    ALL_EXTENSIONS, WatchUpdate, WorkbenchView, app_source_dir, extension_dir, extension_id,
    make_slot_report_hook, resolve_authorized_extensions, resolve_single_extension,
    sync_panel_catalog_for_ctx, watch_ctx,
};
#[cfg(test)]
use crate::workbench::builtin;
use anyhow::ensure;
use ewe_devtools::preview::{PreviewReceipt, PreviewUiReply};
use ewe_shell::mods::{
    builder::extension::{BuiltModule, ExtensionBuilder, Target},
    catalog::{BoxFuture, ModBuildHook},
    extensions::{AuthorizedExtension, ExtensionSnapshot, ExtensionSource},
    instances::{InstancePlatform, InstanceRouter},
};
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::watch as latest;

#[cfg(test)]
mod tests;

const EMBEDDED_APP_FRAME_HTML: &str = include_str!("../../../../assets/web/app-frame.html");
const EMBEDDED_ARTIFACT_SANDBOX_HTML: &str =
    include_str!("../../../../assets/web/artifact-sandbox.html");

#[derive(Clone, Default)]
struct Catalog {
    modules: BTreeMap<String, Arc<BuiltModule>>,
    ids: BTreeMap<String, String>,
    errors: BTreeMap<String, String>,
}

impl Catalog {
    #[cfg(test)]
    async fn build(
        &mut self,
        root: &Path,
        key: &str,
        builder: &mut ExtensionBuilder,
        obs: Option<&Arc<Mutex<Observations>>>,
    ) {
        let result = async {
            if key == "app" {
                let dir = root.join(key);
                ensure!(dir.symlink_metadata()?.is_dir(), "无效的主应用目录");
                return builder.app(&dir, Target::Web).await;
            }
            let source = builtin(root, key)?;
            let module = builder.extension(&source, Target::Web).await?;
            ensure!(
                builtin(root, key)?.digest() == source.digest(),
                "编译期间源码已变化"
            );
            Ok(module)
        }
        .await;
        match result {
            Ok(module) => {
                self.errors.remove(key);
                if key != "app" {
                    self.ids.insert(key.into(), extension_id(key));
                    if let Some(obs) = obs {
                        let mut guard = obs.lock().unwrap();
                        let rev = guard.source(key, &module.revision);
                        guard.built(key, &rev, "0.1.0");
                    }
                }
                self.modules.insert(key.into(), module);
            }
            Err(error) => {
                if key != "app" && !extension_dir(root, key).exists() {
                    self.modules.remove(key);
                    self.ids.remove(key);
                }
                let msg = format!("{error:#}");
                if key != "app"
                    && let Some(obs) = obs
                {
                    let mut guard = obs.lock().unwrap();
                    let rev = guard.source(key, &msg);
                    guard.failed(key, &rev, "bundle", &msg);
                }
                log::warn!("[web-host] {key}: {msg}");
                self.errors.insert(key.into(), msg);
            }
        }
    }

    async fn build_app(
        &mut self,
        ctx: &PlatformContext,
        builder: &mut ExtensionBuilder,
    ) {
        let dir = app_source_dir(ctx);
        let result = async {
            ensure!(
                dir.symlink_metadata()
                    .map(|m| m.is_dir())
                    .unwrap_or(false),
                "无效的主应用目录: {}",
                dir.display()
            );
            builder.app(&dir, Target::Web).await
        }
        .await;
        match result {
            Ok(module) => {
                self.errors.remove("app");
                self.modules.insert("app".into(), module);
            }
            Err(error) => {
                let msg = format!("{error:#}");
                log::warn!("[web-host] app: {msg}");
                self.errors.insert("app".into(), msg);
            }
        }
    }

    async fn build_authorized_ext(
        &mut self,
        key: &str,
        ext: &AuthorizedExtension,
        builder: &mut ExtensionBuilder,
        obs: Option<&Arc<Mutex<Observations>>>,
    ) -> Result<Option<String>> {
        match builder.extension(ext, Target::Web).await {
            Ok(module) => {
                self.errors.remove(key);
                self.ids.insert(key.into(), ext.manifest().id.clone());
                let obs_rev = obs.map(|obs| {
                    let mut guard = obs.lock().unwrap();
                    let rev = guard.source(key, &module.revision);
                    guard.built(key, &rev, &ext.manifest().version);
                    rev
                });
                self.modules.insert(key.into(), module);
                Ok(obs_rev)
            }
            Err(error) => {
                let msg = format!("{error:#}");
                if let Some(obs) = obs {
                    let mut guard = obs.lock().unwrap();
                    let rev = guard.source(key, &msg);
                    guard.failed(key, &rev, "bundle", &msg);
                }
                log::warn!("[web-host] {key}: {msg}");
                self.errors.insert(key.into(), msg.clone());
                Err(anyhow::anyhow!(msg))
            }
        }
    }

    async fn rebuild_all(
        &mut self,
        ctx: &PlatformContext,
        builders: &mut HashMap<String, ExtensionBuilder>,
        obs: Option<&Arc<Mutex<Observations>>>,
    ) {
        self.build_app(ctx, builders.entry("app".into()).or_default())
            .await;
        match resolve_authorized_extensions(ctx) {
            Ok(selected) => {
                let valid_keys: BTreeSet<String> = selected.keys().cloned().collect();
                self.modules
                    .retain(|k, _| k == "app" || valid_keys.contains(k));
                self.ids.retain(|k, _| valid_keys.contains(k));
                self.errors
                    .retain(|k, _| k == "app" || valid_keys.contains(k));
                for (key, ext) in &selected {
                    let _ = self
                        .build_authorized_ext(
                            key,
                            ext,
                            builders.entry(key.clone()).or_default(),
                            obs,
                        )
                        .await;
                }
            }
            Err(error) => {
                log::warn!("[web-host] 解析扩展清单失败: {error:#}");
            }
        }
    }

    async fn rebuild_key(
        &mut self,
        ctx: &PlatformContext,
        key: &str,
        builders: &mut HashMap<String, ExtensionBuilder>,
        obs: Option<&Arc<Mutex<Observations>>>,
    ) -> Result<Option<String>> {
        if key == "app" {
            self.build_app(ctx, builders.entry("app".into()).or_default())
                .await;
            return Ok(None);
        }
        match resolve_single_extension(ctx, key) {
            Ok(Some(ext)) => {
                self.build_authorized_ext(
                    key,
                    &ext,
                    builders.entry(key.to_owned()).or_default(),
                    obs,
                )
                .await
            }
            Ok(None) => {
                self.modules.remove(key);
                self.ids.remove(key);
                self.errors.remove(key);
                Ok(None)
            }
            Err(error) => {
                let msg = format!("{error:#}");
                if !extension_dir(&ctx.config_dir, key).exists()
                    && !ctx.user_extensions_dir.join(key).exists()
                {
                    self.modules.remove(key);
                    self.ids.remove(key);
                }
                if let Some(obs) = obs {
                    let mut guard = obs.lock().unwrap();
                    let rev = guard.source(key, &msg);
                    guard.failed(key, &rev, "bundle", &msg);
                }
                log::warn!("[web-host] {key}: {msg}");
                self.errors.insert(key.into(), msg.clone());
                Err(anyhow::anyhow!(msg))
            }
        }
    }

    fn manifest(&self) -> Value {
        let mut all_keys: BTreeSet<String> = BTreeSet::new();
        for &k in ALL_EXTENSIONS {
            all_keys.insert(k.to_owned());
        }
        for k in self.modules.keys() {
            if k != "app" {
                all_keys.insert(k.clone());
            }
        }
        for k in self.errors.keys() {
            if k != "app" {
                all_keys.insert(k.clone());
            }
        }
        let extensions: Vec<_> = all_keys
            .into_iter()
            .filter(|k| {
                ALL_EXTENSIONS.contains(&k.as_str())
                    || self.modules.contains_key(k)
                    || self.errors.contains_key(k)
            })
            .map(|key| {
                let id = self
                    .ids
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| extension_id(&key));
                json!({
                    "key": key,
                    "id": id,
                    "rev": self.modules.get(&key).map(|m| &m.revision),
                    "error": self.errors.get(&key),
                })
            })
            .collect();
        let app_fallback = self.errors.contains_key("app") && self.modules.contains_key("app");
        let companion_fallback = self.errors.contains_key("frame/ewe-companion")
            && self.modules.contains_key("frame/ewe-companion");
        json!({
            "app": self.modules.get("app").map(|m| &m.revision),
            "error": self.errors.get("app"),
            "appFallback": app_fallback,
            "companionFallback": companion_fallback,
            "extensions": extensions,
        })
    }
}

struct CatalogController {
    ctx: PlatformContext,
    inner: tokio::sync::Mutex<(Catalog, HashMap<String, ExtensionBuilder>)>,
    updates: latest::Sender<Catalog>,
    obs: Option<Arc<Mutex<Observations>>>,
}

impl CatalogController {
    async fn rebuild_all(&self) {
        let mut guard = self.inner.lock().await;
        let (catalog, builders) = &mut *guard;
        catalog
            .rebuild_all(&self.ctx, builders, self.obs.as_ref())
            .await;
        sync_panel_catalog_for_ctx(&self.ctx);
        let _ = self.updates.send(catalog.clone());
    }

    async fn rebuild_key(&self, key: &str) -> Result<Option<String>> {
        let mut guard = self.inner.lock().await;
        let (catalog, builders) = &mut *guard;
        let res = catalog
            .rebuild_key(&self.ctx, key, builders, self.obs.as_ref())
            .await;
        if key != "app" {
            sync_panel_catalog_for_ctx(&self.ctx);
        }
        let _ = self.updates.send(catalog.clone());
        res
    }
}

struct WebExtensionHook {
    controller: Arc<CatalogController>,
    rt: tokio::runtime::Handle,
}

impl ModBuildHook for WebExtensionHook {
    fn compile_and_verify(
        &self,
        mod_key: &str,
        _expected_caps: &Value,
    ) -> BoxFuture<'_, Result<Option<String>>> {
        let key = mod_key.to_owned();
        let ctrl = Arc::clone(&self.controller);
        Box::pin(async move {
            // `compile_and_verify` is ONLY invoked from `activation.rs::execute_activation`
            // after explicit human confirmation in trusted host TTY or top-level approval bar.
            let ext_dir = ctrl.ctx.user_extensions_dir.join(&key);
            if ext_dir.is_dir() && ext_dir.join("extension.json").is_file() {
                let snapshot = ExtensionSnapshot::read(&ext_dir, ExtensionSource::User)?;
                ctrl.ctx
                    .extension_approvals
                    .lock()
                    .unwrap()
                    .approve(snapshot.approval())?;
            }
            ctrl.rebuild_key(&key).await
        })
    }

    fn invalidate(&self, mod_key: &str) {
        let key = mod_key.to_owned();
        let ctrl = Arc::clone(&self.controller);
        let ext_dir = ctrl.ctx.user_extensions_dir.join(&key);
        let _ = ctrl
            .ctx
            .extension_approvals
            .lock()
            .unwrap()
            .revoke_directory(&ext_dir);
        self.rt.spawn(async move {
            let _ = ctrl.rebuild_key(&key).await;
        });
    }
}

#[derive(Clone)]
struct Tree {
    web: WebState,
    router: Arc<Mutex<InstanceRouter>>,
    code: latest::Receiver<Catalog>,
    controller: Arc<CatalogController>,
}

type PreparedWebHost = (
    tokio::net::TcpListener,
    SocketAddr,
    Router,
    Option<Arc<ewe_devtools::SharedDevTools>>,
    Arc<dyn std::any::Any + Send + Sync>,
);

pub async fn serve(
    addr: SocketAddr,
    ctx: PlatformContext,
    web_dir: Option<PathBuf>,
    required_token: Option<String>,
    devtools: bool,
    on_ready: Option<Box<dyn FnOnce(SocketAddr) + Send>>,
) -> Result<()> {
    let (listener, bound_addr, app, _owned_devtools, _watcher) =
        prepare_server(addr, ctx, web_dir, required_token, devtools, None).await?;
    if let Some(ready) = on_ready {
        ready(bound_addr);
    }
    axum::serve(listener, app).await?;
    Ok(())
}

/// 在桌面+Web 同进程模式下预先绑定单树 Web 服务并共享同一个 `SharedDevTools`。
#[cfg(feature = "desktop")]
#[doc(hidden)]
pub async fn bind_with_shared_devtools(
    addr: SocketAddr,
    ctx: PlatformContext,
    web_dir: Option<PathBuf>,
    auth_token: Option<String>,
    shared_devtools: Option<Arc<ewe_devtools::SharedDevTools>>,
) -> Result<(
    tokio::net::TcpListener,
    SocketAddr,
    Router,
    Arc<dyn std::any::Any + Send + Sync>,
)> {
    let devtools = shared_devtools.is_some();
    let (listener, bound_addr, app, _owned, watcher) =
        prepare_server(addr, ctx, web_dir, auth_token, devtools, shared_devtools).await?;
    Ok((listener, bound_addr, app, watcher))
}

async fn prepare_server(
    addr: SocketAddr,
    ctx: PlatformContext,
    web_dir: Option<PathBuf>,
    auth_token: Option<String>,
    devtools: bool,
    shared_devtools: Option<Arc<ewe_devtools::SharedDevTools>>,
) -> Result<PreparedWebHost> {
    let is_loopback = addr.ip().is_loopback();
    ensure!(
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

    sync_panel_catalog_for_ctx(&ctx);
    let (watcher_guard, mut changes) = watch_ctx(&ctx)?;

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
    let obs_for_build = dev.as_ref().map(|d| d.obs.clone());

    let mut builders = HashMap::new();
    let mut catalog = Catalog::default();
    catalog
        .rebuild_all(&ctx, &mut builders, obs_for_build.as_ref())
        .await;
    let (updates, code) = latest::channel(catalog.clone());

    let controller = Arc::new(CatalogController {
        ctx: ctx.clone(),
        inner: tokio::sync::Mutex::new((catalog, builders)),
        updates,
        obs: obs_for_build.clone(),
    });

    let (runtime_ready_tx, _) = tokio::sync::broadcast::channel(16);
    runtime_builder::ensure_web_runtime_auto(
        &nsh_runtime_search_dirs(&ctx.cache_dir, web_dir.as_deref()),
        &ctx.cache_dir,
        runtime_ready_tx.clone(),
    );
    let router = Arc::new(Mutex::new(InstanceRouter::new(
        &ctx.paths,
        InstancePlatform::Web,
        ctx.command_router.clone(),
        ctx.snapshots.clone(),
    )));

    let mod_hook: Arc<dyn ModBuildHook> = Arc::new(WebExtensionHook {
        controller: Arc::clone(&controller),
        rt: tokio::runtime::Handle::current(),
    });
    if let Some(shared) = active_devtools {
        shared.attach_web(mod_hook, Arc::new(WebRuntimeProbe), web_dir.clone(), addr);
    }

    let gateway = build_web_gateway(&ctx, dev.as_ref());
    let web = WebState {
        gateway,
        ctx: ctx.clone(),
        web_dir: web_dir.clone(),
        bound_addr: Some(addr),
        required_token: required_token.clone(),
        runtime_ready_tx,
        dev,
    };

    let runtime_and_dev = Router::new()
        .route("/api/health", get(api_health))
        .route("/api/state", get(api_state))
        .route("/api/command", post(api_command))
        .route("/api/layout", post(api_update_layout))
        .route("/nsh/nsh.wasm", get(serve_nsh_wasm))
        .route("/nsh/nsh.js", get(serve_nsh_js))
        .route("/nsh/browser/{file}", get(serve_nsh_browser_js))
        .route("/__dev/preview.html", get(serve_dev_preview_html))
        .route("/__dev/preview.bundle.js", get(serve_dev_preview_bundle))
        .route("/__dev/preview.harness.js", get(serve_dev_preview_harness))
        .route("/__dev/preview.state", post(serve_dev_preview_state))
        .route("/__dev/preview.cmd", get(serve_dev_preview_cmd))
        .route("/__dev/shell/approvals", get(serve_dev_shell_approvals))
        .route("/__dev/shell/decide", post(serve_dev_shell_decide))
        .route(
            "/__dev/shell/agent-grant",
            post(serve_dev_shell_agent_grant),
        )
        .with_state(web.clone());

    let tree = Tree {
        web,
        router,
        code,
        controller: Arc::clone(&controller),
    };

    let port = addr.port();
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

    let app = Router::new()
        .route("/", get(web_index))
        .route("/index.html", get(web_index))
        .route("/app-frame.html", get(web_app_frame))
        .route("/artifact-sandbox.html", get(web_artifact_sandbox))
        .route("/api/app.js", get(source))
        .route("/api/extensions", get(source))
        .route("/ws", get(upgrade))
        .route("/__dev/shell/trust", post(serve_shell_trust))
        .with_state(tree)
        .merge(runtime_and_dev)
        .layer(cors);

    let token_hint = match &required_token {
        Some(tok) => format!("，浏览器访问链接: http://{addr}/?token={tok}"),
        None => String::new(),
    };
    log::info!(
        "ewe web 单树服务已启动: http://{addr}/（mode={}, devtools={}）{}",
        if ctx.dev_defaults {
            "dev-defaults"
        } else {
            "user-config"
        },
        devtools,
        token_hint
    );

    let ctrl_watch = Arc::clone(&controller);
    let ctx_watch = ctx.clone();
    tokio::spawn(async move {
        while let Some(item) = changes.recv().await {
            match item {
                WatchUpdate::App => {
                    let _ = ctrl_watch.rebuild_key("app").await;
                }
                WatchUpdate::Extension(key) => {
                    let _ = ctrl_watch.rebuild_key(&key).await;
                }
                WatchUpdate::Config(path) => {
                    if ctx_watch.shell.lock().unwrap().reload_config_path(&path) {
                        ctx_watch.notify_state_changed();
                    }
                }
            }
        }
    });

    let watcher_any: Arc<dyn std::any::Any + Send + Sync> = Arc::new(Mutex::new(watcher_guard));
    Ok((listener, addr, app, owned_devtools, watcher_any))
}

async fn web_index(State(tree): State<Tree>, headers: HeaderMap) -> Response {
    let raw = read_text_with_fallback(
        tree.web.web_dir.as_deref(),
        "index.html",
        EMBEDDED_INDEX_HTML,
    );
    let nonce = tree
        .web
        .dev
        .as_ref()
        .filter(|d| is_dev_loopback_host(&headers, &d.addr))
        .map(|d| d.shell_nonce.as_str())
        .unwrap_or("");
    shell_html(raw.replace("__EWE_SHELL_NONCE__", nonce))
}

async fn web_app_frame(State(tree): State<Tree>, headers: HeaderMap) -> Response {
    let raw = read_text_with_fallback(
        tree.web.web_dir.as_deref(),
        "app-frame.html",
        EMBEDDED_APP_FRAME_HTML,
    );
    sandbox_html(&headers, raw)
}

async fn web_artifact_sandbox() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; font-src data:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'",
        )
        .header("X-Frame-Options", "SAMEORIGIN")
        .body(Body::from(EMBEDDED_ARTIFACT_SANDBOX_HTML))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_shell_trust(
    State(tree): State<Tree>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(dev) = &tree.web.dev else {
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
                .unwrap_or_else(|| vec!["bots".to_string(), "extensions".to_string()]);
            let approve_res = {
                tree.web
                    .ctx
                    .trust
                    .lock()
                    .unwrap()
                    .approve(&root, digest, caps.clone())
            };
            match approve_res {
                Ok(rec) => {
                    if caps.iter().any(|c| c == "bots") {
                        let mut bots = tree.web.ctx.bots.lock().unwrap();
                        bots.load_dir(&rec.root.join(".agents/bots"), "workspace");
                        bots.sync_snapshot(&mut tree.web.ctx.snapshots.lock().unwrap());
                        tree.web
                            .ctx
                            .agents
                            .lock()
                            .unwrap()
                            .sync_bot_policies(&bots);
                    }
                    if caps.iter().any(|c| c == "extensions") {
                        tree.controller.rebuild_all().await;
                    }
                    tree.web.ctx.notify_state_changed();
                    (StatusCode::OK, Json(json!({ "ok": true, "record": rec }))).into_response()
                }
                Err(err) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "ok": false, "error": err.to_string() })),
                )
                    .into_response(),
            }
        }
        "revoke" => {
            let revoke_res = { tree.web.ctx.trust.lock().unwrap().revoke(&root) };
            match revoke_res {
                Ok(removed) => {
                    if removed {
                        tree.controller.rebuild_all().await;
                        tree.web.ctx.notify_state_changed();
                    }
                    (StatusCode::OK, Json(json!({ "ok": true, "removed": removed }))).into_response()
                }
                Err(err) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "ok": false, "error": err.to_string() })),
                )
                    .into_response(),
            }
        }
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "invalid_action" })),
        )
            .into_response(),
    }
}

async fn source(
    State(tree): State<Tree>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !is_request_host_allowed(&tree.web, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !is_authorized(tree.web.required_token.as_deref(), &headers, &query) {
        return unauthorized_response();
    }
    let catalog = tree.code.borrow();
    let key = if uri.path() == "/api/app.js" {
        "app"
    } else if let Some(key) = query.get("key") {
        if !catalog.modules.contains_key(key.as_str()) {
            return StatusCode::NOT_FOUND.into_response();
        }
        key.as_str()
    } else {
        return (
            [(header::CACHE_CONTROL, "no-store")],
            Json(catalog.manifest()),
        )
            .into_response();
    };
    let Some(module) = catalog.modules.get(key) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if query.get("rev") != Some(&module.revision) {
        return StatusCode::CONFLICT.into_response();
    }
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        module.code.clone(),
    )
        .into_response()
}

async fn upgrade(
    ws: WebSocketUpgrade,
    State(tree): State<Tree>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = authorize_ws(&tree.web, &headers, &query) {
        return response;
    }
    ws.max_message_size(WS_MAX_MESSAGE_BYTES)
        .max_frame_size(WS_MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            if let Err(error) = session(socket, tree).await {
                log::warn!("[web-host] {error}");
            }
        })
}

struct DevViewGuard {
    view_id: String,
    obs: Arc<Mutex<Observations>>,
    previews: Arc<PreviewHub>,
}

impl Drop for DevViewGuard {
    fn drop(&mut self) {
        self.obs.lock().unwrap().disconnect(&self.view_id);
        self.previews.disconnect_view(&self.view_id);
    }
}

async fn session(mut socket: WebSocket, mut tree: Tree) -> Result<()> {
    let mut changes = tree.web.ctx.state_tx.subscribe();
    let mut runtime = tree.web.runtime_ready_tx.subscribe();
    let panel_provider: Option<DevToolsPanelProvider> = tree.web.dev.as_ref().map(|d| {
        let shared = d.shared.clone();
        Arc::new(move || shared.panel_snapshot()) as DevToolsPanelProvider
    });
    let slot_hook = tree
        .web
        .dev
        .as_ref()
        .map(|d| make_slot_report_hook(d.obs.clone()));
    let view = Arc::new(WorkbenchView::open_with_hooks(
        &tree.web.ctx,
        tree.router.clone(),
        panel_provider,
        slot_hook,
    )?);
    let mut preview_rx: Option<tokio::sync::mpsc::Receiver<String>> = None;
    let _dev_guard = tree.web.dev.as_ref().map(|dev| {
        let vid = view.id().to_owned();
        dev.obs.lock().unwrap().connect(&vid);
        preview_rx = Some(dev.previews.register_view(&vid));
        DevViewGuard {
            view_id: vid,
            obs: dev.obs.clone(),
            previews: dev.previews.clone(),
        }
    });

    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel::<String>(64);
    let mut width = None;
    let mut cursor = WebEventCursor::default();
    let init = json!({
        "type": "init",
        "viewId": view.id(),
        "params": view.params(),
        "ready": is_web_runtime_ready(&tree.web.ctx.cache_dir, tree.web.web_dir.as_deref()),
    });
    socket.send(Message::Text(init.to_string().into())).await?;
    loop {
        let outgoing = tokio::select! {
            Some(reply_text) = reply_rx.recv() => {
                socket.send(Message::Text(reply_text.into())).await?;
                continue;
            }
            _ = runtime.recv() => json!({"type":"runtime"}),
            result = tree.code.changed() => {
                result?;
                json!({"type":"changed"})
            }
            _ = changes.recv() => {
                while changes.try_recv().is_ok() {}
                json!({"type":"events","events":view.events(&mut cursor, width)})
            }
            Some(preview_msg) = async {
                match preview_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Ok(parsed) = serde_json::from_str::<Value>(&preview_msg) {
                    json!({"type":"dev_preview","payload":parsed})
                } else {
                    continue;
                }
            }
            incoming = socket.recv() => {
                let Some(message) = incoming else { break };
                let text = match message? {
                    Message::Text(text) => text,
                    Message::Close(_) => break,
                    _ => continue,
                };
                let req: Value = serde_json::from_str(&text)?;
                match req["type"].as_str() {
                    Some("viewport") => {
                        width = req["width"].as_f64().filter(|w| (1.0..=65536.0).contains(w)).map(|w| w as f32);
                        json!({"type":"events","events":view.events(&mut cursor, width)})
                    }
                    Some("call") => {
                        let id = req["id"].as_u64();
                        let generation = req["generation"].as_u64();
                        let method = req["method"].as_str().unwrap_or_default().to_owned();
                        let data = req["data"].clone();
                        let view_c = Arc::clone(&view);
                        let tx = reply_tx.clone();
                        tokio::spawn(async move {
                            let frame = match view_c.call(&method, data).await {
                                Ok(data) => json!({"type":"reply","generation":generation,"id":id,"data":data}),
                                Err(error) => json!({"type":"reply","generation":generation,"id":id,"error":error.to_string()}),
                            };
                            let _ = tx.send(frame.to_string()).await;
                        });
                        continue;
                    }
                    Some("dev_ui_reply") => {
                        if let Some(dev) = &tree.web.dev
                            && let Ok(reply) = serde_json::from_value::<PreviewUiReply>(req["payload"].clone())
                        {
                            dev.previews.receive_ui_reply(view.id(), reply);
                        }
                        continue;
                    }
                    Some("dev_preview_state") => {
                        if let Some(dev) = &tree.web.dev
                            && let Ok(receipt) = serde_json::from_value::<PreviewReceipt>(req["payload"].clone())
                        {
                            dev.previews.receive_receipt(view.id(), receipt);
                        }
                        continue;
                    }
                    _ => break,
                }
            }
        };
        socket
            .send(Message::Text(outgoing.to_string().into()))
            .await?;
    }
    Ok(())
}
