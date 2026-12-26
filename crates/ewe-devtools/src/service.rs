//! 本机 DevTools（Unix Web 与桌面原生共享同一服务）。配对只接受启动宿主的交互终端输入或受信任宿主外壳审批条确认，不从普通 Mod 或 HostRegistry 接受批准。

use crate::{
    activation, drafts,
    headless::cdp,
    inspect_socket as ipc, preview, preview_worker,
    runtime_hooks::{DevContext, ModBuildHook, WebRuntimeHook},
    telemetry, verify, workbench,
};
use anyhow::{Result, ensure};
use ewe_shell::devtools::{Observations, block_path};
use ipc::Connection;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, IsTerminal};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::time::timeout;
use ulid::Ulid;

const TTL: Duration = Duration::from_secs(1800);
const PAIR_TIMEOUT: Duration = Duration::from_secs(60);
/// Web 顶层外壳每 2s 轮询一次 `/__dev/shell/approvals`，超过该窗口视为无在线 Web 审批条。
const WEB_SHELL_APPROVAL_FRESHNESS: Duration = Duration::from_secs(15);
const ACCEPT_ERROR_INITIAL_BACKOFF: Duration = Duration::from_millis(50);
const ACCEPT_ERROR_MAX_BACKOFF: Duration = Duration::from_secs(1);

trait IpcAccept {
    type Stream: Send + 'static;

    fn accept_next(
        &mut self,
    ) -> impl std::future::Future<Output = std::io::Result<Self::Stream>> + Send;
}

impl IpcAccept for ipc::Listener {
    type Stream = ipc::Stream;

    async fn accept_next(&mut self) -> std::io::Result<Self::Stream> {
        self.accept().await.map(|(stream, _)| stream)
    }
}

async fn run_ipc_accept_loop<L, F, Fut>(
    mut listener: L,
    initial_backoff: Duration,
    max_backoff: Duration,
    mut handle_stream: F,
) where
    L: IpcAccept,
    F: FnMut(L::Stream) -> Option<Fut>,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let mut clients = tokio::task::JoinSet::new();
    let mut backoff = initial_backoff;
    loop {
        tokio::select! {
            accepted = listener.accept_next() => {
                match accepted {
                    Ok(stream) => {
                        backoff = initial_backoff;
                        while clients.try_join_next().is_some() {}
                        if clients.len() < 32
                            && let Some(fut) = handle_stream(stream)
                        {
                            clients.spawn(fut);
                        }
                    }
                    Err(err) => {
                        log::warn!(
                            "[devtools] IPC accept 失败，{}ms 后重试: {err}",
                            backoff.as_millis()
                        );
                        let delay = tokio::time::sleep(backoff);
                        tokio::pin!(delay);
                        loop {
                            tokio::select! {
                                _ = &mut delay => break,
                                _ = clients.join_next(), if !clients.is_empty() => {}
                            }
                        }
                        backoff = (backoff * 2).min(max_backoff);
                    }
                }
            }
            _ = clients.join_next(), if !clients.is_empty() => {}
        }
    }
}
const METHODS: &[&str] = &[
    "dev.inspect",
    "dev.capabilities",
    "dev.layout.tree",
    "dev.mod.list",
    "dev.mod.inspect",
    "dev.diagnostics.list",
    "dev.events.subscribe",
    "dev.telemetry.summary",
];

pub(crate) struct Grant {
    pub(crate) token: String,
    pub(crate) block: String,
    pub(crate) preview: bool,
    pub(crate) capture: bool,
    pub(crate) workspace: Option<Arc<Mutex<drafts::Workspace>>>,
    pub(crate) expires: Instant,
}

/// C2：受控 Agent 会话短期授权（与人类 CLI token 文件严格分离；Drop 时自动删除句柄文件）。
pub(crate) struct AgentGrant {
    pub(crate) view_id: String,
    pub(crate) handle_path: std::path::PathBuf,
    pub(crate) grant: Grant,
}

impl Drop for AgentGrant {
    fn drop(&mut self) {
        ipc::remove_agent_handle(&self.handle_path);
    }
}

/// 宿主签发给受控 Agent 会话（如 `ewe dev mcp`）的短期句柄元数据（不暴露明文 token）。
#[derive(Debug, Clone)]
pub struct AgentSessionHandle {
    pub grant_id: String,
    pub session_id: String,
    pub instance_id: String,
    pub view_id: String,
    pub block_id: String,
    pub scope: String,
    pub handle_path: std::path::PathBuf,
    pub sdk_path: std::path::PathBuf,
    pub skill_path: std::path::PathBuf,
    pub expires_in_secs: u64,
}

pub(crate) struct PendingPair {
    pub(crate) code: String,
    pub(crate) view_id: String,
    pub(crate) block_id: String,
    pub(crate) scope: String,
    pub(crate) tx: oneshot::Sender<bool>,
}

#[derive(Default)]
pub(crate) struct Control {
    pending: Option<PendingPair>,
    last_request: Option<Instant>,
    last_host_shell_poll: Option<Instant>,
    revocations: u64,
    pub(crate) grants: HashMap<String, Grant>,
    pub(crate) agent_grants: HashMap<String, AgentGrant>,
}

impl Control {
    pub(crate) fn grant(
        &self,
        view: &str,
        token: Option<&str>,
        now: Instant,
    ) -> Result<&Grant, &'static str> {
        if let Some(g) = self
            .grants
            .get(view)
            .filter(|g| Some(g.token.as_str()) == token && now < g.expires)
        {
            return Ok(g);
        }
        self.agent_grants
            .values()
            .find(|ag| {
                ag.view_id == view
                    && Some(ag.grant.token.as_str()) == token
                    && now < ag.grant.expires
            })
            .map(|ag| &ag.grant)
            .ok_or("denied")
    }

    pub(crate) fn workspace_for_view(
        &self,
        view: &str,
        now: Instant,
    ) -> Option<Arc<Mutex<drafts::Workspace>>> {
        if let Some(ws) = self
            .grants
            .get(view)
            .filter(|g| now < g.expires)
            .and_then(|g| g.workspace.clone())
        {
            return Some(ws);
        }
        self.agent_grants
            .values()
            .find(|ag| ag.view_id == view && now < ag.grant.expires)
            .and_then(|ag| ag.grant.workspace.clone())
    }
}

pub(crate) struct Service {
    pub(crate) id: String,
    pub(crate) host_platform: &'static str,
    pub(crate) ctx: DevContext,
    pub(crate) public: Mutex<Option<std::path::PathBuf>>,
    pub(crate) obs: Arc<Mutex<Observations>>,
    pub(crate) previews: Arc<preview::PreviewHub>,
    pub(crate) cdp: Arc<cdp::CdpManager>,
    pub(crate) verifies: verify::VerifyStore,
    pub(crate) activations: activation::ActivationHub,
    pub(crate) web_mods: Mutex<Option<Arc<dyn ModBuildHook>>>,
    pub(crate) web_runtime: Mutex<Option<Arc<dyn WebRuntimeHook>>>,
    pub(crate) web_addr: Mutex<Option<std::net::SocketAddr>>,
    pub(crate) preview_worker: Mutex<Option<Arc<preview_worker::PreviewWorkerManager>>>,
    pub(crate) desktop_mods: Mutex<Option<Arc<dyn ModBuildHook>>>,
    pub(crate) control: Mutex<Control>,
    pub(crate) telemetry: Arc<telemetry::TelemetryStore>,
}

pub(crate) struct Server {
    _endpoint: ipc::Endpoint,
    service: Arc<Service>,
    previews: Arc<preview::PreviewHub>,
    cdp: Arc<cdp::CdpManager>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.service.revoke_all_grants();
        self.previews.close_all();
        self.service.shutdown_preview_worker();
        self.cdp.shutdown_sync();
        self.task.abort();
    }
}

/// 跨 Desktop 与 Web 共享的唯一 DevTools 服务句柄（同进程同时运行桌面窗口与内置 Web 时复用同一实例）。
pub struct SharedDevTools {
    pub obs: Arc<Mutex<Observations>>,
    pub previews: Arc<preview::PreviewHub>,
    service: Arc<Service>,
    _server: Server,
}

impl SharedDevTools {
    pub fn attach_desktop(&self, desktop_mods: Arc<dyn ModBuildHook>) {
        *self.service.desktop_mods.lock().unwrap() = Some(desktop_mods);
    }

    pub fn attach_web(
        &self,
        web_mods: Arc<dyn ModBuildHook>,
        web_runtime: Arc<dyn WebRuntimeHook>,
        public: Option<std::path::PathBuf>,
        addr: std::net::SocketAddr,
    ) {
        *self.service.web_mods.lock().unwrap() = Some(web_mods);
        *self.service.web_runtime.lock().unwrap() = Some(web_runtime);
        *self.service.web_addr.lock().unwrap() = Some(addr);
        if public.is_some() {
            *self.service.public.lock().unwrap() = public;
        }
    }

    /// 挂载按需启动的独立预览子进程管理器（`ewe _dev-preview`），使桌面宿主平时不开启任何 Web 端口。
    pub fn attach_preview_worker(
        &self,
        web_runtime: Arc<dyn WebRuntimeHook>,
        worker_exe: std::path::PathBuf,
        public: Option<std::path::PathBuf>,
    ) {
        *self.service.web_runtime.lock().unwrap() = Some(web_runtime);
        *self.service.preview_worker.lock().unwrap() = Some(Arc::new(
            preview_worker::PreviewWorkerManager::new(worker_exe),
        ));
        if public.is_some() {
            *self.service.public.lock().unwrap() = public;
        }
    }

    /// C2：由受信任宿主为指定 Agent 会话签发独立短期授权句柄（与人类 CLI 凭据完全分离），
    /// 并同步在 `AgentManager` 中注册按需提示上下文（仅含目标与只读 Skill/SDK 路径，不含令牌）。
    pub fn grant_agent_session(
        &self,
        session_id: &str,
        view_id: &str,
        block_id: &str,
        scope: &str,
    ) -> Result<AgentSessionHandle> {
        self.service
            .grant_agent_session(session_id, view_id, block_id, scope, None)
    }

    /// C2：撤销指定 Agent 会话的独立授权，删除句柄文件并清除提示上下文。
    pub fn revoke_agent_session(&self, session_id: &str) -> bool {
        self.service.revoke_agent_session(session_id)
    }

    /// D1：打开或刷新桌面内嵌 WebView 人工审阅弹窗（仅加载本机 `/__dev/preview.html?ticket=...`）。
    pub fn open_desktop_review_window(
        &self,
        preview_id: &str,
    ) -> Result<preview::DesktopReviewWindow> {
        self.service.open_desktop_review_window(preview_id)
    }

    /// D1：关闭当前桌面内嵌预览弹窗并吊销对应一次性票据。
    pub fn close_desktop_review_window(&self) -> bool {
        self.service.close_desktop_review_window()
    }

    /// D1：查询当前打开的桌面内嵌预览弹窗状态。
    pub fn desktop_review_window(&self) -> Option<preview::DesktopReviewWindow> {
        self.previews.desktop_review_window()
    }

    /// 仅由受信任宿主外壳（Web 顶层页经 nonce 鉴权 / 桌面原生壳）调用：返回待确认项与当前会话授权状态。
    /// 绝不注册进 `HostRegistry` 或暴露给普通 Mod / `frame/devtools`。
    pub fn pending_approvals_for_host_shell(&self) -> Value {
        let now = Instant::now();
        let (pending_pair, agent_grants) = {
            let mut ctl = self.service.control.lock().unwrap();
            ctl.last_host_shell_poll = Some(now);
            let pair = ctl.pending.as_ref().filter(|p| !p.tx.is_closed()).map(|p| {
                json!({
                    "code": p.code,
                    "viewId": p.view_id,
                    "blockId": p.block_id,
                    "scope": p.scope,
                })
            });
            let agents: Vec<Value> = ctl
                .agent_grants
                .iter()
                .filter(|(_, ag)| ag.grant.expires > now)
                .map(|(sid, ag)| {
                    json!({
                        "sessionId": sid,
                        "viewId": ag.view_id,
                        "blockId": ag.grant.block,
                        "expiresInSecs": ag.grant.expires.saturating_duration_since(now).as_secs(),
                    })
                })
                .collect();
            (pair, agents)
        };
        json!({
            "instanceId": self.service.id,
            "pendingPair": pending_pair,
            "pendingActivation": self.service.activations.pending_summary(),
            "lastActivation": self.service.activations.last_completed_summary(),
            "agentGrants": agent_grants,
        })
    }

    pub fn decide_pair_from_host(&self, code: &str, allow: bool) -> bool {
        let mut ctl = self.service.control.lock().unwrap();
        if ctl.pending.as_ref().is_some_and(|p| p.code == code) {
            let pending = ctl.pending.take().unwrap();
            let _ = pending.tx.send(allow);
            drop(ctl);
            self.service.ctx.notify_state_changed();
            true
        } else {
            false
        }
    }

