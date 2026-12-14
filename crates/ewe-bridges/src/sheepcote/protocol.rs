//! 严格对齐 `sheepcote` `schema/current.openrpc.json`（OpenRPC 1.2.6）的核心线协议与通道帧定义。
//!
//! 通用领域枚举（`TerminalStatus`、`AgentTurnState`）直接复用 `ewe_core::bridge`，
//! 仅将 Sheepcote 专属线格式留在本模块内。

pub use ewe_core::bridge::{AgentTurnState, TerminalStatus};
use ewe_core::bridge::{DomainEvent, TurnControlDecision};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CONTROL_CHANNEL: u32 = 0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    pub jsonrpc: String,
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    pub jsonrpc: String,
    pub id: u64,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeatureFlag {
    FramedBinary,
    AutomaticInput,
    ResizeNotifications,
    LongPoll,
    Idempotency,
    ReverseTunnel,
    ExecStdio,
    #[serde(untagged)]
    Other(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HelloParams {
    pub client_name: Option<String>,
    #[serde(default)]
    pub features: Vec<FeatureFlag>,
    pub protocol_generation: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloResult {
    pub epoch_id: String,
    pub features: Vec<FeatureFlag>,
    pub protocol_generation: u32,
    pub server_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PingResult {
    pub ts_ms: u64,
}

/// 通过 `agent.turn_attach` 在 `Ch >= 1` 发送的上行客户端控制帧
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentTurnClientFrame {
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

impl From<TurnControlDecision> for AgentTurnClientFrame {
    fn from(decision: TurnControlDecision) -> Self {
        match decision {
            TurnControlDecision::PermissionResponse {
                request_id,
                allow,
                option_id,
                remember,
            } => Self::PermissionResponse {
                request_id,
                allow,
                option_id,
                remember,
            },
            TurnControlDecision::Cancel { reason } => Self::Cancel { reason },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub seq: Option<u64>,
    pub payload: EventPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventPayload {
    TerminalStatusChanged {
        machine_id: String,
        terminal_id: String,
        status: TerminalStatus,
        turn: u64,
    },
    InboxCancelRequested {
        agent_id: String,
        msg_id: String,
    },
    StoreUpdated {
        key: String,
        #[serde(flatten)]
        extra: Value,
    },
    #[serde(untagged)]
    Other(Value),
}

impl EventEnvelope {
    /// 将 Sheepcote 线协议事件投影为 `ewe-core` 后端无关的 `DomainEvent`
    pub fn into_domain_event(self) -> DomainEvent {
        match self.payload {
            EventPayload::TerminalStatusChanged {
                machine_id,
                terminal_id,
                status,
                turn,
            } => DomainEvent::TerminalStatusChanged {
                machine_id,
                terminal_id,
                status,
                turn,
            },
            EventPayload::StoreUpdated { key, extra } => DomainEvent::StoreUpdated { key, extra },
            EventPayload::InboxCancelRequested { agent_id, msg_id } => DomainEvent::Raw {
                source: "sheepcote".into(),
                payload: serde_json::json!({
                    "type": "inbox_cancel_requested",
                    "agent_id": agent_id,
                    "msg_id": msg_id,
                }),
            },
            EventPayload::Other(v) => DomainEvent::Raw {
                source: "sheepcote".into(),
                payload: v,
            },
        }
    }
}

#[derive(Debug, Clone)]
pub enum WireFrame {
    ControlJson(String),
    StreamBinary {
        channel: u32,
        is_stderr: bool,
        payload: Vec<u8>,
    },
}
