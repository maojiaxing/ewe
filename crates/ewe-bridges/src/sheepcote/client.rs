//! `Sheepcote` 桥接运行时：实现 `ewe_core::bridge::Bridge`，负责握手、心跳、OpenRPC 与流多路复用。

use super::protocol::{
    AgentTurnClientFrame, EventEnvelope, FeatureFlag, HelloParams, HelloResult, RpcRequest,
    RpcResponse, WireFrame,
};
use super::transport::SheepcoteTransport;
use anyhow::{Context, Result, bail};
use ewe_core::bridge::{BoxFuture, Bridge, DomainEvent, TurnControlDecision};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};

pub struct Sheepcote {
    transport: Arc<dyn SheepcoteTransport>,
    next_id: AtomicU64,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
    streams: Arc<Mutex<HashMap<u32, mpsc::UnboundedSender<(bool, Vec<u8>)>>>>,
    raw_events_tx: broadcast::Sender<EventEnvelope>,
    domain_events_tx: broadcast::Sender<DomainEvent>,
    handshake: Mutex<Option<HelloResult>>,
    last_cursor: Mutex<Option<Value>>,
}

impl Sheepcote {
    pub fn new(transport: Arc<dyn SheepcoteTransport>) -> Arc<Self> {
        let (raw_events_tx, _) = broadcast::channel(512);
        let (domain_events_tx, _) = broadcast::channel(512);
        let hub = Arc::new(Self {
            transport,
            next_id: AtomicU64::new(1),
            pending: Arc::new(Mutex::new(HashMap::new())),
            streams: Arc::new(Mutex::new(HashMap::new())),
            raw_events_tx,
            domain_events_tx,
            handshake: Mutex::new(None),
            last_cursor: Mutex::new(None),
        });

        // 启动入站帧分流循环（仅在存在 Tokio 运行时上下文时 spawn）
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            if let Some(mut rx) = hub.transport.take_receiver() {
                let weak = Arc::downgrade(&hub);
                handle.spawn(async move {
                    while let Some(frame) = rx.recv().await {
                        let Some(this) = weak.upgrade() else { break };
                        this.handle_inbound(frame);
                    }
                });
            }
        }

        hub
    }

    pub async fn connect(self: &Arc<Self>, client_name: impl Into<String>) -> Result<HelloResult> {
        let params = HelloParams {
            client_name: Some(client_name.into()),
            features: vec![
                FeatureFlag::FramedBinary,
                FeatureFlag::ResizeNotifications,
                FeatureFlag::LongPoll,
                FeatureFlag::ExecStdio,
            ],
            protocol_generation: Some(1),
        };
        let raw = self.rpc_call("system.hello", serde_json::to_value(params)?).await?;
        let hello: HelloResult =
            serde_json::from_value(raw).context("解析 system.hello 返回值失败")?;
        *self.handshake.lock().unwrap() = Some(hello.clone());

        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(15));
            loop {
                ticker.tick().await;
                let Some(this) = weak.upgrade() else { break };
                if let Err(err) = this.rpc_call("system.ping", json!({})).await {
                    log::warn!("sheepcote system.ping 失败: {err}");
                }
            }
        });

        Ok(hello)
    }

    pub async fn rpc_call(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = RpcRequest {
            jsonrpc: "2.0".into(),
            id,
            method: method.to_string(),
            params,
        };
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);

        let wire = serde_json::to_string(&req)?;
        if let Err(e) = self.transport.send(WireFrame::ControlJson(wire)).await {
            self.pending.lock().unwrap().remove(&id);
            return Err(e);
        }

        rx.await.context("RPC 通道已关闭")?
    }

    pub async fn send_turn_frame(&self, channel: u32, frame: AgentTurnClientFrame) -> Result<()> {
        if channel == 0 {
            bail!("不能向 Channel 0 发送二进制流帧");
        }
        let payload = serde_json::to_vec(&frame)?;
        self.transport
            .send(WireFrame::StreamBinary {
                channel,
                is_stderr: false,
                payload,
            })
            .await
    }

    pub fn subscribe_raw_events(&self) -> broadcast::Receiver<EventEnvelope> {
        self.raw_events_tx.subscribe()
    }

    pub async fn poll_events_raw(&self) -> Result<Value> {
        let cursor = self.last_cursor.lock().unwrap().clone();
        let res = self.rpc_call("events.poll", json!({ "cursor": cursor })).await?;
        if let Some(next_cursor) = res.get("next_cursor") {
            *self.last_cursor.lock().unwrap() = Some(next_cursor.clone());
        }
        Ok(res)
    }

    pub fn handshake_info(&self) -> Option<HelloResult> {
        self.handshake.lock().unwrap().clone()
    }

    fn handle_inbound(&self, frame: WireFrame) {
        match frame {
            WireFrame::ControlJson(raw) => {
                if let Ok(resp) = serde_json::from_str::<RpcResponse>(&raw) {
                    if let Some(tx) = self.pending.lock().unwrap().remove(&resp.id) {
                        let outcome = match (resp.result, resp.error) {
                            (_, Some(err)) => {
                                Err(anyhow::anyhow!("RPC 错误 {}: {}", err.code, err.message))
                            }
                            (Some(val), None) => Ok(val),
                            (None, None) => Ok(Value::Null),
                        };
                        let _ = tx.send(outcome);
                    }
                } else if let Ok(ev) = serde_json::from_str::<EventEnvelope>(&raw) {
                    let _ = self.raw_events_tx.send(ev.clone());
                    let _ = self.domain_events_tx.send(ev.into_domain_event());
                }
            }
            WireFrame::StreamBinary {
                channel,
                is_stderr,
                payload,
            } => {
                if let Some(tx) = self.streams.lock().unwrap().get(&channel) {
                    let _ = tx.send((is_stderr, payload));
                }
            }
        }
    }
}

impl Bridge for Sheepcote {
    fn name(&self) -> &'static str {
        "sheepcote"
    }

    fn endpoint(&self) -> &str {
        self.transport.endpoint()
    }

    fn rpc(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>> {
        let method = method.to_string();
        Box::pin(async move { self.rpc_call(&method, params).await })
    }

    fn send_turn_decision(
        &self,
        channel: u32,
        decision: TurnControlDecision,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { self.send_turn_frame(channel, decision.into()).await })
    }

    fn attach_stream(&self, channel: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.streams.lock().unwrap().insert(channel, tx);
        rx
    }

    fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
        self.domain_events_tx.subscribe()
    }

    fn poll_events(&self) -> BoxFuture<'_, Result<Value>> {
        Box::pin(async move { self.poll_events_raw().await })
    }
}