    pub async fn confirm_activation_from_host(&self, code: &str) -> Result<Value, &'static str> {
        let res = self.service.confirm_activation_from_host_tty(code).await;
        self.service.ctx.notify_state_changed();
        res
    }

    pub fn reject_activation_from_host(&self, code: &str) -> bool {
        let ok = self.service.reject_activation_from_host_tty(code);
        if ok {
            self.service.ctx.notify_state_changed();
        }
        ok
    }

    pub fn rollback_last_from_host(&self) -> Result<Value, &'static str> {
        let res = self.service.rollback_last_from_host_tty();
        self.service.ctx.notify_state_changed();
        res
    }

    pub fn grant_agent_session_from_host(
        &self,
        session_id: &str,
        view_id: &str,
        block_id: &str,
        scope: &str,
    ) -> Result<AgentSessionHandle> {
        let handle = self
            .service
            .grant_agent_session(session_id, view_id, block_id, scope, None)?;
        self.service.ctx.notify_state_changed();
        Ok(handle)
    }

    pub fn revoke_agent_session_from_host(&self, session_id: &str) -> bool {
        let ok = self.service.revoke_agent_session(session_id);
        if ok {
            self.service.ctx.notify_state_changed();
        }
        ok
    }

    pub fn revoke_all_from_host(&self) {
        self.service.revoke_all_grants();
        self.service.activations.clear_pending();
        self.service.previews.close_all();
        self.service.shutdown_preview_worker();
        self.service.ctx.notify_state_changed();
    }

    /// 供内置只读 `frame/devtools` 面板读取的脱敏状态总览（不暴露任何凭据、配对码、启用码或业务正文）。
    pub fn panel_snapshot(&self) -> Value {
        let mut obs_summary = self.obs.lock().unwrap().panel_summary(60);
        let ctx = &self.service.ctx;
        let has_web = self.service.has_web();
        let host_platform = if self.service.host_platform == "web" {
            "web"
        } else if has_web {
            "desktop+web"
        } else {
            self.service.host_platform
        };
        let layout = {
            let shell = ctx.shell.lock().unwrap();
            let mut available: Vec<String> = shell.layouts.keys().cloned().collect();
            available.sort();
            json!({
                "active": shell.active_layout_name,
                "available": available,
                "hasError": shell.last_error.is_some(),
                "lastError": shell.last_error,
                "authored": shell.active_layout().root,
                "effective": shell.effective_layout().root,
            })
        };
        let absolute = |path: &std::path::Path| std::path::absolute(path).ok();
        let sdk = absolute(&ctx.config_dir.join("ewe.d.ts"));
        let previews = self.service.previews.panel_summaries();
        let tests = self.service.verifies.panel_summaries();
        let mods_val = obs_summary["mods"].take();
        let reload_gen: u64 = mods_val
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter(|m| m.get("builtRevision").and_then(|v| v.as_str()).is_some())
                    .count() as u64
            })
            .unwrap_or(0);
        json!({
            "enabled": true,
            "runtime": {
                "instanceId": self.service.id,
                "hostPlatform": host_platform,
                "mode": if ctx.dev_defaults { "defaults" } else { "user" },
                "version": env!("CARGO_PKG_VERSION"),
                "reloadGen": reload_gen,
                "views": obs_summary["views"].take(),
                "modules": ctx.registry.module_names(),
                "registeredHostMethodsCount": ctx.registry.method_names().len(),
                "paths": {
                    "config": absolute(&ctx.config_dir),
                    "mods": absolute(&ctx.user_mods_dir),
                    "frame": absolute(&ctx.user_frame_dir),
                    "sdk": sdk,
                },
            },
            "mods": mods_val,
            "layout": layout,
            "console": {
                "diagnostics": obs_summary["diagnostics"].take(),
                "events": obs_summary["events"].take(),
                "totalDiagnostics": obs_summary["totalDiagnostics"].take(),
                "totalEvents": obs_summary["totalEvents"].take(),
            },
            "previews": previews,
            "tests": tests,
            "telemetry": self.service.telemetry.summary(20),
        })
    }
    #[cfg(feature = "test-hooks")]
    pub fn grant_for_test(
        &self,
        view: &str,
        token: &str,
        block: &str,
        preview: bool,
        capture: bool,
    ) {
        self.service.control.lock().unwrap().grants.insert(
            view.to_owned(),
            Grant {
                token: token.to_owned(),
                block: block.to_owned(),
                preview,
                capture,
                workspace: Some(Arc::new(Mutex::new(drafts::Workspace::default()))),
                expires: Instant::now() + TTL,
            },
        );
    }

    #[cfg(feature = "test-hooks")]
    pub fn authorized_for_test(
        &self,
        method: &str,
        view: &str,
        token: Option<&str>,
        p: &Value,
    ) -> RpcResult {
        self.service.authorized(method, view, token, p)
    }

    #[cfg(feature = "test-hooks")]
    pub fn draft_for_test(
        &self,
        view: &str,
        token: Option<&str>,
        method: &str,
        p: &Value,
    ) -> RpcResult {
        self.service.draft(view, token, method, p)
    }

    #[cfg(feature = "test-hooks")]
    pub fn preview_for_test(
        &self,
        view: &str,
        token: Option<&str>,
        method: &str,
        p: &Value,
    ) -> RpcResult {
        self.service.preview(view, token, method, p)
    }

    #[cfg(feature = "test-hooks")]
    pub async fn ui_or_verify_for_test(
        &self,
        view: &str,
        token: Option<&str>,
        method: &str,
        p: &Value,
    ) -> RpcResult {
        self.service.ui_or_verify(view, token, method, p).await
    }

    #[cfg(feature = "test-hooks")]
    pub fn activation_for_test(
        &self,
        view: &str,
        token: Option<&str>,
        method: &str,
        p: &Value,
    ) -> RpcResult {
        self.service.activation(view, token, method, p)
    }

    #[cfg(feature = "test-hooks")]
    pub async fn confirm_activation_for_test(&self, code: &str) -> RpcResult {
        self.service.confirm_activation_from_host_tty(code).await
    }

    #[cfg(feature = "test-hooks")]
    pub fn rollback_last_for_test(&self) -> RpcResult {
        self.service.rollback_last_from_host_tty()
    }

    #[cfg(feature = "test-hooks")]
    pub fn set_verify_timeout_for_test(&self, timeout: Duration) {
        self.service.activations.set_verify_timeout(timeout);
    }

    #[cfg(feature = "test-hooks")]
    pub async fn shutdown_cdp_for_test(&self) {
        self.service.cdp.shutdown().await;
    }
}

pub fn start_shared(
    ctx: DevContext,
    host_platform: &'static str,
    public: Option<std::path::PathBuf>,
) -> Result<Arc<SharedDevTools>> {
    let obs = Arc::new(Mutex::new(Observations::new(
        Ulid::new().to_string(),
        ctx.registry.method_names(),
    )));
    let previews = Arc::new(preview::PreviewHub::default());
    let (server, service) = start_inner(ctx, host_platform, obs.clone(), previews.clone(), public)?;
    Ok(Arc::new(SharedDevTools {
        obs,
        previews,
        service,
        _server: server,
    }))
}

fn start_inner(
    ctx: DevContext,
    host_platform: &'static str,
    obs: Arc<Mutex<Observations>>,
    previews: Arc<preview::PreviewHub>,
    public: Option<std::path::PathBuf>,
) -> Result<(Server, Arc<Service>)> {
    let id = obs.lock().unwrap().instance_id().to_owned();
    let (listener, endpoint) = ipc::listen(&ipc::runtime_dir(true)?, &id)?;
    let cdp = Arc::new(cdp::CdpManager::default());
    let telemetry_store = Arc::new(telemetry::TelemetryStore::load_or_new(&ctx.state_dir));
    let service = Arc::new(Service {
        id,
        host_platform,
        ctx,
        public: Mutex::new(public),
        obs,
        previews: previews.clone(),
        cdp: cdp.clone(),
        verifies: verify::VerifyStore::default(),
        activations: activation::ActivationHub::default(),
        web_mods: Mutex::new(None),
        web_runtime: Mutex::new(None),
        web_addr: Mutex::new(None),
        preview_worker: Mutex::new(None),
        desktop_mods: Mutex::new(None),
        control: Mutex::default(),
        telemetry: telemetry_store,
    });
    if io::stdin().is_terminal() && io::stderr().is_terminal() {
        let weak = Arc::downgrade(&service);
        let rt_handle = tokio::runtime::Handle::current();
        std::thread::Builder::new()
            .name("devtools-confirm".into())
            .spawn(move || {
                for line in io::stdin().lines().map_while(Result::ok) {
                    let Some(service) = weak.upgrade() else { break };
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    match parts.as_slice() {
                        ["revoke"] => {
                            service.revoke_all_grants();
                            service.activations.clear_pending();
                            service.previews.close_all();
                            service.shutdown_preview_worker();
                            let cdp = service.cdp.clone();
                            rt_handle.spawn(async move {
                                cdp.shutdown().await;
                            });
                            service.ctx.notify_state_changed();
                            eprintln!("[devtools] 已撤销所有人类配对与 Agent 会话授权");
                        }
                        ["grant-agent", session_id, view_id, block_id, scope] => {
                            match service
                                .grant_agent_session(session_id, view_id, block_id, scope, None)
                            {
                                Ok(handle) => eprintln!(
                                    "[devtools] 已为 Agent 会话 {session_id} 签发独立短期授权（view={view_id} block={block_id} scope={scope}，请通过 {}={} 传递给 ewe dev mcp）",
                                    ipc::AGENT_HANDLE_ENV,
                                    handle.handle_path.display()
                                ),
                                Err(err) => eprintln!("[devtools] 签发 Agent 会话授权失败：{err}"),
                            }
                        }
                        ["revoke-agent", session_id] => {
                            if service.revoke_agent_session(session_id) {
                                eprintln!("[devtools] 已撤销 Agent 会话 {session_id} 的授权");
                            } else {
                                eprintln!("[devtools] 未找到 Agent 会话 {session_id} 的有效授权");
                            }
                        }
                        ["review", "close"] => {
                            if service.close_desktop_review_window() {
                                eprintln!("[devtools] 已关闭桌面预览审阅弹窗");
                            }
                        }
                        ["review", preview_id] => {
                            match service.open_desktop_review_window(preview_id) {
                                Ok(win) => eprintln!(
                                    "[devtools] 已打开桌面预览审阅弹窗：{} ({})",
                                    win.mod_key, win.revision
                                ),
                                Err(err) => eprintln!("[devtools] 打开桌面预览审阅弹窗失败：{err}"),
                            }
                        }
                        [action @ ("allow" | "deny"), code] => {
                            let mut control = service.control.lock().unwrap();
                            if control.pending.as_ref().is_some_and(|p| p.code == *code) {
                                let pending = control.pending.take().unwrap();
                                let _ = pending.tx.send(*action == "allow");
                            }
                        }
                        ["activate", code]
                            if service.activations.pending_code().as_deref() == Some(*code) =>
                        {
                            let svc = service.clone();
                            let code = (*code).to_owned();
                            rt_handle.spawn(async move {
                                match svc.confirm_activation_from_host_tty(&code).await {
                                    Ok(res) => eprintln!(
                                        "[devtools] 启用完成：Mod={} 布局={}（输入 `rollback` 可撤销）",
                                        res["modKey"], res["layoutName"]
                                    ),
                                    Err(err) => eprintln!(
                                        "[devtools] 启用未完成（{err}），已按安全策略回退或保留现场"
                                    ),
                                }
                            });
                        }
                        ["reject", code] => {
                            if service.reject_activation_from_host_tty(code) {
                                eprintln!("[devtools] 已拒绝启用请求 {code}");
                            }
                        }
                        ["rollback"] => match service.rollback_last_from_host_tty() {
                            Ok(res) => eprintln!(
                                "[devtools] 已撤销启用：Mod={} 布局={} switchedBack={}",
                                res["modKey"], res["layoutName"], res["switchedBack"]
                            ),
                            Err(err) => eprintln!("[devtools] 撤销失败：{err}"),
                        },
                        _ => {}
                    }
                }
            })?;
    }
    let server_service = service.clone();
    let task = tokio::spawn(run_ipc_accept_loop(
        listener,
        ACCEPT_ERROR_INITIAL_BACKOFF,
        ACCEPT_ERROR_MAX_BACKOFF,
        move |stream| {
            ipc::check_peer(&stream).ok()?;
            let service = server_service.clone();
            Some(async move {
                let _ = service.handle(Connection::new(stream)).await;
            })
        },
    ));
    Ok((
        Server {
            _endpoint: endpoint,
            service: service.clone(),
            previews,
            cdp,
            task,
        },
        service,
    ))
}

pub(crate) type RpcResult = Result<Value, &'static str>;

