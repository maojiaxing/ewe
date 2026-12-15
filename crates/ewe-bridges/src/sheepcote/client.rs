//! `Sheepcote` 双模桥接运行时：
//! - 默认通过 `LocalIpc` 附着独立运行的 `ewe --internal-worker`（或外部 `sheepcote core`），
//!   保证误关/重启 `ewe` 桌面窗口时不中断正在运行的终端 PTY、ACP Agent Turn 与 Cloud 反向隧道；
//! - 支持 `LocalOnly` ↔ `CloudConnecting` ↔ `CloudConnected` ↔ `CloudDegraded` 四态状态机、
//!   双游标（`local_cursor` / `cloud_cursor`）对账与后台指数退避自动重连；
//! - 提供会话绑定的 `BridgeStream`（`open_stream`），消除跨会话 channel 号碰撞并支持 PTY/Agent 双向流。

use super::protocol::{
    AgentTurnClientFrame, EventCursor, EventEnvelope, FeatureFlag, Frame, FrameKind, HelloParams,
    HelloResult, event_envelope_to_domain_event, turn_decision_to_client_frame,
};
use super::transport::{
    OwnedChildProcess, connect_cloud_websocket, connect_local_ipc_framed,
    ensure_local_worker_connected, load_client_token, load_node_token, load_or_create_machine_id,
    spawn_worker_for_current_profile,
};
use anyhow::{Context, Result, anyhow, bail};
use ewe_core::bridge::{
    BoxFuture, Bridge, BridgeMode, BridgeStream, BridgeStreamFrame, BridgeStreamOutgoing,
    DomainEvent, TurnControlDecision,
};
use serde_json::{Value, json};
use sheepcote_core::ports::PrincipalRecord;
use sheepcote_runtime::{
    SessionConfig, SessionHandle, SessionHandler, SessionRegistry, spawn_framed_session,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

struct ClientSessionHandler;

#[async_trait::async_trait]
impl SessionHandler for ClientSessionHandler {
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
    machine_id: String,
    sheepcote_dir: PathBuf,
    endpoint_label: RwLock<String>,
    cloud_url: RwLock<Option<String>>,
    mode: RwLock<BridgeMode>,
    local_registry: SessionRegistry,
    local_session: Mutex<Option<SessionHandle>>,
    cloud_registry: SessionRegistry,
    cloud_session: Mutex<Option<SessionHandle>>,
    raw_events_tx: broadcast::Sender<EventEnvelope>,
    domain_events_tx: broadcast::Sender<DomainEvent>,
    handshake: Mutex<Option<HelloResult>>,
    local_cursor: Mutex<Option<EventCursor>>,
    cloud_cursor: Mutex<Option<EventCursor>>,
    cloud_reconnect_cancel: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    owned_worker: Mutex<Option<OwnedChildProcess>>,
    shutdown_requested: AtomicBool,
}

impl Sheepcote {
    /// 同步构造客户端桥接对象（适配 `AppContext::init` 同步路径，绝不在主进程内构造 `WorkerRuntime`）。
    /// 独立 `ewe --internal-worker` 的附着/拉起与可选上云均在 `start_async()` 中完成。
    pub fn new_local_ipc(state_dir: &Path, cloud_url: Option<String>) -> Result<Arc<Self>> {
        let sheepcote_dir = if state_dir.file_name().and_then(|n| n.to_str()) == Some("sheepcote") {
            state_dir.to_path_buf()
        } else {
            state_dir.join("sheepcote")
        };
        let machine_id = match load_node_token(&sheepcote_dir)
            .map(|t| t.machine_id)
            .filter(|s| !s.trim().is_empty())
        {
            Some(mid) => mid,
            None => load_or_create_machine_id(&sheepcote_dir)?,
        };

        let effective_cloud_url = cloud_url.or_else(|| {
            load_client_token(&sheepcote_dir)
                .map(|t| t.cloud_url)
                .filter(|u| !u.trim().is_empty())
        });

        let (raw_events_tx, _) = broadcast::channel(512);
        let (domain_events_tx, _) = broadcast::channel(512);
        let endpoint = effective_cloud_url
            .clone()
            .unwrap_or_else(|| format!("local://{machine_id}"));

        Ok(Arc::new(Self {
            machine_id,
            sheepcote_dir,
            endpoint_label: RwLock::new(endpoint),
            cloud_url: RwLock::new(effective_cloud_url),
            mode: RwLock::new(BridgeMode::LocalOnly),
            local_registry: SessionRegistry::new(),
            local_session: Mutex::new(None),
            cloud_registry: SessionRegistry::new(),
            cloud_session: Mutex::new(None),
            raw_events_tx,
            domain_events_tx,
            handshake: Mutex::new(None),
            local_cursor: Mutex::new(None),
            cloud_cursor: Mutex::new(None),
            cloud_reconnect_cancel: Mutex::new(None),
            owned_worker: Mutex::new(None),
            shutdown_requested: AtomicBool::new(false),
        }))
    }

    pub fn machine_id(&self) -> &str {
        &self.machine_id
    }

    pub fn sheepcote_dir(&self) -> &Path {
        &self.sheepcote_dir
    }

    pub fn mode(&self) -> BridgeMode {
        *self.mode.read().unwrap()
    }

    pub fn cloud_url(&self) -> Option<String> {
        self.cloud_url.read().unwrap().clone()
    }

    /// 在 Tokio 运行时内启动异步初始化：
    /// 1) 附着已有独立 Worker（或按当前构建模式自动拉起 `ewe --internal-worker`：release 为 detached，非 release 随宿主进程一起销毁）并升级为 Framed `LocalIpc` 会话
    /// 2) 订阅本地事件流（推进 `local_cursor`）
    /// 3) 若配置了 `--cloud-url`，触发独立 Worker 上行并启动 Cloud 连接 + 指数退避自动重连循环
    pub async fn start_async(self: &Arc<Self>, bearer_token: Option<String>) -> Result<()> {
        self.start_async_with_spawner(bearer_token, spawn_worker_for_current_profile)
            .await
    }

    /// 同 `start_async`，允许测试自定义 Worker 启动器（如进程内 `serve_local_ipc`）。
    pub async fn start_async_with_spawner<F>(
        self: &Arc<Self>,
        bearer_token: Option<String>,
        spawner: F,
    ) -> Result<()>
    where
        F: FnOnce(&Path) -> Result<Option<OwnedChildProcess>>,
    {
        if self.shutdown_requested.load(Ordering::Acquire) {
            return Ok(());
        }

        let (transport, hello, owned_worker) =
            ensure_local_worker_connected(&self.sheepcote_dir, "ewe-local", spawner).await?;

        if let Some(child) = owned_worker {
            if self.shutdown_requested.load(Ordering::Acquire) {
                drop(child);
                return Ok(());
            }
            *self.owned_worker.lock().unwrap() = Some(child);
            if self.shutdown_requested.load(Ordering::Acquire) {
                if let Some(mut c) = self.owned_worker.lock().unwrap().take() {
                    c.terminate();
                }
                return Ok(());
            }
        }

        let local_sess = spawn_framed_session(
            PrincipalRecord::local_admin(),
            transport,
            Arc::new(ClientSessionHandler),
            self.local_registry.clone(),
            SessionConfig {
                is_initiator: true,
                enable_keepalive: false,
                ..SessionConfig::client_default()
            },
        );
        local_sess.set_negotiated_features(hello.features.clone());
        *self.local_session.lock().unwrap() = Some(local_sess.clone());
        *self.handshake.lock().unwrap() = Some(hello);
        self.spawn_event_pump(local_sess, false);

        let maybe_cloud_url = { self.cloud_url.read().unwrap().clone() };
        if let Some(url) = maybe_cloud_url {
            let saved_tok = load_client_token(&self.sheepcote_dir);
            let token = bearer_token
                .or_else(|| saved_tok.as_ref().and_then(|t| t.bearer_token.clone()));
            let tls_fp = saved_tok
                .as_ref()
                .and_then(|t| t.cloud_tls_fingerprint.clone());
            self.spawn_cloud_supervisor(url, token, tls_fp);
        }
        Ok(())
    }

    /// 动态触发或切换 Cloud 连接（后台协调 Worker 反向隧道 + 客户端 WS + 断网指数退避重连）。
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

                // 若存在 node_token.json，通过 LocalIpc 触发独立 Worker 热重载以拉起反向隧道
                if load_node_token(&this.sheepcote_dir).is_some() {
                    let local_opt = { this.local_session.lock().unwrap().clone() };
                    if let Some(local) = local_opt {
                        let _ = local.call_rpc("system.reload", json!({})).await;
                    }
                }

                match this
                    .establish_cloud_session(
                        &url,
                        bearer_token.as_deref(),
                        tls_fingerprint.as_deref(),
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
                                _ = cancel_rx.changed() => {
                                    if *cancel_rx.borrow() {
                                        sess.close();
                                        return;
                                    }
                                }
                                _ = ticker.tick() => {
                                    if sess.is_closed()
                                        || sess.call_rpc("system.ping", json!({})).await.is_err()
                                    {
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
        *self.endpoint_label.write().unwrap() = format!("local://{}", self.machine_id);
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
    ) -> Result<SessionHandle> {
        let transport = connect_cloud_websocket(url, bearer_token, tls_fingerprint).await?;
        let sess = spawn_framed_session(
            PrincipalRecord::local_admin(),
            transport,
            Arc::new(ClientSessionHandler),
            self.cloud_registry.clone(),
            SessionConfig::client_default(),
        );
        let hello = self.perform_hello(&sess, "ewe-cloud").await?;

        // 若本机已配置反向隧道凭据，短暂等待本机 machine_id 在 Cloud 上线（避免切换瞬间本机报离线）
        if load_node_token(&self.sheepcote_dir).is_some() {
            for _ in 0..10 {
                if let Ok(resp) = sess.call_rpc("machine.list", json!({})).await {
                    let online = resp
                        .result
                        .and_then(|v| v.get("items").and_then(Value::as_array).cloned())
                        .map(|items| {
                            items.iter().any(|m| {
                                m.get("machine_id").and_then(Value::as_str)
                                    == Some(self.machine_id.as_str())
                                    && m.get("online").and_then(Value::as_bool) == Some(true)
                            })
                        })
                        .unwrap_or(false);
                    if online {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }

        // 重连前按 cloud_cursor 补拉遗漏事件
        let saved_cursor = self.cloud_cursor.lock().unwrap().clone();
        if let Ok(resp) = sess
            .call_rpc("events.poll", json!({ "cursor": saved_cursor }))
            .await
        {
            if let Some(res) = resp.result {
                self.ingest_poll_result(&res, true);
            }
        }

        *self.handshake.lock().unwrap() = Some(hello);
        *self.cloud_session.lock().unwrap() = Some(sess.clone());
        *self.endpoint_label.write().unwrap() = url.to_string();
        self.set_mode(BridgeMode::CloudConnected);
        self.spawn_event_pump(sess.clone(), true);
        Ok(sess)
    }

    async fn perform_hello(
        &self,
        sess: &SessionHandle,
        client_name: &str,
    ) -> Result<HelloResult> {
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
        let resp = sess
            .call_rpc("system.hello", serde_json::to_value(params)?)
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
                    let _ = self.raw_events_tx.send(env.clone());
                    let _ = self
                        .domain_events_tx
                        .send(event_envelope_to_domain_event(env));
                }
            }
        }
    }

    fn spawn_event_pump(self: &Arc<Self>, sess: SessionHandle, is_cloud: bool) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let init_cursor = weak.upgrade().and_then(|this| {
                if is_cloud {
                    this.cloud_cursor.lock().unwrap().clone()
                } else {
                    this.local_cursor.lock().unwrap().clone()
                }
            });
            let sub_params = match init_cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let Ok(resp) = sess.call_rpc("events.subscribe", sub_params).await else {
                return;
            };
            let Some(ch) = resp
                .result
                .and_then(|v| v.get("channel").and_then(|c| c.as_u64()))
            else {
                return;
            };
            let mut rx = sess.register_channel(ch as u32, 64);
            while let Some(frame) = rx.recv().await {
                let Some(this) = weak.upgrade() else { break };
                if frame.kind == FrameKind::Data {
                    sess.send_credit(ch as u32, frame.payload.len() as u32);
                    if let Ok(env) = serde_json::from_slice::<EventEnvelope>(&frame.payload) {
                        this.record_cursor(is_cloud, &env);
                        // 防重放规则：CloudConnected 时暂停消费本地通道事件
                        let current_mode = this.mode();
                        if !is_cloud && current_mode == BridgeMode::CloudConnected {
                            continue;
                        }
                        let _ = this.raw_events_tx.send(env.clone());
                        let _ = this
                            .domain_events_tx
                            .send(event_envelope_to_domain_event(env));
                    }
                } else if frame.kind == FrameKind::Close {
                    break;
                }
            }
        });
    }

    fn set_mode(&self, next: BridgeMode) {
        let changed = {
            let mut guard = self.mode.write().unwrap();
            if *guard == next {
                false
            } else {
                *guard = next;
                true
            }
        };
        if changed {
            let _ = self.domain_events_tx.send(DomainEvent::ConnectionStateChanged {
                mode: next,
                cloud_url: self.cloud_url.read().unwrap().clone(),
            });
        }
    }

    async fn ensure_local_session_alive(&self) -> Result<SessionHandle> {
        if let Some(sess) = self.local_session.lock().unwrap().clone() {
            if !sess.is_closed() {
                return Ok(sess);
            }
        }
        // 本地 Worker 若被重启，按需自动重新连回 LocalIpc
        let (transport, hello) = connect_local_ipc_framed(&self.sheepcote_dir, "ewe-local")
            .await
            .or_else(|_| Err(anyhow!("本机独立 Worker LocalIpc 会话已断开且重连失败")))?;
        let local_sess = spawn_framed_session(
            PrincipalRecord::local_admin(),
            transport,
            Arc::new(ClientSessionHandler),
            self.local_registry.clone(),
            SessionConfig {
                is_initiator: true,
                enable_keepalive: false,
                ..SessionConfig::client_default()
            },
        );
        local_sess.set_negotiated_features(hello.features.clone());
        *self.local_session.lock().unwrap() = Some(local_sess.clone());
        *self.handshake.lock().unwrap() = Some(hello);
        Ok(local_sess)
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
            if !target_mid.is_empty() && target_mid != self.machine_id && target_mid != "local" {
                bail!("云端离线（当前为本地模式），无法访问远端设备 `{target_mid}`");
            }
        }
        let local = self.ensure_local_session_alive().await?;
        Ok((local, false))
    }

    pub async fn rpc_call(&self, method: &str, params: Value) -> Result<Value> {
        let (sess, _) = self.active_session_for_request(&params).await?;
        let resp = sess.call_rpc(method, params).await?;
        if let Some(err) = resp.error {
            bail!("RPC 错误 {}: {}", err.code, err.message);
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }

    /// 在同一底层 `SessionHandle` 上原子执行流式 RPC 并返回会话绑定的 `BridgeStream`。
    pub async fn open_stream_rpc(&self, method: &str, params: Value) -> Result<BridgeStream> {
        let (sess, _) = self.active_session_for_request(&params).await?;
        let resp = sess.call_rpc(method, params).await?;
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

        // 下行泵：绑定到本次 `sess`
        let sess_in = sess.clone();
        tokio::spawn(async move {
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
                        let _ = in_tx.send(BridgeStreamFrame::Closed);
                        break;
                    }
                    _ => {}
                }
            }
            let _ = in_tx.send(BridgeStreamFrame::Closed);
        });

        // 上行泵：严格发送到同一个 `sess` 的 `channel`
        let sess_out = sess.clone();
        tokio::spawn(async move {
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
                        break;
                    }
                }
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

    pub fn subscribe_raw_events(&self) -> broadcast::Receiver<EventEnvelope> {
        self.raw_events_tx.subscribe()
    }

    pub async fn poll_events_raw(&self) -> Result<Value> {
        let (sess, is_cloud) = self.active_session_for_request(&Value::Null).await?;
        let cursor = if is_cloud {
            self.cloud_cursor.lock().unwrap().clone()
        } else {
            self.local_cursor.lock().unwrap().clone()
        };
        let resp = sess
            .call_rpc("events.poll", json!({ "cursor": cursor }))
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

    /// 显式关闭本地/云端会话，并在非 release 托管模式下同步销毁由本进程拉起的 Worker 子进程。
    pub fn shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::Release);
        self.stop_cloud_supervisor();
        if let Some(sess) = self.cloud_session.lock().unwrap().take() {
            sess.close();
        }
        if let Some(sess) = self.local_session.lock().unwrap().take() {
            sess.close();
        }
        if let Some(mut child) = self.owned_worker.lock().unwrap().take() {
            child.terminate();
        }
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
        Some(self.machine_id.clone())
    }

    fn mode(&self) -> BridgeMode {
        self.mode()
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

    fn attach_stream(&self, channel: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        let sess_opt = if self.mode() == BridgeMode::CloudConnected {
            self.cloud_session.lock().unwrap().clone()
        } else {
            self.local_session.lock().unwrap().clone()
        };
        if let Some(sess) = sess_opt {
            let mut framed_rx = sess.register_channel(channel, 64);
            tokio::spawn(async move {
                while let Some(frame) = framed_rx.recv().await {
                    match frame.kind {
                        FrameKind::Data => {
                            sess.send_credit(channel, frame.payload.len() as u32);
                            if tx.send((false, frame.payload.to_vec())).is_err() {
                                break;
                            }
                        }
                        FrameKind::Stderr => {
                            sess.send_credit(channel, frame.payload.len() as u32);
                            if tx.send((true, frame.payload.to_vec())).is_err() {
                                break;
                            }
                        }
                        FrameKind::Close => break,
                        _ => {}
                    }
                }
            });
        }
        rx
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
    use crate::sheepcote::{SheepcoteModule, run_internal_worker};
    use ewe_core::host::{HostRegistry, host_methods};

    #[tokio::test]
    async fn standalone_worker_survives_client_reconnect_and_serves_local_ipc_rpc() {
        let dir = std::env::temp_dir().join(format!("ewe_bridge_ipc_test_{}", ulid::Ulid::new()));
        let sheepcote_dir = dir.join("sheepcote");
        std::fs::create_dir_all(&sheepcote_dir).unwrap();

        // 1. 启动独立的 LocalIpc Worker 任务（模拟 detached `ewe --internal-worker`）
        let (sd_tx, sd_rx) = tokio::sync::watch::channel(false);
        let worker_dir = sheepcote_dir.clone();
        let worker_task = tokio::spawn(async move {
            let _ = run_internal_worker(&worker_dir, None, sd_rx).await;
        });

        // 2. 第一个 ewe 客户端连接、创建本地 Agent 会话并验证 RPC + 别名
        let sc1 = Sheepcote::new_local_ipc(&dir, None).unwrap();
        let first_id = sc1.machine_id().to_string();
        assert!(first_id.starts_with("m_"));

        sc1.start_async_with_spawner(None, |_| Ok(None)).await.unwrap();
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

        let sc2 = Sheepcote::new_local_ipc(&dir, None).unwrap();
        assert_eq!(sc2.machine_id(), first_id);
        sc2.start_async_with_spawner(None, |_| Ok(None)).await.unwrap();

        // 之前创建的 Agent 会话仍在独立 Worker 中存活！
        let listed = sc2.rpc_call("agent.session_list", json!({})).await.unwrap();
        let items = listed["items"].as_array().unwrap();
        assert!(items.iter().any(|s| s["session_id"].as_str() == Some(sid.as_str())));

        let _ = sd_tx.send(true);
        let _ = worker_task.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
