//! `Sheepcote` 双模桥接运行时：
//! - 通过 Supervisor 发现本机 Worker；只持有客户端会话，不管理节点进程。
//! - 支持 `LocalOnly` ↔ `CloudConnecting` ↔ `CloudConnected` ↔ `CloudDegraded` 四态状态机、
//!   双游标（`local_cursor` / `cloud_cursor`）对账与后台指数退避自动重连；
//! - 提供会话绑定的 `BridgeStream`（`open_stream`），消除跨会话 channel 号碰撞并支持 PTY/Agent 双向流。

use super::daemon::{
    ConnectionMode, build_and_register_embedded_worker, inspect_embedded_worker,
    resolve_embedded_runtime_dir,
};
use super::protocol::{
    AgentTurnClientFrame, EventCursor, EventEnvelope, FeatureFlag, Frame, FrameKind, HelloParams,
    HelloResult, event_envelope_to_domain_event, turn_decision_to_client_frame,
};
use super::transport::{
    connect_cloud_websocket, connect_local_ipc_framed, load_client_token, worker_generation,
};
use anyhow::{Context, Result, bail};
use ewe_core::bridge::{
    BoxFuture, Bridge, BridgeMode, BridgeStream, BridgeStreamFrame, BridgeStreamOutgoing,
    DomainEvent, ResolvedConnectionMode, TurnControlDecision,
};
use serde_json::{Value, json};
use sheepcote_core::ports::PrincipalRecord;
use sheepcote_runtime::{
    InstallMode, SessionConfig, SessionHandle, SessionHandler, SessionRegistry, StandardPaths,
    spawn_framed_session,
};
use sheepcote_supervisor::embedded::{
    EmbeddedSupervisor, ResolvedConnectionMode as SupervisorResolvedMode, resolve_connection_mode,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast, mpsc, watch};

const CONTROL_RPC_TIMEOUT: Duration = Duration::from_secs(10);
const BUSINESS_RPC_TIMEOUT: Duration = Duration::from_secs(30);

/// 通道清理守卫：退出流泵时统一向对端发送 Close（若对端未先关）并反注册通道表，防止长连接泄漏。
struct ChannelCleanupGuard {
    sess: SessionHandle,
    channel: u32,
    peer_closed: bool,
}

impl ChannelCleanupGuard {
    fn new(sess: SessionHandle, channel: u32) -> Self {
        Self {
            sess,
            channel,
            peer_closed: false,
        }
    }

    fn mark_peer_closed(&mut self) {
        self.peer_closed = true;
    }
}

impl Drop for ChannelCleanupGuard {
    fn drop(&mut self) {
        if !self.peer_closed {
            self.sess.send_close(self.channel, None);
        }
        self.sess.unregister_channel(self.channel);
    }
}

async fn call_rpc_with_timeout(
    sess: &SessionHandle,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<sheepcote_proto::rpc::RpcResponse> {
    match tokio::time::timeout(timeout, sess.call_rpc(method, params)).await {
        Ok(res) => res.map_err(Into::into),
        Err(_) => bail!("RPC `{method}` 超时（{}s）", timeout.as_secs()),
    }
}

async fn wait_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow() {
            return;
        }
    }
    // 发送端已关闭视为取消
}

async fn run_cancellable<T, F>(
    cancel_rx: &mut watch::Receiver<bool>,
    fut: F,
) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel_rx) => bail!("Cloud 连接已取消"),
        res = fut => res,
    }
}

/// 构造 `Sheepcote` 本地连接时的可选配置（支持 Mode A 托管与 Mode B 嵌入式 detached Worker）。
#[derive(Debug, Clone)]
pub struct LocalWorkerOptions {
    pub config_dir: PathBuf,
    pub connection_mode: ConnectionMode,
    /// 可选覆盖嵌入式 `runtime_dir`（测试隔离用；默认 `$XDG_RUNTIME_DIR/ewe` 或 `<state_dir>/run`）。
    pub embedded_runtime_dir: Option<PathBuf>,
    /// 可选覆盖用于拉起 `_run-worker` 的可执行路径（默认 `std::env::current_exe()`）。
    pub worker_exe: Option<PathBuf>,
    /// 宿主期望的 Worker 版本号（用于版本漂移提示）。
    pub expected_version: String,
}