impl Service {
    async fn handle(self: Arc<Self>, mut stream: Connection) -> Result<()> {
        let mut greeted = false;
        let mut auth = None;
        loop {
            let req = timeout(Duration::from_secs(5), ipc::read(&mut stream)).await??;
            let id = &req["id"];
            let p = &req["params"];
            let method = req["method"].as_str().unwrap_or_default();
            ensure!(req["jsonrpc"] == "2.0" && (id.is_string() || id.is_number()) && p.is_object());
            let view = p["viewId"].as_str().unwrap_or_default();
            let started = Instant::now();
            let result = if method == "dev.hello" {
                greeted = p["protocol"] == 1 && p["instanceId"] == self.id;
                if greeted {
                    let (views, targets) = {
                        let obs = self.obs.lock().unwrap();
                        (obs.views(), obs.view_targets())
                    };
                    let has_web = self.has_web();
                    let platform = if self.host_platform == "web" {
                        "web"
                    } else if has_web {
                        "desktop+web"
                    } else {
                        self.host_platform
                    };
                    let scopes = if self.ctx.dev_defaults || (!has_web && !self.has_web_preview()) {
                        vec!["inspect"]
                    } else {
                        vec!["inspect", "draft", "preview", "capture"]
                    };
                    Ok(
                        json!({"protocol":1,"instanceId":self.id,"platform":platform,"views":views,"targets":targets,"scopes":scopes,
                        "mode":if self.ctx.dev_defaults {"defaults"} else {"user"}}),
                    )
                } else {
                    Err("unsupported")
                }
            } else if !greeted {
                Err("denied")
            } else if !self.obs.lock().unwrap().connected(view) {
                Err("target_unavailable")
            } else if method == "dev.pair" {
                self.pair(&mut stream, view, p).await
            } else if drafts::METHODS.contains(&method) {
                if !self.supports_draft_and_preview(view) {
                    Err("unsupported")
                } else {
                    let service = self.clone();
                    let request = req.clone();
                    let token = auth.clone();
                    tokio::task::spawn_blocking(move || {
                        let p = &request["params"];
                        service.draft(
                            p["viewId"].as_str().unwrap_or_default(),
                            token.as_deref(),
                            request["method"].as_str().unwrap_or_default(),
                            p,
                        )
                    })
                    .await
                    .unwrap_or(Err("recovery_required"))
                }
            } else if preview::METHODS.contains(&method) {
                if method != "dev.preview.worktree" && !self.supports_draft_and_preview(view) {
                    Err("unsupported")
                } else if method == "dev.preview.worktree" && !self.has_web_preview() {
                    Err("unsupported")
                } else {
                    let service = self.clone();
                    let request = req.clone();
                    let token = auth.clone();
                    tokio::task::spawn_blocking(move || {
                        let p = &request["params"];
                        service.preview(
                            p["viewId"].as_str().unwrap_or_default(),
                            token.as_deref(),
                            request["method"].as_str().unwrap_or_default(),
                            p,
                        )
                    })
                    .await
                    .unwrap_or(Err("recovery_required"))
                }
            } else if verify::METHODS.contains(&method) {
                if method == "dev.artifact.read" && self.ctx.dev_defaults {
                    self.ui_or_verify(view, auth.as_deref(), method, p).await
                } else if !self.supports_draft_and_preview(view) {
                    Err("unsupported")
                } else {
                    self.ui_or_verify(view, auth.as_deref(), method, p).await
                }
            } else if workbench::METHODS.contains(&method) {
                self.workbench_check(view, auth.as_deref(), p).await
            } else if activation::METHODS.contains(&method) {
                if !self.supports_activation(view) {
                    Err("unsupported")
                } else {
                    let service = self.clone();
                    let request = req.clone();
                    let token = auth.clone();
                    tokio::task::spawn_blocking(move || {
                        let p = &request["params"];
                        service.activation(
                            p["viewId"].as_str().unwrap_or_default(),
                            token.as_deref(),
                            request["method"].as_str().unwrap_or_default(),
                            p,
                        )
                    })
                    .await
                    .unwrap_or(Err("recovery_required"))
                }
            } else {
                if method == "dev.auth" {
                    auth = p["token"].as_str().map(str::to_owned);
                }
                self.authorized(method, view, auth.as_deref(), p)
            };
            let duration_ms = started.elapsed().as_millis() as u64;
            if greeted {
                self.telemetry.record(
                    method,
                    result.is_ok(),
                    result.as_ref().err().copied(),
                    duration_ms,
                );
            }
            let reply = match result {
                Ok(data) => json!({"jsonrpc":"2.0","id":id,"result":data}),
                Err(kind) => {
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32001,"message":kind,"data":{"kind":kind}}})
                }
            };
            timeout(Duration::from_secs(5), ipc::write(&mut stream, &reply)).await??;
        }
    }

    pub(crate) fn web_addr(&self) -> Option<std::net::SocketAddr> {
        *self.web_addr.lock().unwrap()
    }

    pub(crate) fn preview_worker(&self) -> Option<Arc<preview_worker::PreviewWorkerManager>> {
        self.preview_worker.lock().unwrap().clone()
    }

    pub(crate) fn shutdown_preview_worker(&self) {
        if let Some(worker) = self.preview_worker() {
            worker.shutdown_sync();
        }
    }

    pub(crate) fn shutdown_preview_worker_if_idle(&self) {
        if !self.previews.has_active_previews() && self.previews.desktop_review_window().is_none() {
            self.shutdown_preview_worker();
        }
    }

    pub(crate) fn web_runtime(&self) -> Option<Arc<dyn WebRuntimeHook>> {
        self.web_runtime.lock().unwrap().clone()
    }

    pub(crate) fn is_web_runtime_ready(&self) -> bool {
        let Some(runtime) = self.web_runtime() else {
            return false;
        };
        let public = self.public.lock().unwrap().clone();
        runtime.is_ready(&self.ctx.cache_dir, public.as_deref())
    }

    fn has_web(&self) -> bool {
        self.host_platform == "web"
            || self.web_mods.lock().unwrap().is_some()
            || self.web_addr.lock().unwrap().is_some()
    }

    pub(crate) fn has_web_preview(&self) -> bool {
        self.web_addr.lock().unwrap().is_some() || self.preview_worker.lock().unwrap().is_some()
    }

    fn has_desktop_mods(&self) -> bool {
        self.desktop_mods.lock().unwrap().is_some()
    }

    fn supports_draft_and_preview(&self, view: &str) -> bool {
        self.is_web_view(view) || self.has_web_preview()
    }

    fn supports_activation(&self, view: &str) -> bool {
        !self.ctx.dev_defaults
            && (self.is_web_view(view) || (self.has_web_preview() && self.has_desktop_mods()))
    }

    pub(crate) fn view_platform(&self, view: &str) -> String {
        self.obs
            .lock()
            .unwrap()
            .view_platform(view)
            .unwrap_or(self.host_platform)
            .to_owned()
    }

    pub(crate) fn is_web_view(&self, view: &str) -> bool {
        self.obs.lock().unwrap().view_platform(view) == Some("web")
    }

    fn has_trusted_host_ui(&self) -> bool {
        let Some(last_poll) = self.control.lock().unwrap().last_host_shell_poll else {
            return false;
        };
        let obs = self.obs.lock().unwrap();
        let views = obs.views();
        let has_native_desktop = views
            .iter()
            .any(|v| matches!(obs.view_platform(v), Some("macos" | "windows")));
        if has_native_desktop {
            return true;
        }
        let has_web_view = views.iter().any(|v| obs.view_platform(v) == Some("web"));
        has_web_view && last_poll.elapsed() <= WEB_SHELL_APPROVAL_FRESHNESS
    }

    async fn pair(&self, stream: &mut Connection, view: &str, p: &Value) -> RpcResult {
        struct PendingPairCleanup<'a> {
            service: &'a Service,
            code: String,
        }

        impl Drop for PendingPairCleanup<'_> {
            fn drop(&mut self) {
                let cleared = {
                    let mut ctl = self
                        .service
                        .control
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if ctl.pending.as_ref().is_some_and(|p| p.code == self.code) {
                        ctl.pending = None;
                        true
                    } else {
                        false
                    }
                };
                if cleared {
                    self.service.ctx.notify_state_changed();
                }
            }
        }

        let block = p["blockId"].as_str().ok_or("denied")?;
        let scope = p["scope"].as_str().ok_or("invalid_params")?;
        let view_platform = self.view_platform(view);
        let can_draft_preview = self.supports_draft_and_preview(view);
        if !can_draft_preview && scope != "inspect" {
            return Err("unsupported");
        }
        let draft = can_draft_preview
            && !self.ctx.dev_defaults
            && matches!(
                scope,
                "inspect,draft" | "inspect,draft,preview" | "inspect,draft,preview,capture"
            )
            && (block == drafts::SLOT || block == "panel-toolbox");
        let preview = draft
            && matches!(
                scope,
                "inspect,draft,preview" | "inspect,draft,preview,capture"
            );
        let capture = preview && scope == "inspect,draft,preview,capture";
        let has_tty = io::stdin().is_terminal() && io::stderr().is_terminal();
        if (!draft && scope != "inspect")
            || !(has_tty || self.has_trusted_host_ui())
            || block.len() > 128
            || !block
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        {
            return Err("denied");
        }
        if block_path(&self.ctx.shell.lock().unwrap().effective_layout().root, block).is_none() {
            return Err("target_unavailable");
        }
        let code = Ulid::new().to_string()[18..].to_string();
        let (tx, rx) = oneshot::channel();
        let scope_label = if capture {
            "inspect,draft,preview,capture"
        } else if preview {
            "inspect,draft,preview"
        } else if draft {
            "inspect,draft"
        } else {
            "inspect"
        };
        let generation = {
            let mut ctl = self.control.lock().unwrap();
            if ctl.pending.as_ref().is_some_and(|p| !p.tx.is_closed())
                || ctl
                    .last_request
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
            {
                return Err("busy");
            }
            ctl.last_request = Some(Instant::now());
            ctl.pending = Some(PendingPair {
                code: code.clone(),
                view_id: view.to_owned(),
                block_id: block.to_owned(),
                scope: scope_label.to_owned(),
                tx,
            });
            ctl.revocations
        };
        let _pending_cleanup = PendingPairCleanup {
            service: self,
            code: code.clone(),
        };
        self.ctx.notify_state_changed();
        ipc::write(
            stream,
            &json!({"jsonrpc":"2.0","method":"dev.pair.pending","params":{"code":code}}),
        )
        .await
        .map_err(|_| "denied")?;
        if has_tty {
            eprintln!(
                "[devtools] {} / {} {view} / {block}：允许本机 CLI {access}（含路径，30 分钟）？核对校验码后输入 allow {code} 或 deny {code}；输入 revoke 撤销全部。",
                self.id,
                view_platform,
                access = if capture {
                    "只读检查、隔离草稿、隔离预览及预览裁剪截图（不接触生产业务，不发布）"
                } else if preview {
                    "只读检查、隔离草稿及隔离预览（不接触生产业务，不发布）"
                } else if draft {
                    "只读检查及创建、构建、删除隔离草稿（不发布）"
                } else {
                    "只读检查"
                }
            );
        } else {
            log::info!(
                "[devtools] {} / {} {view} / {block}：收到配对请求（校验码 {code}），等待受信任宿主界面审批",
                self.id,
                view_platform
            );
        }
        if !timeout(PAIR_TIMEOUT, rx)
            .await
            .map_err(|_| "timeout")?
            .unwrap_or(false)
        {
            return Err("denied");
        }
        let views = self.obs.lock().unwrap().views();
        if !views.iter().any(|id| id == view) {
            return Err("target_unavailable");
        }
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| "denied")?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let mut ctl = self.control.lock().unwrap();
        if ctl.revocations != generation {
            return Err("denied");
        }
        ctl.grants
            .retain(|v, g| views.contains(v) && g.expires > Instant::now());
        self.previews.close_for_view(view);
        ctl.grants.insert(
            view.into(),
            Grant {
                token: token.clone(),
                block: block.into(),
                preview,
                capture,
                workspace: draft.then(Default::default),
                expires: Instant::now() + TTL,
            },
        );
        Ok(
            json!({"token":token,"viewId":view,"blockId":block,"scope":scope,"expiresIn":TTL.as_secs()}),
        )
    }

    fn authorized(&self, method: &str, view: &str, token: Option<&str>, p: &Value) -> RpcResult {
        let (block, draft, preview, capture) = {
            let mut ctl = self.control.lock().unwrap();
            let g = ctl.grant(view, token, Instant::now())?;
            if method == "dev.unpair" {
                ctl.revocations += 1;
                let revoked_agent_session = ctl
                    .agent_grants
                    .iter()
                    .find(|(_, ag)| ag.view_id == view && Some(ag.grant.token.as_str()) == token)
                    .map(|(sid, _)| sid.clone());
                if let Some(session_id) = revoked_agent_session {
                    ctl.agent_grants.remove(&session_id);
                    drop(ctl);
                    self.ctx
                        .agents
                        .lock()
                        .unwrap()
                        .clear_dev_session_context(&session_id);
                } else {
                    ctl.grants.remove(view);
                    drop(ctl);
                    self.previews.close_for_view(view);
                }
                return Ok(json!({"revoked":true}));
            }
            if method == "dev.auth" {
                let scope = if g.capture {
                    "inspect,draft,preview,capture"
                } else if g.preview {
                    "inspect,draft,preview"
                } else if g.workspace.is_some() {
                    "inspect,draft"
                } else {
                    "inspect"
                };
                return Ok(json!({"scope":scope}));
            }
            (g.block.clone(), g.workspace.is_some(), g.preview, g.capture)
        };
        if !METHODS.contains(&method) {
            return Err("unsupported");
        }
        if method == "dev.telemetry.summary" {
            let limit = p
                .get("limit")
                .map(|v| v.as_u64().ok_or("invalid_params"))
                .transpose()?
                .unwrap_or(30) as usize;
            return Ok(self.telemetry.summary(limit));
        }
        if p.get("blockId").is_some_and(|b| {
            b != &block
                && !(method == "dev.draft.create"
                    && block == "panel-toolbox"
                    && b == drafts::SLOT)
        }) {
            return Err("denied");
        }
        let (name, key, authored, effective, layout_error) = {
            let shell = self.ctx.shell.lock().unwrap();
            let (key, effective) =
                block_path(&shell.effective_layout().root, &block).ok_or("target_unavailable")?;
            let authored = block_path(&shell.active_layout().root, &block)
                .map(|(_, path)| path)
                .unwrap_or_else(|| effective.clone());
            (
                shell.active_layout_name.clone(),
                key,
                authored,
                effective,
                shell.last_error.is_some(),
            )
        };
        if p.get("modKey").is_some_and(|m| m != &key) {
            return Err("denied");
        }
        let mut item = {
            let obs = self.obs.lock().unwrap();
            if !obs.connected(view) {
                return Err("target_unavailable");
            }
            if matches!(method, "dev.diagnostics.list" | "dev.events.subscribe") {
                let since = p
                    .get("since")
                    .map_or(Some(0), Value::as_u64)
                    .ok_or("invalid_params")?;
                return Ok(if method == "dev.events.subscribe" {
                    obs.events(view, &block, &key, since)
                } else {
                    obs.diagnostics(view, &block, &key, since)
                });
            }
            obs.inspect(view, &block, &key)
        };
        let view_platform = self.view_platform(view);
        let is_web = view_platform == "web";
        let ctx = &self.ctx;
        let absolute = |path: &std::path::Path| std::path::absolute(path).ok();
        let sdk = absolute(&ctx.config_dir.join("ewe.d.ts"));
        let (source, dir) = match key.strip_prefix("frame/") {
            Some(screen) => ("frame", ctx.user_frame_dir.join(screen)),
            None => ("user", ctx.user_mods_dir.join(&key)),
        };
        item["source"] = json!(if ctx.dev_defaults { "defaults" } else { source });
        item["path"] = json!(absolute(&dir));
        let layout = json!({"name":name,"authored":authored,"effective":effective,"rendered":item["instance"],"hasError":layout_error});
        Ok(match method {
            "dev.capabilities" => {
                if !is_web {
                    if !self.has_web_preview() || ctx.dev_defaults {
                        return Ok(json!({
                            "platform": view_platform,
                            "methods": METHODS,
                            "granted": ["inspect"],
                            "blockId": block,
                            "sdk": sdk,
                            "registeredHostMethods": ctx.registry.method_names(),
                            "modules": ctx.registry.module_names(),
                            "unsupported": ["draft", "preview", "ui", "capture", "verify", "activation"],
                        }));
                    }
                    let granted = if capture {
                        vec!["inspect", "draft", "preview", "capture"]
                    } else if preview {
                        vec!["inspect", "draft", "preview"]
                    } else if draft {
                        vec!["inspect", "draft"]
                    } else {
                        vec!["inspect"]
                    };
                    let has_browser = self.cdp.browser_path().is_some();
                    let has_activation = self.supports_activation(view);
                    let mut unsupported: Vec<&str> = vec!["ui"];
                    if !has_browser {
                        unsupported.push("capture");
                        unsupported.push("verify");
                    }
                    if !has_activation {
                        unsupported.push("activation");
                    }
                    let headless_verify_methods: &[&str] = &[
                        "dev.ui.capture",
                        "dev.artifact.read",
                        "dev.verify.run",
                        "dev.verify.status",
                    ];
                    let mut methods = [
                        METHODS,
                        drafts::METHODS,
                        preview::METHODS,
                        headless_verify_methods,
                    ]
                    .concat();
                    if has_activation {
                        methods.extend_from_slice(activation::METHODS);
                    }
                    return Ok(json!({
                        "platform": view_platform,
                        "previewMode": "headless",
                        "methods": methods,
                        "granted": granted,
                        "blockId": block,
                        "scenario": ewe_shell::draft::SCENARIO,
                        "draftBlock": drafts::SLOT,
                        "skill": drafts::PRIMARY_SKILL,
                        "skills": drafts::skill_names(),
                        "fixtures": ["two-sessions", "three-sessions", "empty-sessions", "theme-light", "theme-dark"],
                        "sdk": sdk,
                        "registeredHostMethods": ctx.registry.method_names(),
                        "modules": ctx.registry.module_names(),
                        "unsupported": unsupported,
                    }));
                }
                if ctx.dev_defaults {
                    let has_workbench_cdp = self.cdp.browser_path().is_some()
                        && self.web_addr().is_some_and(|a| a.ip().is_loopback());
                    let mut methods: Vec<&str> = METHODS.to_vec();
                    let mut unsupported = vec!["draft", "preview", "capture", "verify", "activation"];
                    if has_workbench_cdp {
                        methods.extend_from_slice(workbench::METHODS);
                        methods.push("dev.artifact.read");
                    } else {
                        unsupported.push("workbench");
                    }
                    return Ok(
                        json!({"platform":"web","mode":"defaults","methods":methods,"granted":["inspect"],
                        "blockId":block,"sdk":sdk,"registeredHostMethods":ctx.registry.method_names(),"modules":ctx.registry.module_names(),
                        "unsupported":unsupported}),
                    );
                }
                let granted = if capture {
                    vec!["inspect", "draft", "preview", "capture"]
                } else if preview {
                    vec!["inspect", "draft", "preview"]
                } else if draft {
                    vec!["inspect", "draft"]
                } else {
                    vec!["inspect"]
                };
                let unsupported: Vec<&str> = if self.cdp.browser_path().is_some() {
                    Vec::new()
                } else {
                    vec!["capture"]
                };
                json!({"platform":"web","methods":([METHODS,drafts::METHODS,preview::METHODS,verify::METHODS,activation::METHODS].concat()),"granted":granted,"blockId":block,
                "scenario":ewe_shell::draft::SCENARIO,"draftBlock":drafts::SLOT,"skill":drafts::PRIMARY_SKILL,"skills":drafts::skill_names(),
                "fixtures":["two-sessions","three-sessions","empty-sessions","theme-light","theme-dark"],
                "sdk":sdk,"registeredHostMethods":ctx.registry.method_names(),"modules":ctx.registry.module_names(),
                "unsupported":unsupported})
            }
            "dev.layout.tree" => layout,
            "dev.mod.list" => json!({"items":[item]}),
            "dev.mod.inspect" => item,
            _ => {
                json!({"instanceId":self.id,"viewId":view,"platform":view_platform,"version":env!("CARGO_PKG_VERSION"),
                "paths":{"config":absolute(&ctx.config_dir),"data":absolute(&ctx.data_dir),"state":absolute(&ctx.state_dir),
                    "cache":absolute(&ctx.cache_dir),"mods":absolute(&ctx.user_mods_dir),"frame":absolute(&ctx.user_frame_dir),"sdk":sdk},
                "layout":layout,"blockId":block,"mod":item})
            }
        })
    }

    fn ensure_host_skill_file(&self) -> Result<std::path::PathBuf> {
        let skills_root = drafts::files::private_root(&self.ctx.state_dir, "skills")?;
        let mut primary_path = None;
        for (name, content) in drafts::SKILLS {
            let skill_dir = skills_root.join(name);
            if !skill_dir.exists() {
                drafts::files::mkdir(&skill_dir)?;
            }
            let skill_path = skill_dir.join("SKILL.md");
            let needs_write = match std::fs::read(&skill_path) {
                Ok(existing) => existing != *content,
                Err(_) => true,
            };
            if needs_write {
                if skill_path.exists() {
                    #[cfg(windows)]
                    let _ = ipc::win::remove_readonly_file(&skill_path);
                    #[cfg(unix)]
                    let _ = std::fs::remove_file(&skill_path);
                }
                drafts::files::write_new(&skill_path, content, false)?;
            }
            if *name == drafts::PRIMARY_SKILL {
                primary_path = Some(std::path::absolute(&skill_path).unwrap_or(skill_path));
            }
        }
        primary_path.ok_or_else(|| anyhow::anyhow!("primary skill missing"))
    }

    fn resolve_readable_sdk_path(&self) -> Result<std::path::PathBuf> {
        let candidate = self.ctx.config_dir.join("ewe.d.ts");
        if candidate.is_file() {
            return Ok(std::path::absolute(&candidate).unwrap_or(candidate));
        }
        let sdk_dir = drafts::files::private_root(&self.ctx.state_dir, "sdk")?;
        let fallback = sdk_dir.join("ewe.d.ts");
        let expected = ewe_shell::mods::sdk::ewe_type_declarations();
        let needs_write = match std::fs::read(&fallback) {
            Ok(existing) => existing != expected.as_bytes(),
            Err(_) => true,
        };
        if needs_write {
            if fallback.exists() {
                #[cfg(windows)]
                let _ = ipc::win::remove_readonly_file(&fallback);
                #[cfg(unix)]
                let _ = std::fs::remove_file(&fallback);
            }
            drafts::files::write_new(&fallback, expected.as_bytes(), false)?;
        }
        Ok(std::path::absolute(&fallback).unwrap_or(fallback))
    }

    pub(crate) fn grant_agent_session(
        &self,
        session_id: &str,
        view_id: &str,
        block_id: &str,
        scope: &str,
        runtime_dir_override: Option<&std::path::Path>,
    ) -> Result<AgentSessionHandle> {
        ensure!(
            !session_id.is_empty()
                && session_id.len() <= 128
                && session_id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.:".contains(&c)),
            "invalid Agent session ID"
        );
        ensure!(
            !block_id.is_empty()
                && block_id.len() <= 128
                && block_id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
            "invalid block ID"
        );
        ensure!(
            self.obs.lock().unwrap().connected(view_id),
            "target view is not connected: {view_id}"
        );
        ensure!(
            block_path(
                &self.ctx.shell.lock().unwrap().effective_layout().root,
                block_id
            )
            .is_some(),
            "target block not found in effective layout: {block_id}"
        );
        let can_draft_preview = self.supports_draft_and_preview(view_id);
        ensure!(
            can_draft_preview || scope == "inspect",
            "scope {scope} is unsupported for view {view_id}"
        );
        let draft = can_draft_preview
            && !self.ctx.dev_defaults
            && matches!(
                scope,
                "inspect,draft" | "inspect,draft,preview" | "inspect,draft,preview,capture"
            )
            && (block_id == drafts::SLOT || block_id == "panel-toolbox");
        let preview = draft
            && matches!(
                scope,
                "inspect,draft,preview" | "inspect,draft,preview,capture"
            );
        let capture = preview && scope == "inspect,draft,preview,capture";
        ensure!(
            draft || scope == "inspect",
            "invalid or unauthorized scope {scope} for block {block_id}"
        );

        let skill_path = self.ensure_host_skill_file()?;
        let sdk_path = self.resolve_readable_sdk_path()?;
        let grant_id = Ulid::new().to_string();
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("random fill failed: {e}"))?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();

        let dir = match runtime_dir_override {
            Some(d) => ipc::prepare(d.to_path_buf(), true)?,
            None => ipc::runtime_dir(true)?,
        };
        let handle_payload = json!({
            "version": 1,
            "grantId": grant_id,
            "sessionId": session_id,
            "instanceId": self.id,
            "viewId": view_id,
            "blockId": block_id,
            "scope": scope,
            "token": token,
        });
        let handle_path = ipc::save_agent_handle(&dir, &grant_id, &handle_payload)?;

        {
            let mut ctl = self.control.lock().unwrap();
            let views = self.obs.lock().unwrap().views();
            let now = Instant::now();
            ctl.agent_grants
                .retain(|_, ag| views.contains(&ag.view_id) && ag.grant.expires > now);
            ctl.agent_grants.insert(
                session_id.to_owned(),
                AgentGrant {
                    view_id: view_id.to_owned(),
                    handle_path: handle_path.clone(),
                    grant: Grant {
                        token,
                        block: block_id.to_owned(),
                        preview,
                        capture,
                        workspace: draft.then(Default::default),
                        expires: now + TTL,
                    },
                },
            );
        }

        self.ctx.agents.lock().unwrap().set_dev_session_context(
            session_id,
            ewe_core::agent::DevSessionPromptContext {
                instance_id: self.id.clone(),
                view_id: view_id.to_owned(),
                block_id: block_id.to_owned(),
                scope: scope.to_owned(),
                sdk_path: sdk_path.clone(),
                skill_path: skill_path.clone(),
                handle_path: Some(handle_path.clone()),
            },
        );

        Ok(AgentSessionHandle {
            grant_id,
            session_id: session_id.to_owned(),
            instance_id: self.id.clone(),
            view_id: view_id.to_owned(),
            block_id: block_id.to_owned(),
            scope: scope.to_owned(),
            handle_path,
            sdk_path,
            skill_path,
            expires_in_secs: TTL.as_secs(),
        })
    }

    pub(crate) fn revoke_agent_session(&self, session_id: &str) -> bool {
        let removed = {
            let mut ctl = self.control.lock().unwrap();
            let removed = ctl.agent_grants.remove(session_id).is_some();
            if removed {
                ctl.revocations += 1;
            }
            removed
        };
        self.ctx
            .agents
            .lock()
            .unwrap()
            .clear_dev_session_context(session_id);
        removed
    }

    pub(crate) fn revoke_all_grants(&self) {
        {
            let mut ctl = self.control.lock().unwrap();
            ctl.revocations += 1;
            ctl.grants.clear();
            ctl.agent_grants.clear();
            ctl.pending = None;
        }
        self.ctx
            .agents
            .lock()
            .unwrap()
            .clear_all_dev_session_contexts();
    }

    pub(crate) fn open_desktop_review_window(
        &self,
        preview_id: &str,
    ) -> Result<preview::DesktopReviewWindow> {
        ensure!(self.has_web_preview(), "未启用本机 Web 预览服务");
        if let Some(addr) = self.web_addr() {
            ensure!(addr.ip().is_loopback(), "预览审阅弹窗仅允许 loopback 地址");
        }
        ensure!(
            self.is_web_runtime_ready(),
            "Web NSH 运行时仍在构建中（runtime_not_ready）"
        );
        let (view_id, info) = self
            .previews
            .preview_info_any_view(preview_id)
            .ok_or_else(|| anyhow::anyhow!("未找到活跃预览 {preview_id}"))?;
        let workspace = self
            .control
            .lock()
            .unwrap()
            .workspace_for_view(&view_id, Instant::now())
            .ok_or_else(|| anyhow::anyhow!("视图 {view_id} 没有有效的开发授权"))?;
        let candidate =
            drafts::load_checked_candidate(self, &workspace, &info.draft_id, &info.revision)
                .map_err(|kind| anyhow::anyhow!("候选产物不可用（{kind}）"))?;
        let mut payload = preview::PreviewHub::build_standalone_payload(
            info.preview_id.clone(),
            candidate.mod_key.clone(),
            info.revision.clone(),
            info.load_id,
            candidate.declared_caps,
            candidate.js_code,
            &info.fixture,
            &info.theme_mode,
        )
        .map_err(|kind| anyhow::anyhow!("构造预览载荷失败（{kind}）"))?;
        payload.harness_code = candidate.harness_code;
        let (port, handle) = if let Some(addr) = self.web_addr() {
            let handle = self
                .previews
                .issue_standalone_ticket(payload)
                .map_err(|kind| anyhow::anyhow!("签发预览票据失败（{kind}）"))?;
            (addr.port(), handle)
        } else if let Some(worker) = self.preview_worker() {
            let public = self.public.lock().unwrap().clone();
            worker
                .issue_ticket_sync(&self.ctx.cache_dir, public.as_deref(), payload)
                .map_err(|kind| anyhow::anyhow!("启动独立预览子进程失败（{kind}）"))?
        } else {
            anyhow::bail!("未启用本机 Web 预览服务");
        };
        let url = format!(
            "http://127.0.0.1:{port}/__dev/preview.html?ticket={}",
            handle.ticket
        );
        let win = self.previews.open_desktop_review_window(
            info.preview_id,
            candidate.mod_key,
            info.revision,
            url,
            handle.ticket,
        );
        self.ctx.notify_state_changed();
        Ok(win)
    }

    pub(crate) fn close_desktop_review_window(&self) -> bool {
        if let Some(ticket) = self.previews.take_closed_desktop_review_ticket() {
            if let Some(worker) = self.preview_worker() {
                worker.revoke_ticket(&ticket);
            }
            self.shutdown_preview_worker_if_idle();
            self.ctx.notify_state_changed();
            true
        } else {
            false
        }
    }
}

