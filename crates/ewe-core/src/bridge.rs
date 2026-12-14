//! 后端无关的桥接抽象契约（Port）：
//! `ewe-core` 只依赖这里的通用类型与 `Bridge` trait，
//! 具体实现由 `ewe-bridges`（如 `sheepcote`、未来 `herdr`）提供。

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use tokio::sync::{broadcast, mpsc};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 终端状态枚举（与主题语义 Token 一一对应）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalStatus {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

/// 托管 Agent Turn 生命周期状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTurnState {
    Running,
    WaitingPermission,
    Completed,
    Cancelled,
    Failed,
}

/// 用户对 Agent 权限请求或运行中 Turn 的控制决策
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnControlDecision {
    PermissionResponse {
        request_id: String,
        allow: bool,
        #[serde(default)]
        option_id: Option<String>,
        #[serde(default)]
        remember: Option<bool>,
    },
    Cancel {
        #[serde(default)]
        reason: Option<String>,
    },
}

/// 桥接层向上投递的后端无关领域事件
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DomainEvent {
    TerminalStatusChanged {
        machine_id: String,
        terminal_id: String,
        status: TerminalStatus,
        turn: u64,
    },
    AgentTurnUpdated {
        conversation_id: String,
        turn_id: String,
        state: AgentTurnState,
        #[serde(default)]
        delta: Option<String>,
    },
    StoreUpdated {
        key: String,
        #[serde(default)]
        extra: Value,
    },
    Raw {
        source: String,
        payload: Value,
    },
}

/// 统一桥接接口：Sheepcote / Herdr / 本地模式均实现该 trait
pub trait Bridge: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    fn endpoint(&self) -> &str;

    /// 通用控制面 RPC 调用
    fn rpc(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>>;

    /// 向流式通道发送 Turn 控制决策（审批/取消）
    fn send_turn_decision(
        &self,
        channel: u32,
        decision: TurnControlDecision,
    ) -> BoxFuture<'_, Result<()>>;

    /// 挂载指定二进制流通道（PTY / Agent Turn / Exec）
    fn attach_stream(&self, channel: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)>;

    /// 订阅规范化后的领域事件
    fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent>;

    /// 断线重连后按游标补拉遗漏事件
    fn poll_events(&self) -> BoxFuture<'_, Result<Value>>;
}