impl LocalWorkerOptions {
    pub fn new(config_dir: PathBuf, connection_mode: ConnectionMode) -> Self {
        Self {
            config_dir,
            connection_mode,
            embedded_runtime_dir: None,
            worker_exe: None,
            expected_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

struct ClientSessionHandler(Option<Arc<Notify>>);

#[async_trait::async_trait]
impl SessionHandler for ClientSessionHandler {
    async fn on_session_closed(&self, _: u64, _: &str) {
        if let Some(closed) = &self.0 {
            closed.notify_one();
        }
    }

    async fn handle_request(
        &self,
        _session: SessionHandle,
        req: sheepcote_proto::rpc::RpcRequest,
    ) -> sheepcote_proto::rpc::RpcResponse {
        sheepcote_proto::rpc::RpcResponse::err(
            Some(req.id),
            sheepcote_proto::rpc::RpcError::from_kind(
                sheepcote_proto::rpc::ErrorKind::NotFound,
                "client does not serve inbound RPC requests",
            ),
        )
    }
}

pub struct Sheepcote {
    machine_id: RwLock<Option<String>>,
    paths: StandardPaths,
    config_dir: PathBuf,
    sheepcote_dir: PathBuf,
    embedded_runtime_dir: PathBuf,
    worker_exe: Option<PathBuf>,
    expected_version: String,
    configured_connection_mode: ConnectionMode,
    resolved_connection_mode: RwLock<Option<ResolvedConnectionMode>>,
    embedded_supervisor: AsyncMutex<Option<Arc<EmbeddedSupervisor>>>,
    worker_version: RwLock<Option<String>>,
    worker_update_available: AtomicBool,
    ready: watch::Sender<()>,
    endpoint_label: RwLock<String>,
    cloud_url: RwLock<Option<String>>,
    mode: RwLock<BridgeMode>,
    local_registry: SessionRegistry,
    local_session: Mutex<Option<SessionHandle>>,
    cloud_registry: SessionRegistry,
    cloud_session: Mutex<Option<SessionHandle>>,
    domain_events_tx: broadcast::Sender<DomainEvent>,
    handshake: Mutex<Option<HelloResult>>,
    local_cursor: Mutex<Option<EventCursor>>,
    cloud_cursor: Mutex<Option<EventCursor>>,
    cloud_reconnect_cancel: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    local_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    shutdown_requested: AtomicBool,
}

impl Sheepcote {
    /// ewe 状态目录保存客户端凭据及嵌入式 Worker 状态；外部 Mode A 由 `StandardPaths` 决定。
    pub fn new_local_ipc(state_dir: &Path, cloud_url: Option<String>) -> Result<Arc<Self>> {
        let mode = super::daemon::connection_mode_from_env()?;
        Self::new_with_options(
            state_dir,
            cloud_url,
            LocalWorkerOptions::new(state_dir.to_path_buf(), mode),
        )
    }

    pub fn new_with_options(
        state_dir: &Path,
        cloud_url: Option<String>,
        options: LocalWorkerOptions,
    ) -> Result<Arc<Self>> {
        let mode = match std::env::var("SHEEPCOTE_INSTALL_MODE").as_deref() {
            Ok("system") => InstallMode::System,
            _ => InstallMode::User,
        };
        let paths = StandardPaths::for_mode(mode)?;
        Ok(Self::with_paths_and_options(
            state_dir, cloud_url, paths, options,
        ))
    }

    fn with_paths_and_options(
        state_dir: &Path,
        cloud_url: Option<String>,
        paths: StandardPaths,
        options: LocalWorkerOptions,
    ) -> Arc<Self> {
        let sheepcote_dir = state_dir.join("sheepcote");
        let embedded_runtime_dir = options
            .embedded_runtime_dir
            .unwrap_or_else(|| resolve_embedded_runtime_dir(state_dir));
        let effective_cloud_url = cloud_url.or_else(|| {
            load_client_token(&sheepcote_dir)
                .map(|t| t.cloud_url)
                .filter(|u| !u.trim().is_empty())
        });

        let (domain_events_tx, _) = broadcast::channel(512);
        let endpoint = effective_cloud_url
            .clone()
            .unwrap_or_else(|| "local://worker".to_string());

        Arc::new(Self {
            machine_id: RwLock::new(None),
            paths,
            config_dir: options.config_dir,
            sheepcote_dir,
            embedded_runtime_dir,
            worker_exe: options.worker_exe,
            expected_version: options.expected_version,
            configured_connection_mode: options.connection_mode,
            resolved_connection_mode: RwLock::new(None),
            embedded_supervisor: AsyncMutex::new(None),
            worker_version: RwLock::new(None),
            worker_update_available: AtomicBool::new(false),
            ready: watch::channel(()).0,
            endpoint_label: RwLock::new(endpoint),
            cloud_url: RwLock::new(effective_cloud_url),
            mode: RwLock::new(BridgeMode::LocalOnly),
            local_registry: SessionRegistry::new(),
            local_session: Mutex::new(None),
            cloud_registry: SessionRegistry::new(),
            cloud_session: Mutex::new(None),
            domain_events_tx,
            handshake: Mutex::new(None),
            local_cursor: Mutex::new(None),
            cloud_cursor: Mutex::new(None),
            cloud_reconnect_cancel: Mutex::new(None),
            local_task: Mutex::new(None),
            shutdown_requested: AtomicBool::new(false),
        })
    }

    pub fn subscribe_ready(&self) -> watch::Receiver<()> {
        self.ready.subscribe()
    }

    pub fn mode(&self) -> BridgeMode {
        *self.mode.read().unwrap()
    }

    pub fn connection_mode(&self) -> Option<ResolvedConnectionMode> {
        *self.resolved_connection_mode.read().unwrap()
    }

    pub fn worker_version(&self) -> Option<String> {
        self.worker_version.read().unwrap().clone()
    }

    pub fn worker_update_available(&self) -> bool {
        self.worker_update_available.load(Ordering::Acquire)
    }

    pub fn cloud_url(&self) -> Option<String> {
        self.cloud_url.read().unwrap().clone()
    }

    async fn resolve_local_worker(&self, allow_start: bool) -> Result<(PathBuf, String)> {
        let resolved =
            match resolve_connection_mode(self.configured_connection_mode, &self.paths.runtime_dir)
                .await
            {
                SupervisorResolvedMode::ManagedExternal => ResolvedConnectionMode::ManagedExternal,
                SupervisorResolvedMode::EmbeddedLocal => ResolvedConnectionMode::EmbeddedLocal,
            };
        *self.resolved_connection_mode.write().unwrap() = Some(resolved);

        match resolved {
            ResolvedConnectionMode::ManagedExternal => {
                let generation =
                    worker_generation(&self.paths, &self.sheepcote_dir, allow_start).await?;
                Ok((self.paths.runtime_dir.clone(), generation))
            }
            ResolvedConnectionMode::EmbeddedLocal => {
                let generation = if allow_start {
                    let sup = self.get_or_init_embedded_supervisor().await?;
                    let res = sup.ensure_on_demand("worker").await?;
                    if !res.ready {
                        bail!("本机嵌入式 Worker 尚未就绪");
                    }
                    res.generation
                } else {
                    inspect_embedded_worker(&self.embedded_runtime_dir)?
                };
                Ok((self.embedded_runtime_dir.clone(), generation))
            }
        }
    }

    async fn get_or_init_embedded_supervisor(&self) -> Result<Arc<EmbeddedSupervisor>> {
        let mut guard = self.embedded_supervisor.lock().await;
        if let Some(sup) = guard.as_ref() {
            return Ok(Arc::clone(sup));
        }
        let exe = match &self.worker_exe {
            Some(p) => p.clone(),
            None => std::env::current_exe().context("获取当前 ewe 可执行路径失败")?,
        };
        let sup = build_and_register_embedded_worker(
            &self.config_dir,
            &self.sheepcote_dir,
            self.embedded_runtime_dir.clone(),
            &exe,
            &self.expected_version,
        )
        .await?;
        *guard = Some(Arc::clone(&sup));
        Ok(sup)
    }

    /// 首次本地启动才允许拉起本机节点。断线后只附着，不隐式重启也不重发业务请求。
    pub fn start(self: &Arc<Self>, bearer_token: Option<String>) {
        let mut task = self.local_task.lock().unwrap();
        if task.is_some() || self.shutdown_requested.load(Ordering::Acquire) {
            return;
        }
        let cloud = self.cloud_url();
        if let Some(url) = &cloud {
            let saved = load_client_token(&self.sheepcote_dir).filter(|t| t.cloud_url == *url);
            let token = bearer_token.or_else(|| saved.as_ref()?.bearer_token.clone());
            self.spawn_cloud_supervisor(
                url.clone(),
                token,
                saved.and_then(|t| t.cloud_tls_fingerprint),
            );
        }
        let weak = Arc::downgrade(self);
        *task = Some(tokio::spawn(async move {
            let mut first = true;
            let mut delay = 1;
            while let Some(this) = weak.upgrade() {
                let result = async {
                    let (runtime_dir, generation) =
                        this.resolve_local_worker(first && cloud.is_none()).await?;
                    this.attach_worker(&runtime_dir, &generation).await
                }
                .await;
                drop(this);
                match result {
                    Ok(closed) => {
                        delay = 1;
                        closed.notified().await;
                        let Some(this) = weak.upgrade() else { break };
                        this.local_session.lock().unwrap().take();
                        *this.machine_id.write().unwrap() = None;
                        if this.mode() != BridgeMode::CloudConnected {
                            *this.handshake.lock().unwrap() = None;
                            this.notify_connection();
                        }
                        log::warn!("[sheepcote] 本机 Worker 连接已断开，等待重新附着");
                    }
                    Err(err) => {
                        if first && cloud.is_none() {
                            log::warn!("[sheepcote] 本地节点未连接: {err:#}");
                        } else {
                            log::debug!("[sheepcote] 等待本机 Worker: {err:#}");
                        }
                        tokio::time::sleep(Duration::from_secs(delay)).await;
                        delay = (delay * 2).min(15);
                    }
                }
                first = false;
            }
        }));
    }

    async fn attach_worker(
        self: &Arc<Self>,
        runtime_dir: &Path,
        generation: &str,
    ) -> Result<Arc<Notify>> {
        let (transport, hello) = tokio::time::timeout(
            Duration::from_secs(5),
            connect_local_ipc_framed(runtime_dir, "ewe-local"),
        )
        .await
        .context("Worker 握手超时")??;
        let closed = Arc::new(Notify::new());
        let sess = spawn_framed_session(
            PrincipalRecord::local_admin(),
            transport,
            Arc::new(ClientSessionHandler(Some(closed.clone()))),
            self.local_registry.clone(),
            SessionConfig::client_default(),
        );
        sess.set_negotiated_features(hello.features.clone());
        let result = async {
            let status = tokio::time::timeout(
                Duration::from_secs(10),
                sess.call_rpc("system.status", json!({})),
            )
            .await
            .context("等待 Worker system.status 超时")??
            .result
            .context("Worker 未返回状态")?;
            if status["role"] != "worker"
                || status["managed"] != true
                || status["ready"] != true
                || status["draining"] == true
                || status["generation"] != generation
            {
                bail!("Worker 未就绪或代次不一致");
            }
            let running_version = status["version"].as_str().map(str::to_string);
            let update_available = self.connection_mode()
                == Some(ResolvedConnectionMode::EmbeddedLocal)
                && running_version
                    .as_deref()
                    .is_some_and(|v| !v.is_empty() && v != self.expected_version);
            if update_available {
                log::warn!(
                    "[sheepcote] 本机嵌入式 Worker 版本 ({}) 与当前 ewe ({}) 不同；已保留现有连接，待用户确认后再更新",
                    running_version.as_deref().unwrap_or("unknown"),
                    self.expected_version
                );
            }
            *self.worker_version.write().unwrap() = running_version;
            self.worker_update_available
                .store(update_available, Ordering::Release);
            let profiles = tokio::time::timeout(
                Duration::from_secs(10),
                sess.call_rpc("agent.profile_list", json!({})),
            )
            .await
            .context("等待 Worker agent.profile_list 超时")??
            .result
            .context("Worker 未返回节点信息")?;
            let id = profiles["machine_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("缺少 Worker machine_id")?;
            if self
                .local_cursor
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|c| c.epoch_id != hello.epoch_id)
            {
                *self.local_cursor.lock().unwrap() = None;
            }
            self.spawn_event_pump(sess.clone(), false).await?;
            *self.machine_id.write().unwrap() = Some(id.to_string());
            *self.local_session.lock().unwrap() = Some(sess.clone());
            if self.shutdown_requested.load(Ordering::Acquire) {
                bail!("ewe 正在关闭");
            }
            if self.mode() != BridgeMode::CloudConnected {
                *self.endpoint_label.write().unwrap() = format!("local://{id}");
                *self.handshake.lock().unwrap() = Some(hello);
                self.ready.send_replace(());
            }
            Ok(closed)
        }
        .await;
        if result.is_err() {
            sess.close();
        }
        result
    }

    /// ewe 只处理 Cloud 客户端连接；反向隧道属于受管 Worker。
    pub fn spawn_cloud_supervisor(
        self: &Arc<Self>,
        url: String,
        bearer_token: Option<String>,
        tls_fingerprint: Option<String>,
    ) {
        self.stop_cloud_supervisor();
        *self.cloud_url.write().unwrap() = Some(url.clone());

        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        *self.cloud_reconnect_cancel.lock().unwrap() = Some(cancel_tx);

        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let backoffs = [1u64, 2, 5, 15, 30];
            let mut attempt = 0usize;

            loop {
                if *cancel_rx.borrow() {
                    break;
                }
                let Some(this) = weak.upgrade() else {
                    break;
                };

                this.set_mode(BridgeMode::CloudConnecting);

                match this
                    .establish_cloud_session(
                        &url,
                        bearer_token.as_deref(),
                        tls_fingerprint.as_deref(),
                        cancel_rx.clone(),
                    )
                    .await
                {
                    Ok(sess) => {
                        attempt = 0;
                        // 等待 15s 心跳失败或会话关闭，然后进入 CloudDegraded 并继续退避重连
                        let mut ticker = tokio::time::interval(Duration::from_secs(15));
                        ticker.tick().await;
                        loop {
                            tokio::select! {
                                _ = wait_cancelled(&mut cancel_rx) => {
                                    sess.close();
                                    return;
                                }
                                _ = ticker.tick() => {
                                    let ping_ok = if sess.is_closed() {
                                        false
                                    } else {
                                        tokio::select! {
                                            biased;
                                            _ = wait_cancelled(&mut cancel_rx) => {
                                                sess.close();
                                                return;
                                            }
                                            res = call_rpc_with_timeout(
                                                &sess,
                                                "system.ping",
                                                json!({}),
                                                CONTROL_RPC_TIMEOUT,
                                            ) => res.is_ok(),
                                        }
                                    };
                                    if !ping_ok {
                                        if *cancel_rx.borrow() {
                                            sess.close();
                                            return;
                                        }
                                        log::warn!("[sheepcote] Cloud 连接中断，切换至本地降级模式 (CloudDegraded) 并将自动重连");
                                        sess.close();
                                        *this.cloud_session.lock().unwrap() = None;
                                        this.set_mode(BridgeMode::CloudDegraded);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        if *cancel_rx.borrow() {
                            break;
                        }
                        log::warn!(
                            "[sheepcote] 连接 Cloud({url}) 失败（保持本地降级模式，稍后重试）: {err}"
                        );
                        *this.cloud_session.lock().unwrap() = None;
                        this.set_mode(BridgeMode::CloudDegraded);
                    }
                }

                if *cancel_rx.borrow() {
                    break;
                }
                let delay_s = backoffs[attempt.min(backoffs.len() - 1)];
                attempt = attempt.saturating_add(1);
                tokio::select! {
                    _ = cancel_rx.changed() => {}
                    _ = tokio::time::sleep(Duration::from_secs(delay_s)) => {}
                }
            }
        });
    }

    pub fn disconnect_cloud(&self) {
        self.stop_cloud_supervisor();
        if let Some(sess) = self.cloud_session.lock().unwrap().take() {
            sess.close();
        }
        *self.cloud_url.write().unwrap() = None;
        *self.endpoint_label.write().unwrap() = format!(
            "local://{}",
            self.machine_id().as_deref().unwrap_or("worker")
        );
        self.set_mode(BridgeMode::LocalOnly);
    }

    fn stop_cloud_supervisor(&self) {
        if let Some(tx) = self.cloud_reconnect_cancel.lock().unwrap().take() {
            let _ = tx.send(true);
        }
    }

    async fn establish_cloud_session(
        self: &Arc<Self>,
        url: &str,
        bearer_token: Option<&str>,
        tls_fingerprint: Option<&str>,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<SessionHandle> {
        let transport = run_cancellable(&mut cancel_rx, async {
            tokio::time::timeout(
                CONTROL_RPC_TIMEOUT,
                connect_cloud_websocket(url, bearer_token, tls_fingerprint),
            )
            .await
            .context("连接 Cloud WebSocket 超时")?
        })
        .await?;
        let sess = spawn_framed_session(
            PrincipalRecord::local_admin(),
            transport,
            Arc::new(ClientSessionHandler(None)),
            self.cloud_registry.clone(),
            SessionConfig::client_default(),
        );
        let setup_res: Result<HelloResult> = async {
            let hello = run_cancellable(&mut cancel_rx, self.perform_hello(&sess, "ewe-cloud"))
                .await
                .context("Cloud 握手失败或超时")?;
            sess.set_negotiated_features(hello.features.clone());

            // 重连前按 cloud_cursor 补拉遗漏事件（带超时与取消监听，避免卡死在 CloudConnecting）
            let saved_cursor = self.cloud_cursor.lock().unwrap().clone();
            match run_cancellable(
                &mut cancel_rx,
                call_rpc_with_timeout(
                    &sess,
                    "events.poll",
                    json!({ "cursor": saved_cursor }),
                    CONTROL_RPC_TIMEOUT,
                ),
            )
            .await
            {
                Ok(resp) => {
                    if let Some(res) = resp.result {
                        self.ingest_poll_result(&res, true);
                    }
                }
                Err(err) if *cancel_rx.borrow() => return Err(err),
                Err(err) => {
                    log::warn!("[sheepcote] Cloud 重连补拉 events.poll 失败，继续订阅事件流: {err}");
                }
            }

            run_cancellable(&mut cancel_rx, self.spawn_event_pump(sess.clone(), true)).await?;
            Ok(hello)
        }
        .await;
        let hello = match setup_res {
            Ok(hello) => hello,
            Err(err) => {
                sess.close();
                return Err(err);
            }
        };
        if self.shutdown_requested.load(Ordering::Acquire)
            || *cancel_rx.borrow()
            || self.cloud_url().as_deref() != Some(url)
        {
            sess.close();
            bail!("Cloud 连接已取消");
        }
        *self.handshake.lock().unwrap() = Some(hello);
        *self.cloud_session.lock().unwrap() = Some(sess.clone());
        *self.endpoint_label.write().unwrap() = url.to_string();
        self.set_mode(BridgeMode::CloudConnected);
        self.ready.send_replace(());
        Ok(sess)
    }

    async fn perform_hello(&self, sess: &SessionHandle, client_name: &str) -> Result<HelloResult> {
        let params = HelloParams {
            client_name: Some(client_name.to_string()),
            protocol_generation: Some(1),
            features: vec![
                FeatureFlag::FramedBinary,
                FeatureFlag::AutomaticInput,
                FeatureFlag::ResizeNotifications,
                FeatureFlag::LongPoll,
                FeatureFlag::ExecStderrFrame,
            ],
            ..HelloParams::default()
        };
        let resp = call_rpc_with_timeout(
            sess,
            "system.hello",
            serde_json::to_value(params)?,
            CONTROL_RPC_TIMEOUT,
        )
        .await?;
        if let Some(err) = resp.error {
            bail!("system.hello 失败: {} ({})", err.message, err.code);
        }
        let val = resp.result.context("system.hello 返回空 result")?;
        serde_json::from_value(val).context("解析 HelloResult 失败")
    }

    fn record_cursor(&self, is_cloud: bool, env: &EventEnvelope) {
        let cursor = EventCursor {
            epoch_id: env.epoch_id.clone(),
            seq: env.seq,
        };
        if is_cloud {
            *self.cloud_cursor.lock().unwrap() = Some(cursor);
        } else {
            *self.local_cursor.lock().unwrap() = Some(cursor);
        }
    }

    fn ingest_poll_result(&self, res: &Value, is_cloud: bool) {
        if let Some(next_cursor) = res
            .get("next_cursor")
            .and_then(|v| serde_json::from_value::<EventCursor>(v.clone()).ok())
        {
            if is_cloud {
                *self.cloud_cursor.lock().unwrap() = Some(next_cursor);
            } else {
                *self.local_cursor.lock().unwrap() = Some(next_cursor);
            }
        }
        if let Some(events) = res.get("events").and_then(Value::as_array) {
            for item in events {
                if let Ok(env) = serde_json::from_value::<EventEnvelope>(item.clone()) {
                    let _ = self
                        .domain_events_tx
                        .send(event_envelope_to_domain_event(env));
                }
            }
        }
    }

    async fn spawn_event_pump(self: &Arc<Self>, sess: SessionHandle, is_cloud: bool) -> Result<()> {
        let cursor = if is_cloud {
            self.cloud_cursor.lock().unwrap().clone()
        } else {
            self.local_cursor.lock().unwrap().clone()
        };
        let resp = call_rpc_with_timeout(
            &sess,
            "events.subscribe",
            json!({ "cursor": cursor }),
            CONTROL_RPC_TIMEOUT,
        )
        .await?;
        if let Some(err) = resp.error {
            bail!("events.subscribe: {}", err.message);
        }
        let ch = resp
            .result
            .and_then(|v| v["channel"].as_u64())
            .context("缺少事件通道")? as u32;
        let mut rx = sess.register_channel(ch, 64);
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut guard = ChannelCleanupGuard::new(sess.clone(), ch);
            while let Some(frame) = rx.recv().await {
                let Some(this) = weak.upgrade() else { break };
                if frame.kind == FrameKind::Data {
                    sess.send_credit(ch, frame.payload.len() as u32);
                    if let Ok(env) = serde_json::from_slice::<EventEnvelope>(&frame.payload) {
                        this.record_cursor(is_cloud, &env);
                        // 防重放规则：CloudConnected 时暂停消费本地通道事件
                        let current_mode = this.mode();
                        if !is_cloud && current_mode == BridgeMode::CloudConnected {
                            continue;
                        }
                        let _ = this
                            .domain_events_tx
                            .send(event_envelope_to_domain_event(env));
                    }
                } else if frame.kind == FrameKind::Close {
                    guard.mark_peer_closed();
                    break;
                }
            }
        });
        Ok(())
    }

    fn notify_connection(&self) {
        let _ = self
            .domain_events_tx
            .send(DomainEvent::ConnectionStateChanged {
                mode: self.mode(),
                cloud_url: self.cloud_url(),
            });
    }

    fn set_mode(&self, next: BridgeMode) {
        let previous = std::mem::replace(&mut *self.mode.write().unwrap(), next);
        if previous == next {
            return;
        }
        if previous == BridgeMode::CloudConnected && next != BridgeMode::CloudConnected {
            *self.endpoint_label.write().unwrap() = format!(
                "local://{}",
                self.machine_id().as_deref().unwrap_or("worker")
            );
            if self
                .local_session
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| !s.is_closed())
            {
                self.ready.send_replace(());
            }
        }
        self.notify_connection();
    }

    async fn active_session_for_request(&self, params: &Value) -> Result<(SessionHandle, bool)> {
        let mode = self.mode();
        if mode == BridgeMode::CloudConnected {
            if let Some(cloud) = self.cloud_session.lock().unwrap().clone() {
                if !cloud.is_closed() {
                    return Ok((cloud, true));
                }
            }
            self.set_mode(BridgeMode::CloudDegraded);
        }

        // LocalOnly / CloudConnecting / CloudDegraded：校验是否指定了非本机 machine
        if let Some(target_mid) = params.get("machine").and_then(Value::as_str) {
            if !target_mid.is_empty()
                && target_mid != "local"
                && self.machine_id().as_deref() != Some(target_mid)
            {
                bail!("云端离线（当前为本地模式），无法访问远端设备 `{target_mid}`");
            }
        }
        let local = self
            .local_session
            .lock()
            .unwrap()
            .clone()
            .filter(|s| !s.is_closed())
            .context("本机 Worker 未连接，请检查 sheepcote supervisor status")?;
        Ok((local, false))
    }

    pub async fn rpc_call(&self, method: &str, params: Value) -> Result<Value> {
        let (sess, _) = self.active_session_for_request(&params).await?;
        let resp = call_rpc_with_timeout(&sess, method, params, BUSINESS_RPC_TIMEOUT).await?;
        if let Some(err) = resp.error {
            bail!("RPC 错误 {}: {}", err.code, err.message);
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }

    /// 在同一底层 `SessionHandle` 上原子执行流式 RPC 并返回会话绑定的 `BridgeStream`。
    pub async fn open_stream_rpc(&self, method: &str, params: Value) -> Result<BridgeStream> {
        let (sess, _) = self.active_session_for_request(&params).await?;
        let resp = call_rpc_with_timeout(&sess, method, params, BUSINESS_RPC_TIMEOUT).await?;
        if let Some(err) = resp.error {
            bail!("流式 RPC `{method}` 失败 {}: {}", err.code, err.message);
        }
        let channel = resp
            .result
            .as_ref()
            .and_then(|v| v.get("channel"))
            .and_then(Value::as_u64)
            .context("流式 RPC 返回缺少 channel 字段")? as u32;
        if channel == 0 {
            bail!("流式 RPC `{method}` 返回非法 channel 0");
        }

        let mut framed_rx = sess.register_channel(channel, 64);
        let (in_tx, in_rx) = mpsc::unbounded_channel::<BridgeStreamFrame>();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<BridgeStreamOutgoing>();

        // 下行泵：绑定到本次 `sess`，退出时统一 send_close（若对端未关）并 unregister_channel
        let sess_in = sess.clone();
        tokio::spawn(async move {
            let mut guard = ChannelCleanupGuard::new(sess_in.clone(), channel);
            while let Some(frame) = framed_rx.recv().await {
                match frame.kind {
                    FrameKind::Data => {
                        sess_in.send_credit(channel, frame.payload.len() as u32);
                        if in_tx
                            .send(BridgeStreamFrame::Data(frame.payload.to_vec()))
                            .is_err()
                        {
                            break;
                        }
                    }
                    FrameKind::Stderr => {
                        sess_in.send_credit(channel, frame.payload.len() as u32);
                        if in_tx
                            .send(BridgeStreamFrame::Stderr(frame.payload.to_vec()))
                            .is_err()
                        {
                            break;
                        }
                    }
                    FrameKind::Close => {
                        guard.mark_peer_closed();
                        break;
                    }
                    _ => {}
                }
            }
            drop(guard);
            let _ = in_tx.send(BridgeStreamFrame::Closed);
        });

        // 上行泵：严格发送到同一个 `sess` 的 `channel`
        let sess_out = sess.clone();
        tokio::spawn(async move {
            let mut explicit_close = false;
            while let Some(msg) = out_rx.recv().await {
                match msg {
                    BridgeStreamOutgoing::Data(bytes) => {
                        if !sess_out.send_frame_paced(Frame::data(channel, bytes)).await {
                            break;
                        }
                    }
                    BridgeStreamOutgoing::Resize { cols, rows } => {
                        sess_out.send_frame(Frame::resize(channel, cols, rows));
                    }
                    BridgeStreamOutgoing::TurnDecision(decision) => {
                        let frame = turn_decision_to_client_frame(decision);
                        if let Ok(payload) = serde_json::to_vec(&frame) {
                            if !sess_out
                                .send_frame_paced(Frame::data(channel, payload))
                                .await
                            {
                                break;
                            }
                        }
                    }
                    BridgeStreamOutgoing::Close => {
                        sess_out.send_close(channel, None);
                        explicit_close = true;
                        break;
                    }
                }
            }
            if !explicit_close {
                sess_out.send_close(channel, None);
            }
        });

        Ok(BridgeStream::new(channel, out_tx, in_rx))
    }

    pub async fn send_turn_frame(&self, channel: u32, frame: AgentTurnClientFrame) -> Result<()> {
        if channel == 0 {
            bail!("不能向 Channel 0 发送二进制流帧");
        }
        let (sess, _) = self.active_session_for_request(&Value::Null).await?;
        let payload = serde_json::to_vec(&frame)?;
        if !sess.send_frame_paced(Frame::data(channel, payload)).await {
            bail!("流通道 {channel} 发送失败（会话已关闭）");
        }
        Ok(())
    }

    pub async fn poll_events_raw(&self) -> Result<Value> {
        let (sess, is_cloud) = self.active_session_for_request(&Value::Null).await?;
        let cursor = if is_cloud {
            self.cloud_cursor.lock().unwrap().clone()
        } else {
            self.local_cursor.lock().unwrap().clone()
        };
        let resp = call_rpc_with_timeout(
            &sess,
            "events.poll",
            json!({ "cursor": cursor }),
            CONTROL_RPC_TIMEOUT,
        )
        .await?;
        if let Some(err) = resp.error {
            bail!("RPC 错误 {}: {}", err.code, err.message);
        }
        let res = resp.result.unwrap_or(Value::Null);
        if let Some(next_cursor) = res
            .get("next_cursor")
            .and_then(|v| serde_json::from_value::<EventCursor>(v.clone()).ok())
        {
            if is_cloud {
                *self.cloud_cursor.lock().unwrap() = Some(next_cursor);
            } else {
                *self.local_cursor.lock().unwrap() = Some(next_cursor);
            }
        }
        Ok(res)
    }

    pub fn handshake_info(&self) -> Option<HelloResult> {
        self.handshake.lock().unwrap().clone()
    }

    /// 检查上游 `EmbeddedSupervisor` 持久化的 `worker.intent.json` 是否处于用户主动停机状态。
    pub fn is_embedded_user_stopped(&self) -> bool {
        let path = self.embedded_runtime_dir.join("worker.intent.json");
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return false;
        };
        serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v["desired_running"].as_bool())
            .is_some_and(|desired| !desired)
    }

    /// 用户显式确认停止嵌入式 Worker：委托 `EmbeddedSupervisor::stop_service` 持久化
    /// `desired_running = false` 并优雅停止 Worker（不杀 Holder 中的 PTY）。
    pub async fn stop_embedded_worker(&self) -> Result<bool> {
        if self.connection_mode() != Some(ResolvedConnectionMode::EmbeddedLocal) {
            bail!("当前不是嵌入式 Worker 模式，请使用 sheepcote worker stop");
        }
        if let Some(sess) = self.local_session.lock().unwrap().take() {
            sess.close();
        }
        let sup = self.get_or_init_embedded_supervisor().await?;
        sup.stop_service("worker", Duration::from_secs(5)).await?;
        Ok(true)
    }

    /// 用户显式确认更新并重启嵌入式 Worker：委托 `EmbeddedSupervisor::restart_service`
    /// 清除停机意图、优雅停止旧版 Worker（保留兼容 Holder PTY）并按当前版本重新拉起。
    pub async fn update_embedded_worker(self: &Arc<Self>) -> Result<String> {
        if self.connection_mode() != Some(ResolvedConnectionMode::EmbeddedLocal) {
            bail!("当前不是嵌入式 Worker 模式，请使用 sheepcote 管理入口更新");
        }
        if let Some(sess) = self.local_session.lock().unwrap().take() {
            sess.close();
        }
        let sup = self.get_or_init_embedded_supervisor().await?;
        let res = sup
            .restart_service("worker", Duration::from_secs(10))
            .await?;
        if !res.ready {
            bail!("更新后的嵌入式 Worker 尚未就绪");
        }
        self.worker_update_available.store(false, Ordering::Release);
        Ok(res.generation)
    }

    pub fn shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::Release);
        self.stop_cloud_supervisor();
        if let Some(task) = self.local_task.lock().unwrap().take() {
            task.abort();
        }
        self.local_registry.close_all();
        self.cloud_registry.close_all();
    }
}