#[test]
fn grants_expire_and_cannot_follow_a_different_view() {
    let now = Instant::now();
    let mut control = Control::default();
    control.grants.insert(
        "v".into(),
        Grant {
            token: "secret".into(),
            block: "slot".into(),
            preview: false,
            capture: false,
            workspace: None,
            expires: now + TTL,
        },
    );
    assert!(control.grant("v", Some("secret"), now).is_ok());
    assert!(control.grant("v", Some("secret"), now + TTL).is_err());
    assert!(control.grant("other", Some("secret"), now).is_err());
    assert!(control.grant("v", Some("wrong"), now).is_err());
    control.grants.clear();
    assert!(control.grant("v", Some("secret"), now).is_err());
}

#[cfg(test)]
struct TestWebRuntime;

#[cfg(test)]
impl WebRuntimeHook for TestWebRuntime {
    fn runtime_search_dirs(
        &self,
        cache_dir: &std::path::Path,
        public_dir: Option<&std::path::Path>,
    ) -> Vec<std::path::PathBuf> {
        let mut dirs = Vec::new();
        if let Some(d) = public_dir {
            dirs.push(d.join("nsh"));
        }
        dirs.push(cache_dir.join("nsh-web"));
        dirs
    }

    fn browser_js_files(&self) -> &'static [&'static str] {
        &["host.js"]
    }

    fn is_ready(&self, cache_dir: &std::path::Path, public_dir: Option<&std::path::Path>) -> bool {
        self.runtime_search_dirs(cache_dir, public_dir)
            .iter()
            .any(|dir| {
                (dir.join("nsh.wasm").is_file() || dir.join("nsh.wasm.gz").is_file())
                    && dir.join("nsh.js").is_file()
                    && self
                        .browser_js_files()
                        .iter()
                        .all(|f| dir.join("browser").join(f).is_file())
            })
    }
}

#[test]
fn shared_service_reports_platform_capabilities_and_degrades_desktop_views() {
    use ewe_core::{agent::AgentManager, host::HostRegistry, snapshot::LiveSnapshotStore};
    use ewe_shell::{
        devtools::{Slot, State},
        engine::ShellEngine,
    };

    let root = std::env::temp_dir().join(format!("ewe-dev-m6-{}", Ulid::new()));
    let config_dir = root.join("config");
    let data_dir = root.join("data");
    let state_dir = root.join("state");
    let cache_dir = root.join("cache");
    let frame_dir = config_dir.join("frame");
    std::fs::create_dir_all(config_dir.join("layouts")).unwrap();
    std::fs::create_dir_all(config_dir.join("extensions")).unwrap();
    std::fs::create_dir_all(&frame_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(
        config_dir.join("layouts/main.json"),
        include_str!("../../../defaults/layouts/main.json"),
    )
    .unwrap();

    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let shell = Arc::new(Mutex::new(
        ShellEngine::load_from_paths(&config_dir, &state_dir, &frame_dir, snapshots).unwrap(),
    ));
    let (state_tx, _) = tokio::sync::broadcast::channel(8);
    let ctx = DevContext {
        shell,
        agents: Arc::new(Mutex::new(AgentManager::new())),
        registry: Arc::new(HostRegistry::new()),
        dev_defaults: false,
        config_dir: config_dir.clone(),
        data_dir,
        state_dir,
        cache_dir,
        user_mods_dir: config_dir.join("extensions"),
        user_frame_dir: frame_dir,
        state_tx,
    };

    let obs = Arc::new(Mutex::new(Observations::new(
        "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        vec![],
    )));
    {
        let mut o = obs.lock().unwrap();
        o.connect_with_platform("desk-view", "macos");
        o.connect("web-view");
        let rev = o.source("toolbox", "fp-mac");
        assert!(o.built("toolbox", &rev, "0.1.0"));
        o.receive(
            "desk-view",
            Slot::new(
                "desk-view".into(),
                "panel-toolbox".into(),
                "toolbox".into(),
                1,
                Some(rev.clone()),
                State::Loading,
                true,
                280.0,
                640.0,
            ),
        );
        assert!(o.confirm_mounted("desk-view", "panel-toolbox", "toolbox", 1, Some(&rev)));
    }

    let svc = Service {
        id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        host_platform: "macos",
        ctx,
        public: Mutex::new(None),
        obs,
        previews: Arc::new(preview::PreviewHub::default()),
        cdp: Arc::new(cdp::CdpManager::new(
            Some(std::path::PathBuf::from("/nonexistent-ewe-browser")),
            cdp::CdpTimeouts::default(),
        )),
        verifies: verify::VerifyStore::default(),
        activations: activation::ActivationHub::default(),
        web_mods: Mutex::new(None),
        web_runtime: Mutex::new(None),
        web_addr: Mutex::new(None),
        preview_worker: Mutex::new(None),
        desktop_mods: Mutex::new(None),
        control: Mutex::default(),
        telemetry: Arc::new(telemetry::TelemetryStore::ephemeral()),
    };
    {
        let mut ctl = svc.control.lock().unwrap();
        ctl.grants.insert(
            "desk-view".into(),
            Grant {
                token: "tok-desk".into(),
                block: "panel-toolbox".into(),
                preview: false,
                capture: false,
                workspace: None,
                expires: Instant::now() + TTL,
            },
        );
        ctl.grants.insert(
            "web-view".into(),
            Grant {
                token: "tok-web".into(),
                block: "panel-toolbox".into(),
                preview: true,
                capture: false,
                workspace: Some(Default::default()),
                expires: Instant::now() + TTL,
            },
        );
    }

    // 桌面视图明确报告 macOS 平台、已确认挂载证据，并将未实现能力列在 unsupported 中
    let desk_caps = svc
        .authorized(
            "dev.capabilities",
            "desk-view",
            Some("tok-desk"),
            &json!({}),
        )
        .unwrap();
    assert_eq!(desk_caps["platform"], "macos");
    assert_eq!(desk_caps["methods"], json!(METHODS));
    assert_eq!(
        desk_caps["unsupported"],
        json!(["draft", "preview", "ui", "capture", "verify", "activation"])
    );
    let desk_inspect = svc
        .authorized("dev.inspect", "desk-view", Some("tok-desk"), &json!({}))
        .unwrap();
    assert_eq!(desk_inspect["platform"], "macos");
    assert_eq!(desk_inspect["mod"]["instance"]["state"], "mounted");
    assert_eq!(desk_inspect["mod"]["instance"]["visible"], true);
    assert!(!svc.is_web_view("desk-view"));

    // 同一个 Service 内的 Web 视图保持完整 M1-M5 能力
    let web_caps = svc
        .authorized("dev.capabilities", "web-view", Some("tok-web"), &json!({}))
        .unwrap();
    assert_eq!(web_caps["platform"], "web");
    assert_eq!(web_caps["unsupported"], json!(["capture"]));
    assert!(svc.is_web_view("web-view"));

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn capture_enforces_scope_writes_clipped_artifact_reads_chunks_and_cleans_on_close() {
    use base64::Engine as _;
    use ewe_core::{agent::AgentManager, host::HostRegistry, snapshot::LiveSnapshotStore};
    use ewe_shell::engine::ShellEngine;
    use futures_util::{SinkExt, StreamExt};
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;

    let root = std::env::temp_dir().join(format!("ewe-dev-a3-{}", Ulid::new()));
    let config_dir = root.join("config");
    let data_dir = root.join("data");
    let state_dir = root.join("state");
    let cache_dir = root.join("cache");
    let frame_dir = config_dir.join("frame");
    let nsh_dir = cache_dir.join("nsh-web");
    std::fs::create_dir_all(config_dir.join("layouts")).unwrap();
    std::fs::create_dir_all(config_dir.join("extensions")).unwrap();
    std::fs::create_dir_all(&frame_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(nsh_dir.join("browser")).unwrap();
    let defaults_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
    std::fs::write(
        config_dir.join("layouts/main.json"),
        include_str!("../../../defaults/layouts/main.json"),
    )
    .unwrap();
    ewe_shell::mods::sync::sync_shipped_extensions(
        &defaults_dir.join("extensions"),
        &config_dir.join("extensions"),
    )
    .unwrap();
    ewe_shell::mods::sync::rebuild_frame_dir(&defaults_dir.join("frame"), &frame_dir).unwrap();
    std::fs::write(nsh_dir.join("nsh.wasm"), b"\0asm\x01\0\0\0").unwrap();
    std::fs::write(nsh_dir.join("nsh.js"), "export function createPlayer(){}").unwrap();
    for f in TestWebRuntime.browser_js_files() {
        std::fs::write(nsh_dir.join("browser").join(f), "").unwrap();
    }
    ewe_shell::mods::sdk::sync_sdk_declarations(&config_dir).unwrap();

    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let shell = Arc::new(Mutex::new(
        ShellEngine::load_from_paths(&config_dir, &state_dir, &frame_dir, snapshots).unwrap(),
    ));
    let (state_tx, _) = tokio::sync::broadcast::channel(8);
    let ctx = DevContext {
        shell,
        agents: Arc::new(Mutex::new(AgentManager::new())),
        registry: Arc::new(HostRegistry::new()),
        dev_defaults: false,
        config_dir: config_dir.clone(),
        data_dir,
        state_dir,
        cache_dir: cache_dir.clone(),
        user_mods_dir: config_dir.join("extensions"),
        user_frame_dir: frame_dir,
        state_tx,
    };

    // 构造模拟 CDP 服务与假浏览器可执行脚本
    let mut fake_png = Vec::new();
    fake_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    fake_png.extend_from_slice(&13u32.to_be_bytes());
    fake_png.extend_from_slice(b"IHDR");
    fake_png.extend_from_slice(&320u32.to_be_bytes());
    fake_png.extend_from_slice(&240u32.to_be_bytes());
    fake_png.extend_from_slice(b"mock-png-body-for-a3-chunked-read");
    let fake_png_b64 = base64::engine::general_purpose::STANDARD.encode(&fake_png);

    let cdp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cdp_port = cdp_listener.local_addr().unwrap().port();
    let ws_url = format!("ws://127.0.0.1:{cdp_port}/devtools/browser/a3");
    let fake_browser = root.join("mock-chrome");
    std::fs::write(
        &fake_browser,
        format!("#!/bin/sh\necho 'DevTools listening on {ws_url}' >&2\nsleep 30\n"),
    )
    .unwrap();
    std::fs::set_permissions(&fake_browser, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 构造最小 loopback HTTP 服务以消费 ticket 并投递 /__dev/preview.state
    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();

    let obs = Arc::new(Mutex::new(Observations::new(
        "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        vec![],
    )));
    obs.lock().unwrap().connect("web-1");
    let previews = Arc::new(preview::PreviewHub::default());
    let mut _view_rx = previews.register_view("web-1");

    let previews_http = previews.clone();
    let http_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = http_listener.accept().await {
            let previews = previews_http.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                let ticket = path.split("ticket=").nth(1).unwrap_or("");
                let resp = if method == "GET" && path.starts_with("/__dev/preview.html") {
                    if previews.take_standalone_html(ticket).is_some() {
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    } else {
                        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                } else if method == "GET" && path.starts_with("/__dev/preview.bundle.js") {
                    if previews.take_standalone_bundle(ticket).is_some() {
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                    } else {
                        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                } else if method == "POST" && path.starts_with("/__dev/preview.state") {
                    if previews.receive_standalone_state(ticket, "mounted".into(), None) {
                        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let seen_clip = Arc::new(Mutex::new(None::<Value>));
    let seen_clip_srv = seen_clip.clone();
    let cdp_task = tokio::spawn(async move {
        let (stream, _) = cdp_listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(txt))) = ws.next().await {
            let req: Value = serde_json::from_str(&txt).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();
            let sid = req["sessionId"].as_str().map(str::to_owned);
            match method {
                "Target.createBrowserContext" => {
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "result": {"browserContextId": "ctx-a3"}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "Target.createTarget" => {
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "result": {"targetId": "tgt-a3"}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "Target.attachToTarget" => {
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "result": {"sessionId": "sess-a3"}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "Page.navigate" => {
                    let url = req["params"]["url"].as_str().unwrap().to_owned();
                    let ticket = url.split("ticket=").nth(1).unwrap().to_owned();
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "sessionId": sid, "result": {"frameId": "f1"}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let _ = ws
                        .send(Message::Text(
                            json!({"sessionId": "sess-a3", "method": "Page.loadEventFired", "params": {"timestamp": 1.0}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    tokio::spawn(async move {
                        for req_raw in [
                            format!(
                                "GET /__dev/preview.html?ticket={ticket} HTTP/1.1\r\nHost: {http_addr}\r\nConnection: close\r\n\r\n"
                            ),
                            format!(
                                "GET /__dev/preview.bundle.js?ticket={ticket} HTTP/1.1\r\nHost: {http_addr}\r\nConnection: close\r\n\r\n"
                            ),
                            format!(
                                "POST /__dev/preview.state?ticket={ticket} HTTP/1.1\r\nHost: {http_addr}\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{{\"state\":\"mounted\"}}"
                            ),
                        ] {
                            let mut s = tokio::net::TcpStream::connect(http_addr).await.unwrap();
                            s.write_all(req_raw.as_bytes()).await.unwrap();
                            let mut sink = Vec::new();
                            let _ = s.read_to_end(&mut sink).await;
                        }
                    });
                }
                "Page.captureScreenshot" => {
                    *seen_clip_srv.lock().unwrap() = Some(req["params"]["clip"].clone());
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "sessionId": sid, "result": {"data": fake_png_b64}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                _ => {
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "sessionId": sid, "result": {}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
            }
        }
    });

    let cdp = Arc::new(cdp::CdpManager::new(
        Some(fake_browser),
        cdp::CdpTimeouts::default(),
    ));
    let svc = Arc::new(Service {
        id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        host_platform: "web",
        ctx,
        public: Mutex::new(None),
        obs,
        previews: previews.clone(),
        cdp: cdp.clone(),
        verifies: verify::VerifyStore::default(),
        activations: activation::ActivationHub::default(),
        web_mods: Mutex::new(None),
        web_runtime: Mutex::new(Some(Arc::new(TestWebRuntime))),
        web_addr: Mutex::new(Some(http_addr)),
        preview_worker: Mutex::new(None),
        desktop_mods: Mutex::new(None),
        control: Mutex::default(),
        telemetry: Arc::new(telemetry::TelemetryStore::ephemeral()),
    });
    let workspace = Arc::new(Mutex::new(drafts::Workspace::default()));
    {
        let mut ctl = svc.control.lock().unwrap();
        ctl.grants.insert(
            "web-1".into(),
            Grant {
                token: "tok-no-cap".into(),
                block: "panel-toolbox".into(),
                preview: true,
                capture: false,
                workspace: Some(workspace.clone()),
                expires: Instant::now() + TTL,
            },
        );
    }

    let created = svc
        .draft(
            "web-1",
            Some("tok-no-cap"),
            "dev.draft.create",
            &json!({"viewId":"web-1","modKey":"session-stats","blockId":"workspace-side","operationId":"op-create"}),
        )
        .unwrap();
    let draft_id = created["draftId"].as_str().unwrap().to_owned();
    let svc_check = svc.clone();
    let draft_id_check = draft_id.clone();
    let checked = tokio::task::spawn_blocking(move || {
        svc_check.draft(
            "web-1",
            Some("tok-no-cap"),
            "dev.build.check",
            &json!({"viewId":"web-1","draftId":draft_id_check,"operationId":"op-check"}),
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(checked["status"], "checked", "{checked}");
    let rev = checked["revision"].as_str().unwrap().to_owned();
    let opened = svc
        .preview(
            "web-1",
            Some("tok-no-cap"),
            "dev.preview.open",
            &json!({"viewId":"web-1","draftId":draft_id,"revision":rev,"operationId":"op-open"}),
        )
        .unwrap();
    let preview_id = opened["previewId"].as_str().unwrap().to_owned();
    assert!(previews.receive_receipt(
        "web-1",
        preview::PreviewReceipt {
            kind: "ewe:dev:preview:state".into(),
            preview_id: preview_id.clone(),
            load_id: 1,
            revision: rev.clone(),
            state: "mounted".into(),
            visible: true,
            width: 320.0,
            height: 240.0,
            error: None,
        },
    ));

    // 1. 未授予 capture scope 时拒绝截图与制品读取
    assert_eq!(
        svc.ui_or_verify(
            "web-1",
            Some("tok-no-cap"),
            "dev.ui.capture",
            &json!({"viewId":"web-1","previewId":preview_id}),
        )
        .await,
        Err("denied")
    );
    assert_eq!(
        svc.ui_or_verify(
            "web-1",
            Some("tok-no-cap"),
            "dev.artifact.read",
            &json!({"viewId":"web-1","artifactId":"art-01ARZ3NDEKTSV4RRFFQ69G5FAV"}),
        )
        .await,
        Err("denied")
    );

    // 2. 授予 capture scope 后执行裁剪截图，写入 <cache_dir>/devtools/artifacts/ 并可分片读取
    svc.control
        .lock()
        .unwrap()
        .grants
        .get_mut("web-1")
        .unwrap()
        .capture = true;
    let caps = svc
        .authorized("dev.capabilities", "web-1", Some("tok-no-cap"), &json!({}))
        .unwrap();
    assert_eq!(
        caps["granted"],
        json!(["inspect", "draft", "preview", "capture"])
    );
    assert_eq!(caps["unsupported"], json!([]));

    let captured = svc
        .ui_or_verify(
            "web-1",
            Some("tok-no-cap"),
            "dev.ui.capture",
            &json!({"viewId":"web-1","previewId":preview_id}),
        )
        .await
        .unwrap();
    let artifact_id = captured["artifactId"].as_str().unwrap().to_owned();
    assert_eq!(captured["width"], 320);
    assert_eq!(captured["height"], 240);
    assert_eq!(captured["bytes"], fake_png.len());
    assert_eq!(captured["digest"], drafts::files::digest(&fake_png));
    assert_eq!(captured["evidenceSource"], "browser");
    assert!(captured.get("path").is_none());
    assert_eq!(
        seen_clip.lock().unwrap().clone().unwrap(),
        json!({"x": 0.0, "y": 0.0, "width": 320.0, "height": 240.0, "scale": 1.0})
    );

    let artifact_path = cache_dir
        .join("devtools/artifacts")
        .join(format!("{artifact_id}.png"));
    assert!(artifact_path.exists());

    // 分片读取制品并拼接验证字节与摘要完全一致
    let mut reassembled = Vec::new();
    let mut offset = 0u64;
    loop {
        let chunk = svc
            .ui_or_verify(
                "web-1",
                Some("tok-no-cap"),
                "dev.artifact.read",
                &json!({"viewId":"web-1","artifactId":artifact_id,"offset":offset,"limit":16}),
            )
            .await
            .unwrap();
        reassembled.extend(
            base64::engine::general_purpose::STANDARD
                .decode(chunk["data"].as_str().unwrap())
                .unwrap(),
        );
        offset = chunk["nextOffset"].as_u64().unwrap();
        if chunk["eof"] == true {
            break;
        }
    }
    assert_eq!(reassembled, fake_png);

    // 3. 关闭预览后自动清理制品文件且不可再读取
    let _ = svc
        .preview(
            "web-1",
            Some("tok-no-cap"),
            "dev.preview.close",
            &json!({"viewId":"web-1","previewId":preview_id,"operationId":"op-close"}),
        )
        .unwrap();
    assert!(!artifact_path.exists());
    assert_eq!(
        svc.ui_or_verify(
            "web-1",
            Some("tok-no-cap"),
            "dev.artifact.read",
            &json!({"viewId":"web-1","artifactId":artifact_id}),
        )
        .await,
        Err("target_unavailable")
    );

    cdp.shutdown().await;
    cdp_task.abort();
    http_task.abort();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn verify_run_prefers_headless_cdp_browser_evidence_catches_errors_and_degrades_when_missing()
{
    use base64::Engine as _;
    use ewe_core::{agent::AgentManager, host::HostRegistry, snapshot::LiveSnapshotStore};
    use ewe_shell::engine::ShellEngine;
    use futures_util::{SinkExt, StreamExt};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;

    let root = std::env::temp_dir().join(format!("ewe-dev-a4-{}", Ulid::new()));
    let config_dir = root.join("config");
    let data_dir = root.join("data");
    let state_dir = root.join("state");
    let cache_dir = root.join("cache");
    let frame_dir = config_dir.join("frame");
    let nsh_dir = cache_dir.join("nsh-web");
    std::fs::create_dir_all(config_dir.join("layouts")).unwrap();
    std::fs::create_dir_all(config_dir.join("extensions")).unwrap();
    std::fs::create_dir_all(&frame_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(nsh_dir.join("browser")).unwrap();
    let defaults_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
    std::fs::write(
        config_dir.join("layouts/main.json"),
        include_str!("../../../defaults/layouts/main.json"),
    )
    .unwrap();
    ewe_shell::mods::sync::sync_shipped_extensions(
        &defaults_dir.join("extensions"),
        &config_dir.join("extensions"),
    )
    .unwrap();
    ewe_shell::mods::sync::rebuild_frame_dir(&defaults_dir.join("frame"), &frame_dir).unwrap();
    std::fs::write(nsh_dir.join("nsh.wasm"), b"\0asm\x01\0\0\0").unwrap();
    std::fs::write(nsh_dir.join("nsh.js"), "export function createPlayer(){}").unwrap();
    for f in TestWebRuntime.browser_js_files() {
        std::fs::write(nsh_dir.join("browser").join(f), "").unwrap();
    }
    ewe_shell::mods::sdk::sync_sdk_declarations(&config_dir).unwrap();

    let make_ctx = || {
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ShellEngine::load_from_paths(&config_dir, &state_dir, &frame_dir, snapshots).unwrap(),
        ));
        let (state_tx, _) = tokio::sync::broadcast::channel(8);
        DevContext {
            shell,
            agents: Arc::new(Mutex::new(AgentManager::new())),
            registry: Arc::new(HostRegistry::new()),
            dev_defaults: false,
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            state_dir: state_dir.clone(),
            cache_dir: cache_dir.clone(),
            user_mods_dir: config_dir.join("extensions"),
            user_frame_dir: frame_dir.clone(),
            state_tx,
        }
    };

    let make_png = |tag: &[u8]| {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&320u32.to_be_bytes());
        png.extend_from_slice(&240u32.to_be_bytes());
        png.extend_from_slice(tag);
        base64::engine::general_purpose::STANDARD.encode(&png)
    };
    let light_png_b64 = make_png(b"light-theme");
    let dark_png_b64 = make_png(b"dark-theme");

    let cdp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cdp_port = cdp_listener.local_addr().unwrap().port();
    let ws_url = format!("ws://127.0.0.1:{cdp_port}/devtools/browser/a4");
    let fake_browser = root.join("mock-chrome-a4");
    std::fs::write(
        &fake_browser,
        format!("#!/bin/sh\necho 'DevTools listening on {ws_url}' >&2\nsleep 30\n"),
    )
    .unwrap();
    std::fs::set_permissions(&fake_browser, std::fs::Permissions::from_mode(0o755)).unwrap();

    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();

    let obs = Arc::new(Mutex::new(Observations::new(
        "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        vec![],
    )));
    obs.lock().unwrap().connect("web-1");
    let previews = Arc::new(preview::PreviewHub::default());
    let mut _view_rx = previews.register_view("web-1");

    // 模拟浏览器内的响应状态（当前渲染文本 + 当前主题 + 是否注入 console error）
    let rendered_text = Arc::new(Mutex::new("会话 2".to_owned()));
    let current_theme = Arc::new(Mutex::new("theme-dark".to_owned()));
    let inject_console_error = Arc::new(AtomicBool::new(false));

    let previews_http = previews.clone();
    let http_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = http_listener.accept().await {
            let previews = previews_http.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                let ticket = path.split("ticket=").nth(1).unwrap_or("");
                if method == "GET" && path.starts_with("/__dev/preview.html") {
                    let resp = if previews.take_standalone_html(ticket).is_some() {
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    } else {
                        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if method == "GET" && path.starts_with("/__dev/preview.bundle.js") {
                    let resp = if previews.take_standalone_bundle(ticket).is_some() {
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                    } else {
                        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if method == "POST" && path.starts_with("/__dev/preview.state") {
                    let resp = if previews.receive_standalone_state(ticket, "mounted".into(), None)
                    {
                        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if method == "GET" && path.starts_with("/__dev/preview.cmd") {
                    let Some(rx) = previews.standalone_cmd_rx(ticket) else {
                        let _ = sock
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    };
                    let mut guard = rx.lock().await;
                    let resp = match tokio::time::timeout(Duration::from_secs(5), guard.recv())
                        .await
                    {
                        Ok(Some(cmd)) => {
                            let body = cmd.to_string();
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        _ => "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".into(),
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
        }
    });

    let rendered_cdp = rendered_text.clone();
    let theme_cdp = current_theme.clone();
    let err_flag_cdp = inject_console_error.clone();
    let light_png_cdp = light_png_b64.clone();
    let cdp_task = tokio::spawn(async move {
        let (stream, _) = cdp_listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut sess_counter = 0u64;
        while let Some(Ok(Message::Text(txt))) = ws.next().await {
            let req: Value = serde_json::from_str(&txt).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();
            let sid = req["sessionId"].as_str().map(str::to_owned);
            match method {
                "Target.createBrowserContext" => {
                    sess_counter += 1;
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "result": {"browserContextId": format!("ctx-{sess_counter}")}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "Target.createTarget" => {
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "result": {"targetId": format!("tgt-{sess_counter}")}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "Target.attachToTarget" => {
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "result": {"sessionId": format!("sess-{sess_counter}")}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "Page.navigate" => {
                    *rendered_cdp.lock().unwrap() = "会话 2".into();
                    *theme_cdp.lock().unwrap() = "theme-dark".into();
                    let url = req["params"]["url"].as_str().unwrap().to_owned();
                    let ticket = url.split("ticket=").nth(1).unwrap().to_owned();
                    let active_sid = sid.clone().unwrap();
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "sessionId": sid, "result": {"frameId": "f1"}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let _ = ws
                        .send(Message::Text(
                            json!({"sessionId": active_sid, "method": "Page.loadEventFired", "params": {"timestamp": 1.0}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    if err_flag_cdp.load(Ordering::Acquire) {
                        let _ = ws
                            .send(Message::Text(
                                json!({
                                    "sessionId": active_sid,
                                    "method": "Runtime.consoleAPICalled",
                                    "params": {
                                        "type": "error",
                                        "args": [{"value": "simulated-browser-console-error"}]
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    }
                    // 模拟 dev-preview.html 完成加载并长轮询 /__dev/preview.cmd
                    let rendered_poll = rendered_cdp.clone();
                    let theme_poll = theme_cdp.clone();
                    tokio::spawn(async move {
                        for req_raw in [
                            format!(
                                "GET /__dev/preview.html?ticket={ticket} HTTP/1.1\r\nHost: {http_addr}\r\nConnection: close\r\n\r\n"
                            ),
                            format!(
                                "GET /__dev/preview.bundle.js?ticket={ticket} HTTP/1.1\r\nHost: {http_addr}\r\nConnection: close\r\n\r\n"
                            ),
                            format!(
                                "POST /__dev/preview.state?ticket={ticket} HTTP/1.1\r\nHost: {http_addr}\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{{\"state\":\"mounted\"}}"
                            ),
                        ] {
                            let mut s = tokio::net::TcpStream::connect(http_addr).await.unwrap();
                            s.write_all(req_raw.as_bytes()).await.unwrap();
                            let mut sink = Vec::new();
                            let _ = s.read_to_end(&mut sink).await;
                        }
                        loop {
                            let Ok(mut s) = tokio::net::TcpStream::connect(http_addr).await else {
                                break;
                            };
                            let req_raw = format!(
                                "GET /__dev/preview.cmd?ticket={ticket} HTTP/1.1\r\nHost: {http_addr}\r\nConnection: close\r\n\r\n"
                            );
                            if s.write_all(req_raw.as_bytes()).await.is_err() {
                                break;
                            }
                            let mut raw = String::new();
                            let _ = s.read_to_string(&mut raw).await;
                            if !raw.starts_with("HTTP/1.1 200") {
                                break;
                            }
                            if let Some((_, body)) = raw.split_once("\r\n\r\n")
                                && let Ok(cmd) = serde_json::from_str::<Value>(body)
                            {
                                match cmd["name"].as_str() {
                                    Some("three-sessions") => {
                                        *rendered_poll.lock().unwrap() = "会话 3".into();
                                    }
                                    Some("empty-sessions") => {
                                        *rendered_poll.lock().unwrap() = "会话 0".into();
                                    }
                                    Some("theme-light") => {
                                        *theme_poll.lock().unwrap() = "theme-light".into();
                                    }
                                    Some("theme-dark") => {
                                        *theme_poll.lock().unwrap() = "theme-dark".into();
                                    }
                                    _ => {}
                                }
                            }
                        }
                    });
                }
                "DOM.getDocument" => {
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "sessionId": sid, "result": {"root": {"nodeId": 1}}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "DOM.querySelectorAll" => {
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "sessionId": sid, "result": {"nodeIds": [42]}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "DOM.describeNode" => {
                    let cur_txt = rendered_cdp.lock().unwrap().clone();
                    let _ = ws
                        .send(Message::Text(
                            json!({
                                "id": id,
                                "sessionId": sid,
                                "result": {
                                    "node": {
                                        "nodeType": 1,
                                        "children": [{"nodeType": 3, "nodeValue": cur_txt}]
                                    }
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await;
                }
                "DOM.getBoxModel" => {
                    let _ = ws
                        .send(Message::Text(
                            json!({
                                "id": id,
                                "sessionId": sid,
                                "result": {"model": {"border": [8.0, 8.0, 120.0, 8.0, 120.0, 36.0, 8.0, 36.0]}}
                            })
                            .to_string()
                            .into(),
                        ))
                        .await;
                }
                "CSS.getComputedStyleForNode" => {
                    let _ = ws
                        .send(Message::Text(
                            json!({
                                "id": id,
                                "sessionId": sid,
                                "result": {
                                    "computedStyle": [
                                        {"name": "display", "value": "block"},
                                        {"name": "visibility", "value": "visible"},
                                        {"name": "opacity", "value": "1"}
                                    ]
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await;
                }
                "Page.captureScreenshot" => {
                    let data = if *theme_cdp.lock().unwrap() == "theme-light" {
                        &light_png_cdp
                    } else {
                        &dark_png_b64
                    };
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "sessionId": sid, "result": {"data": data}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                _ => {
                    let _ = ws
                        .send(Message::Text(
                            json!({"id": id, "sessionId": sid, "result": {}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
            }
        }
    });

    let cdp = Arc::new(cdp::CdpManager::new(
        Some(fake_browser),
        cdp::CdpTimeouts::default(),
    ));
    let svc = Arc::new(Service {
        id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        host_platform: "web",
        ctx: make_ctx(),
        public: Mutex::new(None),
        obs: obs.clone(),
        previews: previews.clone(),
        cdp: cdp.clone(),
        verifies: verify::VerifyStore::default(),
        activations: activation::ActivationHub::default(),
        web_mods: Mutex::new(None),
        web_runtime: Mutex::new(Some(Arc::new(TestWebRuntime))),
        web_addr: Mutex::new(Some(http_addr)),
        preview_worker: Mutex::new(None),
        desktop_mods: Mutex::new(None),
        control: Mutex::default(),
        telemetry: Arc::new(telemetry::TelemetryStore::ephemeral()),
    });
    let workspace = Arc::new(Mutex::new(drafts::Workspace::default()));
    {
        let mut ctl = svc.control.lock().unwrap();
        ctl.grants.insert(
            "web-1".into(),
            Grant {
                token: "tok-a4".into(),
                block: "panel-toolbox".into(),
                preview: true,
                capture: true,
                workspace: Some(workspace.clone()),
                expires: Instant::now() + TTL,
            },
        );
    }

    let created = svc
        .draft(
            "web-1",
            Some("tok-a4"),
            "dev.draft.create",
            &json!({"viewId":"web-1","modKey":"session-stats","blockId":"workspace-side","operationId":"op-a4-create"}),
        )
        .unwrap();
    let draft_id = created["draftId"].as_str().unwrap().to_owned();
    let svc_check = svc.clone();
    let draft_id_check = draft_id.clone();
    let checked = tokio::task::spawn_blocking(move || {
        svc_check.draft(
            "web-1",
            Some("tok-a4"),
            "dev.build.check",
            &json!({"viewId":"web-1","draftId":draft_id_check,"operationId":"op-a4-check"}),
        )
    })
    .await
    .unwrap()
    .unwrap();
    let rev = checked["revision"].as_str().unwrap().to_owned();
    let opened = svc
        .preview(
            "web-1",
            Some("tok-a4"),
            "dev.preview.open",
            &json!({"viewId":"web-1","draftId":draft_id,"revision":rev,"operationId":"op-a4-open"}),
        )
        .unwrap();
    let preview_id = opened["previewId"].as_str().unwrap().to_owned();
    assert!(previews.receive_receipt(
        "web-1",
        preview::PreviewReceipt {
            kind: "ewe:dev:preview:state".into(),
            preview_id: preview_id.clone(),
            load_id: 1,
            revision: rev.clone(),
            state: "mounted".into(),
            visible: true,
            width: 320.0,
            height: 240.0,
            error: None,
        },
    ));

    // 1. 无头浏览器全链路验收通过：产出 evidenceSource=browser 与亮/暗主题裁剪图 artifactId
    let report = svc
        .ui_or_verify(
            "web-1",
            Some("tok-a4"),
            "dev.verify.run",
            &json!({"viewId":"web-1","previewId":preview_id,"operationId":"op-a4-verify-ok"}),
        )
        .await
        .unwrap();
    assert_eq!(report["status"], "passed", "{report}");
    assert_eq!(report["evidenceSource"], "browser");
    assert_eq!(report["unverified"], json!(["theme_readability"]));
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(
        checks.iter().find(|c| c["name"] == "initial").unwrap()["source"],
        "browser"
    );
    assert_eq!(
        checks
            .iter()
            .find(|c| c["name"] == "reactive_update")
            .unwrap()["observed"],
        "会话 3"
    );
    assert_eq!(
        checks.iter().find(|c| c["name"] == "empty_state").unwrap()["observed"],
        "会话 0"
    );
    assert_eq!(
        checks
            .iter()
            .find(|c| c["name"] == "browser_diagnostics")
            .unwrap()["status"],
        "passed"
    );
    let light_id = report["artifacts"]["themeLight"].as_str().unwrap();
    let dark_id = report["artifacts"]["themeDark"].as_str().unwrap();
    assert_ne!(light_id, dark_id);
    let light_chunk = svc
        .ui_or_verify(
            "web-1",
            Some("tok-a4"),
            "dev.artifact.read",
            &json!({"viewId":"web-1","artifactId":light_id}),
        )
        .await
        .unwrap();
    assert_eq!(light_chunk["data"], light_png_b64);

    // 2. 浏览器 console.error 异常必须导致验收失败并记录在 browserDiagnostics 中
    inject_console_error.store(true, Ordering::Release);
    let err_report = svc
        .ui_or_verify(
            "web-1",
            Some("tok-a4"),
            "dev.verify.run",
            &json!({"viewId":"web-1","previewId":preview_id,"operationId":"op-a4-verify-err"}),
        )
        .await
        .unwrap();
    assert_eq!(err_report["status"], "failed", "{err_report}");
    assert_eq!(err_report["evidenceSource"], "browser");
    assert!(
        err_report["browserDiagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["message"]
                .as_str()
                .is_some_and(|m| m.contains("simulated-browser-console-error")))
    );

    // 3. 关闭预览自动清理本次验证产出的亮/暗主题截图制品
    let _ = svc
        .preview(
            "web-1",
            Some("tok-a4"),
            "dev.preview.close",
            &json!({"viewId":"web-1","previewId":preview_id,"operationId":"op-a4-close"}),
        )
        .unwrap();
    assert!(
        !cache_dir
            .join("devtools/artifacts")
            .join(format!("{light_id}.png"))
            .exists()
    );
    assert!(
        !cache_dir
            .join("devtools/artifacts")
            .join(format!("{dark_id}.png"))
            .exists()
    );

    cdp.shutdown().await;
    cdp_task.abort();
    http_task.abort();

    // 4. 无可用浏览器时明确降级为 frame_dom 并保留 unverified 项
    let previews_fb = Arc::new(preview::PreviewHub::default());
    let mut fb_rx = previews_fb.register_view("web-1");
    let svc_fb = Arc::new(Service {
        id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        host_platform: "web",
        ctx: make_ctx(),
        public: Mutex::new(None),
        obs: obs.clone(),
        previews: previews_fb.clone(),
        cdp: Arc::new(cdp::CdpManager::new(
            Some(std::path::PathBuf::from("/nonexistent-ewe-browser")),
            cdp::CdpTimeouts::default(),
        )),
        verifies: verify::VerifyStore::default(),
        activations: activation::ActivationHub::default(),
        web_mods: Mutex::new(None),
        web_runtime: Mutex::new(Some(Arc::new(TestWebRuntime))),
        web_addr: Mutex::new(Some(http_addr)),
        preview_worker: Mutex::new(None),
        desktop_mods: Mutex::new(None),
        control: Mutex::default(),
        telemetry: Arc::new(telemetry::TelemetryStore::ephemeral()),
    });
    svc_fb.control.lock().unwrap().grants.insert(
        "web-1".into(),
        Grant {
            token: "tok-fb".into(),
            block: "panel-toolbox".into(),
            preview: true,
            capture: false,
            workspace: Some(workspace),
            expires: Instant::now() + TTL,
        },
    );
    let opened_fb = svc_fb
        .preview(
            "web-1",
            Some("tok-fb"),
            "dev.preview.open",
            &json!({"viewId":"web-1","draftId":draft_id,"revision":rev,"operationId":"op-fb-open"}),
        )
        .unwrap();
    let fb_pid = opened_fb["previewId"].as_str().unwrap().to_owned();
    assert!(previews_fb.receive_receipt(
        "web-1",
        preview::PreviewReceipt {
            kind: "ewe:dev:preview:state".into(),
            preview_id: fb_pid.clone(),
            load_id: 1,
            revision: rev.clone(),
            state: "mounted".into(),
            visible: true,
            width: 300.0,
            height: 400.0,
            error: None,
        },
    ));
    let previews_responder = previews_fb.clone();
    let responder = tokio::spawn(async move {
        let mut count_text = "会话 2".to_owned();
        while let Some(raw) = fb_rx.recv().await {
            let msg: Value = serde_json::from_str(&raw).unwrap();
            match msg["type"].as_str() {
                Some("ewe:dev:preview:fixture") => match msg["name"].as_str() {
                    Some("two-sessions") => count_text = "会话 2".into(),
                    Some("three-sessions") => count_text = "会话 3".into(),
                    Some("empty-sessions") => count_text = "会话 0".into(),
                    _ => {}
                },
                Some("ewe:dev:preview:ui") => {
                    previews_responder.receive_ui_reply(
                        "web-1",
                        preview::PreviewUiReply {
                            kind: "ewe:dev:preview:ui:reply".into(),
                            request_id: msg["requestId"].as_str().unwrap().to_owned(),
                            preview_id: msg["previewId"].as_str().unwrap().to_owned(),
                            load_id: msg["loadId"].as_u64().unwrap(),
                            ok: true,
                            result: json!({
                                "matchCount": 1,
                                "node": {"testId": "session-count", "text": count_text, "visible": true, "enabled": true}
                            }),
                            error: None,
                        },
                    );
                }
                _ => {}
            }
        }
    });

    let fb_report = svc_fb
        .ui_or_verify(
            "web-1",
            Some("tok-fb"),
            "dev.verify.run",
            &json!({"viewId":"web-1","previewId":fb_pid,"operationId":"op-fb-verify"}),
        )
        .await
        .unwrap();
    responder.abort();
    assert_eq!(fb_report["status"], "passed", "{fb_report}");
    assert_eq!(fb_report["evidenceSource"], "frame_dom");
    assert_eq!(fb_report["degradedReason"], "browser_unavailable");
    assert_eq!(
        fb_report["unverified"],
        json!([
            "theme_readability",
            "external_browser_screenshot",
            "independent_browser_dom",
        ])
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn agent_session_grant_is_isolated_from_human_cli_and_syncs_prompt_context() {
    use ewe_core::{agent::AgentManager, host::HostRegistry, snapshot::LiveSnapshotStore};
    use ewe_shell::engine::ShellEngine;

    let root = std::env::temp_dir().join(format!("ewe-dev-c2-{}", Ulid::new()));
    let config_dir = root.join("config");
    let data_dir = root.join("data");
    let state_dir = root.join("state");
    let cache_dir = root.join("cache");
    let run_dir = root.join("run");
    let frame_dir = config_dir.join("frame");
    std::fs::create_dir_all(config_dir.join("layouts")).unwrap();
    std::fs::create_dir_all(config_dir.join("mods")).unwrap();
    std::fs::create_dir_all(&frame_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(
        config_dir.join("layouts/main.json"),
        include_str!("../../../defaults/layouts/main.json"),
    )
    .unwrap();
    ewe_shell::mods::sdk::sync_sdk_declarations(&config_dir).unwrap();

    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let shell = Arc::new(Mutex::new(
        ShellEngine::load_from_paths(&config_dir, &state_dir, &frame_dir, snapshots).unwrap(),
    ));
    let agents = Arc::new(Mutex::new(AgentManager::new()));
    let registry = Arc::new(HostRegistry::new());
    let (state_tx, _) = tokio::sync::broadcast::channel(8);
    let obs = Arc::new(Mutex::new(Observations::new(
        Ulid::new().to_string(),
        registry.method_names(),
    )));
    let view_id = Ulid::new().to_string();
    let instance_id = obs.lock().unwrap().instance_id().to_owned();
    obs.lock().unwrap().connect_with_platform(&view_id, "web");
    let svc = Service {
        id: instance_id,
        host_platform: "web",
        ctx: DevContext {
            shell,
            agents: agents.clone(),
            registry,
            dev_defaults: false,
            config_dir: config_dir.clone(),
            data_dir,
            state_dir: state_dir.clone(),
            cache_dir,
            user_mods_dir: config_dir.join("extensions"),
            user_frame_dir: frame_dir,
            state_tx,
        },
        public: Mutex::new(None),
        obs,
        previews: Arc::new(preview::PreviewHub::default()),
        cdp: Arc::new(cdp::CdpManager::new(None, cdp::CdpTimeouts::default())),
        verifies: verify::VerifyStore::default(),
        activations: activation::ActivationHub::default(),
        web_mods: Mutex::new(None),
        web_runtime: Mutex::new(None),
        web_addr: Mutex::new(Some(std::net::SocketAddr::from(([127, 0, 0, 1], 18080)))),
        preview_worker: Mutex::new(None),
        desktop_mods: Mutex::new(None),
        control: Mutex::default(),
        telemetry: Arc::new(telemetry::TelemetryStore::load_or_new(&state_dir)),
    };

    // 人类 CLI 授权与 Agent 会话授权共存但互不共享凭据
    svc.control.lock().unwrap().grants.insert(
        view_id.clone(),
        Grant {
            token: "human-cli-secret".into(),
            block: "panel-toolbox".into(),
            preview: false,
            capture: false,
            workspace: None,
            expires: Instant::now() + TTL,
        },
    );
    let handle = svc
        .grant_agent_session(
            "conv-agent-1",
            &view_id,
            "panel-toolbox",
            "inspect,draft,preview",
            Some(&run_dir),
        )
        .unwrap();
    assert!(handle.handle_path.is_file());
    assert!(handle.skill_path.is_file());
    assert!(handle.sdk_path.is_file());
    let skills_root = handle
        .skill_path
        .parent()
        .and_then(|p| p.parent())
        .expect("skills root directory");
    for name in drafts::skill_names() {
        assert!(skills_root.join(name).join("SKILL.md").is_file());
    }

    let parsed = ipc::read_agent_handle(&handle.handle_path).unwrap();
    let agent_tok = parsed["token"].as_str().unwrap().to_owned();
    assert_ne!(agent_tok, "human-cli-secret");
    assert_eq!(parsed["instanceId"], svc.id);
    assert_eq!(parsed["viewId"], view_id);

    // AgentManager 中仅对 conv-agent-1 注册了提示上下文，且不含任何令牌
    let prompt_ctx = agents
        .lock()
        .unwrap()
        .dev_session_context("conv-agent-1")
        .cloned()
        .expect("dev prompt context should be registered");
    assert!(
        agents
            .lock()
            .unwrap()
            .dev_session_context("conv-other")
            .is_none()
    );
    let prompt_section = prompt_ctx.format_prompt_section();
    assert!(!prompt_section.contains(&agent_tok));
    assert!(!prompt_section.contains("human-cli-secret"));
    assert!(prompt_section.contains(&handle.skill_path.display().to_string()));
    assert!(prompt_section.contains(&handle.sdk_path.display().to_string()));

    // Agent token 可正常通过 dev.auth，撤销 Agent 授权不影响人类 CLI 授权
    assert_eq!(
        svc.authorized("dev.auth", &view_id, Some(&agent_tok), &json!({}))
            .unwrap()["scope"],
        "inspect,draft,preview"
    );
    assert!(svc.revoke_agent_session("conv-agent-1"));
    assert!(!handle.handle_path.exists());
    assert!(
        agents
            .lock()
            .unwrap()
            .dev_session_context("conv-agent-1")
            .is_none()
    );
    assert_eq!(
        svc.authorized("dev.auth", &view_id, Some(&agent_tok), &json!({})),
        Err("denied")
    );
    assert!(
        svc.authorized("dev.auth", &view_id, Some("human-cli-secret"), &json!({}))
            .is_ok()
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_review_window_issues_loopback_ticket_and_cleans_up_on_close() {
    use ewe_core::{agent::AgentManager, host::HostRegistry, snapshot::LiveSnapshotStore};
    use ewe_shell::engine::ShellEngine;

    let root = std::env::temp_dir().join(format!("ewe-dev-d1-{}", Ulid::new()));
    let config_dir = root.join("config");
    let data_dir = root.join("data");
    let state_dir = root.join("state");
    let cache_dir = root.join("cache");
    let frame_dir = config_dir.join("frame");
    let nsh_dir = cache_dir.join("nsh-web");
    std::fs::create_dir_all(config_dir.join("layouts")).unwrap();
    std::fs::create_dir_all(config_dir.join("extensions")).unwrap();
    std::fs::create_dir_all(&frame_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(nsh_dir.join("browser")).unwrap();
    std::fs::write(nsh_dir.join("nsh.wasm"), b"wasm").unwrap();
    std::fs::write(nsh_dir.join("nsh.js"), b"js").unwrap();
    std::fs::write(nsh_dir.join("browser/host.js"), b"host").unwrap();
    std::fs::write(
        config_dir.join("layouts/main.json"),
        include_str!("../../../defaults/layouts/main.json"),
    )
    .unwrap();
    let defaults_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
    ewe_shell::mods::sync::sync_shipped_extensions(
        &defaults_dir.join("extensions"),
        &config_dir.join("extensions"),
    )
    .unwrap();
    ewe_shell::mods::sync::rebuild_frame_dir(&defaults_dir.join("frame"), &frame_dir).unwrap();
    ewe_shell::mods::sdk::sync_sdk_declarations(&config_dir).unwrap();

    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let shell = Arc::new(Mutex::new(
        ShellEngine::load_from_paths(&config_dir, &state_dir, &frame_dir, snapshots).unwrap(),
    ));
    let agents = Arc::new(Mutex::new(AgentManager::new()));
    let registry = Arc::new(HostRegistry::new());
    let (state_tx, mut state_rx) = tokio::sync::broadcast::channel(8);
    let obs = Arc::new(Mutex::new(Observations::new(
        Ulid::new().to_string(),
        registry.method_names(),
    )));
    let instance_id = obs.lock().unwrap().instance_id().to_owned();
    obs.lock().unwrap().connect_with_platform("desk-1", "macos");
    let previews = Arc::new(preview::PreviewHub::default());
    let svc = Service {
        id: instance_id,
        host_platform: "macos",
        ctx: DevContext {
            shell,
            agents,
            registry,
            dev_defaults: false,
            config_dir: config_dir.clone(),
            data_dir,
            state_dir,
            cache_dir,
            user_mods_dir: config_dir.join("extensions"),
            user_frame_dir: frame_dir,
            state_tx,
        },
        public: Mutex::new(None),
        obs,
        previews: previews.clone(),
        cdp: Arc::new(cdp::CdpManager::new(None, cdp::CdpTimeouts::default())),
        verifies: verify::VerifyStore::default(),
        activations: activation::ActivationHub::default(),
        web_mods: Mutex::new(None),
        web_runtime: Mutex::new(Some(Arc::new(TestWebRuntime))),
        web_addr: Mutex::new(Some(std::net::SocketAddr::from(([127, 0, 0, 1], 19090)))),
        preview_worker: Mutex::new(None),
        desktop_mods: Mutex::new(None),
        control: Mutex::default(),
        telemetry: Arc::new(telemetry::TelemetryStore::ephemeral()),
    };
    svc.control.lock().unwrap().grants.insert(
        "desk-1".into(),
        Grant {
            token: "tok-d1".into(),
            block: "panel-toolbox".into(),
            preview: true,
            capture: false,
            workspace: Some(Arc::new(Mutex::new(drafts::Workspace::default()))),
            expires: Instant::now() + TTL,
        },
    );
    let svc = Arc::new(svc);
    let created = svc
        .draft(
            "desk-1",
            Some("tok-d1"),
            "dev.draft.create",
            &json!({"viewId":"desk-1","modKey":"session-stats","blockId":"workspace-side","operationId":"op-d1-create"}),
        )
        .unwrap();
    let draft_id = created["draftId"].as_str().unwrap().to_owned();
    let svc_check = svc.clone();
    let draft_id_check = draft_id.clone();
    let checked = tokio::task::spawn_blocking(move || {
        svc_check
            .draft(
                "desk-1",
                Some("tok-d1"),
                "dev.build.check",
                &json!({"viewId":"desk-1","draftId":draft_id_check,"operationId":"op-d1-check"}),
            )
            .unwrap()
    })
    .await
    .unwrap();
    let rev = checked["revision"].as_str().unwrap().to_owned();
    let opened = svc
        .preview(
            "desk-1",
            Some("tok-d1"),
            "dev.preview.open",
            &json!({"viewId":"desk-1","draftId":draft_id,"revision":rev,"operationId":"op-d1-open"}),
        )
        .unwrap();
    let preview_id = opened["previewId"].as_str().unwrap().to_owned();

    let win = svc.open_desktop_review_window(&preview_id).unwrap();
    assert!(
        win.url
            .starts_with("http://127.0.0.1:19090/__dev/preview.html?ticket=")
    );
    assert_eq!(win.preview_id, preview_id);
    assert_eq!(win.mod_key, "session-stats");
    assert_eq!(previews.desktop_review_window(), Some(win.clone()));
    assert!(state_rx.try_recv().is_ok());

    // 关闭弹窗后吊销一次性票据并清空状态
    assert!(svc.close_desktop_review_window());
    assert!(previews.desktop_review_window().is_none());
    assert!(previews.take_standalone_html(&win.ticket).is_none());

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn ipc_accept_loop_recovers_after_transient_errors() {
    use std::collections::VecDeque;

    struct FlakyIpc {
        events: VecDeque<io::Result<usize>>,
    }

    impl IpcAccept for FlakyIpc {
        type Stream = usize;

        async fn accept_next(&mut self) -> io::Result<Self::Stream> {
            match self.events.pop_front() {
                Some(res) => res,
                None => std::future::pending().await,
            }
        }
    }

    let flaky = FlakyIpc {
        events: VecDeque::from([
            Err(io::Error::new(io::ErrorKind::ConnectionAborted, "aborted")),
            Err(io::Error::other("EMFILE")),
            Ok(10),
            Err(io::Error::other("pipe busy")),
            Ok(20),
        ]),
    };

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(run_ipc_accept_loop(
        flaky,
        Duration::from_millis(5),
        Duration::from_millis(20),
        move |id| {
            let tx = tx.clone();
            Some(async move {
                let _ = tx.send(id);
            })
        },
    ));

    let first = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("first client should be served after transient errors")
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("second client should be served after subsequent error")
        .unwrap();
    assert_eq!(first, 10);
    assert_eq!(second, 20);

    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn pair_allows_trusted_host_ui_without_tty_and_cleans_up_on_cancel() {
    use ewe_core::agent::AgentManager;
    use ewe_core::host::HostRegistry;
    use ewe_core::snapshot::LiveSnapshotStore;
    use ewe_shell::engine::ShellEngine;

    let root = std::env::temp_dir().join(format!("ewe-dev-pair-gui-{}", Ulid::new()));
    let config_dir = root.join("config");
    let data_dir = root.join("data");
    let state_dir = root.join("state");
    let cache_dir = root.join("cache");
    let frame_dir = data_dir.join("frame");
    std::fs::create_dir_all(config_dir.join("layouts")).unwrap();
    std::fs::create_dir_all(config_dir.join("mods")).unwrap();
    std::fs::create_dir_all(&frame_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(
        config_dir.join("layouts/main.json"),
        include_str!("../../../defaults/layouts/main.json"),
    )
    .unwrap();

    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let shell = Arc::new(Mutex::new(
        ShellEngine::load_from_paths(&config_dir, &state_dir, &frame_dir, snapshots).unwrap(),
    ));
    let (state_tx, _) = tokio::sync::broadcast::channel(8);
    let obs = Arc::new(Mutex::new(Observations::new(
        Ulid::new().to_string(),
        vec![],
    )));
    let instance_id = obs.lock().unwrap().instance_id().to_owned();
    let previews = Arc::new(preview::PreviewHub::default());
    let svc = Arc::new(Service {
        id: instance_id.clone(),
        host_platform: "macos",
        ctx: DevContext {
            shell,
            agents: Arc::new(Mutex::new(AgentManager::new())),
            registry: Arc::new(HostRegistry::new()),
            dev_defaults: false,
            config_dir: config_dir.clone(),
            data_dir,
            state_dir,
            cache_dir,
            user_mods_dir: config_dir.join("extensions"),
            user_frame_dir: frame_dir,
            state_tx,
        },
        public: Mutex::new(None),
        obs: obs.clone(),
        previews,
        cdp: Arc::new(cdp::CdpManager::new(None, cdp::CdpTimeouts::default())),
        verifies: verify::VerifyStore::default(),
        activations: activation::ActivationHub::default(),
        web_mods: Mutex::new(None),
        web_runtime: Mutex::new(None),
        web_addr: Mutex::new(None),
        preview_worker: Mutex::new(None),
        desktop_mods: Mutex::new(None),
        control: Mutex::default(),
        telemetry: Arc::new(telemetry::TelemetryStore::ephemeral()),
    });

    // 1. 校验 has_trusted_host_ui 判定逻辑
    obs.lock().unwrap().connect_with_platform("desk-1", "desktop");
    assert!(!svc.has_trusted_host_ui(), "headless without shell poll must be false");

    // Web 视图在线 + 新鲜轮询 -> true；过期或断连 -> false
    obs.lock().unwrap().connect_with_platform("web-1", "web");
    svc.control.lock().unwrap().last_host_shell_poll = Some(Instant::now());
    assert!(svc.has_trusted_host_ui());
    svc.control.lock().unwrap().last_host_shell_poll =
        Some(Instant::now() - WEB_SHELL_APPROVAL_FRESHNESS - Duration::from_secs(1));
    assert!(!svc.has_trusted_host_ui());
    svc.control.lock().unwrap().last_host_shell_poll = Some(Instant::now());
    obs.lock().unwrap().disconnect("web-1");
    assert!(!svc.has_trusted_host_ui());

    // macOS 原生桌面视图在线 + 宿主启动时拉取过审批状态（即使很久未轮询）-> true
    obs.lock().unwrap().connect_with_platform("mac-1", "macos");
    svc.control.lock().unwrap().last_host_shell_poll =
        Some(Instant::now() - Duration::from_secs(3600));
    assert!(svc.has_trusted_host_ui());

    // 2. 通过受信任宿主界面走完 dev.pair 全流程（无需 TTY）
    let (client_raw, server_raw) = tokio::net::UnixStream::pair().unwrap();
    let mut client = tokio::io::BufReader::new(client_raw);
    let server_conn = tokio::io::BufReader::new(server_raw);
    let handle_task = tokio::spawn(svc.clone().handle(server_conn));

    ipc::write(
        &mut client,
        &json!({"jsonrpc":"2.0","id":1,"method":"dev.hello","params":{"protocol":1,"instanceId":instance_id}}),
    )
    .await
    .unwrap();
    let hello = ipc::read(&mut client).await.unwrap();
    assert_eq!(hello["result"]["protocol"], 1);

    ipc::write(
        &mut client,
        &json!({"jsonrpc":"2.0","id":2,"method":"dev.pair","params":{"viewId":"mac-1","blockId":"panel-toolbox","scope":"inspect"}}),
    )
    .await
    .unwrap();
    let pending_notif = ipc::read(&mut client).await.unwrap();
    assert_eq!(pending_notif["method"], "dev.pair.pending");
    let code = pending_notif["params"]["code"].as_str().unwrap().to_owned();

    // 模拟桌面顶部栏点击“允许”
    {
        let mut ctl = svc.control.lock().unwrap();
        let pending = ctl.pending.take().expect("pending pair must be registered");
        assert_eq!(pending.code, code);
        let _ = pending.tx.send(true);
    }
    let paired = ipc::read(&mut client).await.unwrap();
    assert!(
        paired["result"]["token"].as_str().is_some_and(|t| t.len() == 64),
        "expected issued pair token, got {paired}"
    );

    // 3. 验证配对等待期间客户端断开/任务取消时 PendingPairCleanup 会立即清理待审批占位
    svc.control.lock().unwrap().last_request = None;
    ipc::write(
        &mut client,
        &json!({"jsonrpc":"2.0","id":3,"method":"dev.pair","params":{"viewId":"mac-1","blockId":"panel-toolbox","scope":"inspect"}}),
    )
    .await
    .unwrap();
    let pending_notif_2 = ipc::read(&mut client).await.unwrap();
    assert_eq!(pending_notif_2["method"], "dev.pair.pending");
    assert!(svc.control.lock().unwrap().pending.is_some());

    drop(client);
    handle_task.abort();
    let _ = handle_task.await;
    assert!(
        svc.control.lock().unwrap().pending.is_none(),
        "cancelled pair task must clear pending pair entry"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cancelled_ui_or_verify_clears_operation_slot_for_retry() {
    use ewe_core::agent::AgentManager;
    use ewe_core::host::HostRegistry;
    use ewe_core::snapshot::LiveSnapshotStore;
    use ewe_shell::engine::ShellEngine;

    let root = std::env::temp_dir().join(format!("ewe-dev-verify-cancel-{}", Ulid::new()));
    let config_dir = root.join("config");
    let data_dir = root.join("data");
    let state_dir = root.join("state");
    let cache_dir = root.join("cache");
    let frame_dir = config_dir.join("frame");
    let nsh_dir = cache_dir.join("nsh-web");
    std::fs::create_dir_all(config_dir.join("layouts")).unwrap();
    std::fs::create_dir_all(config_dir.join("extensions")).unwrap();
    std::fs::create_dir_all(&frame_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(nsh_dir.join("browser")).unwrap();
    std::fs::write(nsh_dir.join("nsh.wasm"), b"wasm").unwrap();
    std::fs::write(nsh_dir.join("nsh.js"), b"js").unwrap();
    std::fs::write(nsh_dir.join("browser/host.js"), b"host").unwrap();
    std::fs::write(
        config_dir.join("layouts/main.json"),
        include_str!("../../../defaults/layouts/main.json"),
    )
    .unwrap();
    let defaults_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
    ewe_shell::mods::sync::sync_shipped_extensions(
        &defaults_dir.join("extensions"),
        &config_dir.join("extensions"),
    )
    .unwrap();
    ewe_shell::mods::sync::rebuild_frame_dir(&defaults_dir.join("frame"), &frame_dir).unwrap();
    ewe_shell::mods::sdk::sync_sdk_declarations(&config_dir).unwrap();

    let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
    let shell = Arc::new(Mutex::new(
        ShellEngine::load_from_paths(&config_dir, &state_dir, &frame_dir, snapshots).unwrap(),
    ));
    let (state_tx, _) = tokio::sync::broadcast::channel(8);
    let obs = Arc::new(Mutex::new(Observations::new(
        Ulid::new().to_string(),
        vec![],
    )));
    obs.lock().unwrap().connect_with_platform("web-1", "web");
    let id = obs.lock().unwrap().instance_id().to_owned();
    let previews = Arc::new(preview::PreviewHub::default());
    let workspace = Arc::new(Mutex::new(drafts::Workspace::default()));
    let svc = Arc::new(Service {
        id,
        host_platform: "web",
        ctx: DevContext {
            shell,
            agents: Arc::new(Mutex::new(AgentManager::new())),
            registry: Arc::new(HostRegistry::new()),
            dev_defaults: false,
            config_dir: config_dir.clone(),
            data_dir,
            state_dir,
            cache_dir,
            user_mods_dir: config_dir.join("extensions"),
            user_frame_dir: frame_dir,
            state_tx,
        },
        public: Mutex::new(None),
        obs,
        previews: previews.clone(),
        cdp: Arc::new(cdp::CdpManager::new(None, cdp::CdpTimeouts::default())),
        verifies: verify::VerifyStore::default(),
        activations: activation::ActivationHub::default(),
        web_mods: Mutex::new(None),
        web_runtime: Mutex::new(Some(Arc::new(TestWebRuntime))),
        web_addr: Mutex::new(Some(std::net::SocketAddr::from(([127, 0, 0, 1], 19091)))),
        preview_worker: Mutex::new(None),
        desktop_mods: Mutex::new(None),
        control: Mutex::default(),
        telemetry: Arc::new(telemetry::TelemetryStore::ephemeral()),
    });
    svc.control.lock().unwrap().grants.insert(
        "web-1".into(),
        Grant {
            token: "tok-cancel".into(),
            block: "panel-toolbox".into(),
            preview: true,
            capture: false,
            workspace: Some(Arc::clone(&workspace)),
            expires: Instant::now() + TTL,
        },
    );

    let created = svc
        .draft(
            "web-1",
            Some("tok-cancel"),
            "dev.draft.create",
            &json!({"viewId":"web-1","modKey":"cancel-demo","blockId":"workspace-side","operationId":"op-create-cancel"}),
        )
        .unwrap();
    let draft_id = created["draftId"].as_str().unwrap().to_owned();
    let svc_check = svc.clone();
    let draft_id_check = draft_id.clone();
    let checked = tokio::task::spawn_blocking(move || {
        svc_check.draft(
            "web-1",
            Some("tok-cancel"),
            "dev.build.check",
            &json!({"viewId":"web-1","draftId":draft_id_check,"operationId":"op-check-cancel"}),
        )
    })
    .await
    .unwrap()
    .unwrap();
    let revision = checked["revision"].as_str().unwrap().to_owned();

    let mut view_rx = previews.register_view("web-1");
    let opened = svc
        .preview(
            "web-1",
            Some("tok-cancel"),
            "dev.preview.open",
            &json!({
                "viewId":"web-1",
                "draftId":draft_id,
                "revision":revision,
                "operationId":"op-open-cancel"
            }),
        )
        .unwrap();
    let preview_id = opened["previewId"].as_str().unwrap().to_owned();
    assert!(previews.receive_receipt(
        "web-1",
        preview::PreviewReceipt {
            kind: "ewe:dev:preview:state".into(),
            preview_id: preview_id.clone(),
            load_id: 1,
            revision: revision.clone(),
            state: "mounted".into(),
            visible: true,
            width: 320.0,
            height: 480.0,
            error: None,
        },
    ));

    // 排空 preview.open 推送的初始控制消息
    while view_rx.try_recv().is_ok() {}

    // 启动一个会挂起等待前端 UI 响应的 dev.ui.interact，然后在 await 期间取消任务
    let interact_params = json!({
        "viewId": "web-1",
        "previewId": preview_id,
        "action": "click",
        "testId": "submit-btn",
        "operationId": "op-interact-cancelled"
    });
    let svc_run = svc.clone();
    let params_run = interact_params.clone();
    let task = tokio::spawn(async move {
        svc_run
            .ui_or_verify("web-1", Some("tok-cancel"), "dev.ui.interact", &params_run)
            .await
    });

    // 收到前端 UI 交互请求即证明任务已持有 OperationGuard 并停在 request_ui(...).await
    let ui_msg = tokio::time::timeout(Duration::from_secs(2), view_rx.recv())
        .await
        .expect("interact operation should emit preview ui request")
        .expect("view channel should stay open");
    assert!(ui_msg.contains("ewe:dev:preview:ui"), "unexpected msg: {ui_msg}");

    // 取消前确认同一 operationId 正在进行中（返回 busy）
    let sig = drafts::operation_signature("dev.ui.interact", &interact_params).unwrap();
    assert!(matches!(
        drafts::begin_operation_guard(&workspace, "op-interact-cancelled", sig.clone()).unwrap(),
        drafts::OperationStart::Replay(Err("busy"))
    ));

    // 取消任务：RAII OperationGuard 必须在 Drop 时清除 None 占位
    task.abort();
    let _ = task.await;

    match drafts::begin_operation_guard(&workspace, "op-interact-cancelled", sig).unwrap() {
        drafts::OperationStart::Started(guard) => drop(guard),
        drafts::OperationStart::Replay(other) => {
            panic!("cancelled operation must not remain busy/cached, got {other:?}")
        }
    }

    let _ = std::fs::remove_dir_all(&root);
}