impl Drop for Sheepcote {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Bridge for Sheepcote {
    fn name(&self) -> &'static str {
        "sheepcote"
    }

    fn endpoint(&self) -> String {
        self.endpoint_label.read().unwrap().clone()
    }

    fn machine_id(&self) -> Option<String> {
        self.machine_id.read().unwrap().clone()
    }

    fn mode(&self) -> BridgeMode {
        self.mode()
    }

    fn connection_mode(&self) -> Option<ResolvedConnectionMode> {
        self.connection_mode()
    }

    fn worker_version(&self) -> Option<String> {
        self.worker_version()
    }

    fn worker_update_available(&self) -> bool {
        self.worker_update_available()
    }

    fn local_runtime_dir(&self) -> Option<PathBuf> {
        match *self.resolved_connection_mode.read().unwrap() {
            Some(ResolvedConnectionMode::ManagedExternal) => Some(self.paths.runtime_dir.clone()),
            _ => Some(self.embedded_runtime_dir.clone()),
        }
    }

    fn rpc(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>> {
        let method = method.to_string();
        Box::pin(async move { self.rpc_call(&method, params).await })
    }

    fn open_stream(&self, method: &str, params: Value) -> BoxFuture<'_, Result<BridgeStream>> {
        let method = method.to_string();
        Box::pin(async move { self.open_stream_rpc(&method, params).await })
    }

    fn send_turn_decision(
        &self,
        channel: u32,
        decision: TurnControlDecision,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.send_turn_frame(channel, turn_decision_to_client_frame(decision))
                .await
        })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
        self.domain_events_tx.subscribe()
    }

    fn poll_events(&self) -> BoxFuture<'_, Result<Value>> {
        Box::pin(async move { self.poll_events_raw().await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sheepcote::SheepcoteModule;
    use ewe_core::host::{HostRegistry, host_methods};
    use sheepcote_core::{config::WorkerConfig, local_transport::LocalEndpointKind};
    use sheepcote_runtime::{SupervisorClient, WorkerRuntime};

    #[tokio::test]
    async fn managed_worker_survives_client_reconnect_and_serves_local_rpc() {
        let dir = std::env::temp_dir().join(format!("ewe-ipc-{}", std::process::id()));
        let paths = StandardPaths::for_custom_root(&dir, InstallMode::User);
        let worker = WorkerRuntime::new_managed(
            "node-a".into(),
            WorkerConfig {
                state_dir: paths.worker_data_dir.clone(),
                ..Default::default()
            },
            paths.runtime_dir.clone(),
            "g1".into(),
            "test".into(),
            SupervisorClient::new(paths.runtime_dir.clone()),
            None,
            None,
            None,
        )
        .unwrap();
        let (sd_tx, sd_rx) = watch::channel(false);
        let runtime_dir = paths.runtime_dir.clone();
        let worker_task = tokio::spawn(async move {
            sheepcote_transport::serve_local_in_dir(
                &runtime_dir,
                LocalEndpointKind::WorkerRpc,
                worker.clone(),
                worker,
                sd_rx,
            )
            .await
            .unwrap();
        });
        tokio::task::yield_now().await;
        let sc1 = Sheepcote::with_paths_and_options(
            &dir,
            None,
            paths.clone(),
            LocalWorkerOptions::new(dir.clone(), ConnectionMode::Managed),
        );
        assert!(
            sc1.attach_worker(&paths.runtime_dir, "stale")
                .await
                .is_err()
        );
        sc1.attach_worker(&paths.runtime_dir, "g1").await.unwrap();
        let first_id = sc1.machine_id().unwrap();
        assert_eq!(first_id, "node-a");
        assert_eq!(sc1.mode(), BridgeMode::LocalOnly);
        assert!(sc1.handshake_info().is_some());

        let profiles = sc1.rpc_call("agent.profile_list", json!({})).await.unwrap();
        assert_eq!(profiles["machine_id"].as_str(), Some(first_id.as_str()));

        let opened = sc1
            .rpc_call(
                "agent.session_open",
                json!({ "profile_id": "pi", "cwd": dir.to_str().unwrap() }),
            )
            .await
            .unwrap();
        let sid = opened["session_id"].as_str().unwrap().to_string();

        let polled = sc1.poll_events_raw().await.unwrap();
        assert!(polled["next_cursor"]["epoch_id"].as_str().is_some());

        // 离线模式显式拒绝远端设备
        let remote_err = sc1
            .rpc_call("terminal.list", json!({ "machine": "m_other_box" }))
            .await
            .unwrap_err();
        assert!(remote_err.to_string().contains("云端离线"));

        // HostRegistry 同时支持 v1.cloud.rpc 与 v1.hub.rpc 兼容别名
        let mut reg = HostRegistry::new();
        reg.register_module(&SheepcoteModule::new(Arc::clone(&sc1)));
        let ping_cloud = reg
            .call(
                host_methods::CLOUD_RPC,
                json!({ "method": "system.ping", "params": {} }),
            )
            .await
            .unwrap();
        let ping_hub = reg
            .call(
                host_methods::HUB_RPC,
                json!({ "method": "system.ping", "params": {} }),
            )
            .await
            .unwrap();
        assert!(ping_cloud["ts_ms"].as_u64().is_some());
        assert!(ping_hub["ts_ms"].as_u64().is_some());

        // 3. 模拟误关第一个 ewe 客户端：drop sc1，再起第二个 ewe 客户端附着同一独立 Worker
        drop(reg);
        drop(sc1);

        let sc2 = Sheepcote::with_paths_and_options(
            &dir,
            None,
            paths.clone(),
            LocalWorkerOptions::new(dir.clone(), ConnectionMode::Managed),
        );
        sc2.attach_worker(&paths.runtime_dir, "g1").await.unwrap();
        assert_eq!(sc2.machine_id().as_deref(), Some(first_id.as_str()));

        // 之前创建的 Agent 会话仍在独立 Worker 中存活！
        let listed = sc2.rpc_call("agent.session_list", json!({})).await.unwrap();
        let items = listed["items"].as_array().unwrap();
        assert!(
            items
                .iter()
                .any(|s| s["session_id"].as_str() == Some(sid.as_str()))
        );

        sc2.shutdown();
        let _ = sd_tx.send(true);
        worker_task.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancelled_cloud_supervisor_does_not_overwrite_local_only_mode() {
        let dir = std::env::temp_dir().join(format!("ewe-cloud-cancel-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = StandardPaths::for_custom_root(&dir, InstallMode::User);
        let sc = Sheepcote::with_paths_and_options(
            &dir,
            None,
            paths,
            LocalWorkerOptions::new(dir.clone(), ConnectionMode::Managed),
        );
        // 触发一个会立即连接失败的 Cloud URL，并在失败落地前立即 disconnect_cloud
        sc.spawn_cloud_supervisor("ws://127.0.0.1:1/ws".to_string(), None, None);
        sc.disconnect_cloud();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(sc.mode(), BridgeMode::LocalOnly);
        sc.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
