//! 后端无关的桥接抽象契约（Port）：
//! `ewe-core` 只依赖这里的通用类型与 `Bridge` trait，
//! 具体实现由 `ewe-bridges`（如 `sheepcote`、未来 `herdr`）提供。

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// An admission refusal, not evidence that an existing Turn has stopped.
#[derive(Debug)]
pub struct BridgeBusy {
    pub workspace: bool,
    pub retry_after_ms: Option<u64>,
    pub message: String,
}

impl BridgeBusy {
    pub fn kind(&self) -> &'static str {
        if self.workspace {
            "workspace_busy"
        } else {
            "busy"
        }
    }
}

impl std::fmt::Display for BridgeBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.workspace {
            write!(
                f,
                "工作区被占用（包括只读会话或共享 Git 元数据的 worktree）。请继续原会话，或确认后台任务结束后关闭旧会话、等待热连接释放。并发须使用已授权且写入范围和 Git 元数据均独立的目录。"
            )?;
        } else {
            write!(
                f,
                "会话或执行资源正忙，请先检查正在运行的任务（{}）。",
                self.message
            )?;
        }
        if let Some(ms) = self.retry_after_ms {
            write!(f, "建议至少等待 {ms} ms 后再核对占用。")?;
        }
        Ok(())
    }
}

impl std::error::Error for BridgeBusy {}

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
    /// 空闲/待命态（例如父回合被动中断后，因仍有活跃 Hosted 子任务而在后台等待其完成后自动唤醒）。
    Idle,
    Running,
    WaitingPermission,
    Completed,
    Cancelled,
    /// 宿主或 Worker 失联/重启导致执行被中断（区别于用户主动 Cancelled 与运行异常 Failed）。
    Interrupted,
    Failed,
    /// Worker 崩溃或离线历史不可得导致终态不明，需人工核对实际文件/产物，绝不自动重发。
    Unknown,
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
    /// 取消 ACP 原生子会话（仅在子会话声明 `can_cancel == true` 时有效）
    CancelSubagent {
        session_id: String,
        #[serde(default)]
        reason: Option<String>,
    },
}

/// 桥接层连接运行模式（单机本地 / 云端建连协调中 / 云端在线 / 云端断网降级）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeMode {
    LocalOnly,
    CloudConnecting,
    CloudConnected,
    CloudDegraded,
}

/// 本地节点连接方式解析结果（与 `sheepcote-supervisor` 的 `ResolvedConnectionMode` 对齐）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedConnectionMode {
    ManagedExternal,
    EmbeddedLocal,
}

/// 暴露给 UI / `LiveSnapshotStore` 的桥接连接状态快照
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionSnapshot {
    pub mode: BridgeMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_mode: Option<ResolvedConnectionMode>,
    #[serde(default)]
    pub cloud_url: Option<String>,
    pub endpoint: String,
    #[serde(default)]
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_version: Option<String>,
    #[serde(default)]
    pub worker_update_available: bool,
}

/// 通过 `BridgeStream` 向后端发送的上行帧
#[derive(Debug, Clone)]
pub enum BridgeStreamOutgoing {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    TurnDecision(TurnControlDecision),
    Close,
}

/// 从 `BridgeStream` 接收的下行帧
#[derive(Debug, Clone)]
pub enum BridgeStreamFrame {
    Data(Vec<u8>),
    Stderr(Vec<u8>),
    Closed,
}

/// `BridgeStream` 下行接收端（有界通道 + 可选消费后回补流控额度回调）
pub struct BridgeStreamReceiver {
    rx: mpsc::Receiver<BridgeStreamFrame>,
    on_frame_consumed: Option<Arc<dyn Fn(u32) + Send + Sync>>,
}

impl BridgeStreamReceiver {
    pub fn new(rx: mpsc::Receiver<BridgeStreamFrame>) -> Self {
        Self {
            rx,
            on_frame_consumed: None,
        }
    }

    pub fn with_credit_callback(
        rx: mpsc::Receiver<BridgeStreamFrame>,
        on_frame_consumed: Arc<dyn Fn(u32) + Send + Sync>,
    ) -> Self {
        Self {
            rx,
            on_frame_consumed: Some(on_frame_consumed),
        }
    }

    fn report_consumed(&self, frame: &BridgeStreamFrame) {
        if let Some(cb) = &self.on_frame_consumed {
            let bytes = match frame {
                BridgeStreamFrame::Data(b) | BridgeStreamFrame::Stderr(b) => b.len(),
                BridgeStreamFrame::Closed => 0,
            };
            if bytes > 0 {
                cb(u32::try_from(bytes).unwrap_or(u32::MAX));
            }
        }
    }

    pub async fn recv(&mut self) -> Option<BridgeStreamFrame> {
        let frame = self.rx.recv().await?;
        self.report_consumed(&frame);
        Some(frame)
    }

    pub fn try_recv(
        &mut self,
    ) -> std::result::Result<BridgeStreamFrame, mpsc::error::TryRecvError> {
        let frame = self.rx.try_recv()?;
        self.report_consumed(&frame);
        Ok(frame)
    }

    pub fn is_empty(&self) -> bool {
        self.rx.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rx.len()
    }

    pub fn close(&mut self) {
        self.rx.close();
    }
}

/// 与具体底层会话绑定的全双工流句柄（消除跨会话 channel 号碰撞并支持 PTY / Agent / Exec 流）
pub struct BridgeStream {
    channel: u32,
    tx: mpsc::UnboundedSender<BridgeStreamOutgoing>,
    rx: BridgeStreamReceiver,
}

impl BridgeStream {
    pub fn new(
        channel: u32,
        tx: mpsc::UnboundedSender<BridgeStreamOutgoing>,
        rx: mpsc::Receiver<BridgeStreamFrame>,
    ) -> Self {
        Self {
            channel,
            tx,
            rx: BridgeStreamReceiver::new(rx),
        }
    }

    pub fn new_with_credit_callback(
        channel: u32,
        tx: mpsc::UnboundedSender<BridgeStreamOutgoing>,
        rx: mpsc::Receiver<BridgeStreamFrame>,
        on_frame_consumed: Arc<dyn Fn(u32) + Send + Sync>,
    ) -> Self {
        Self {
            channel,
            tx,
            rx: BridgeStreamReceiver::with_credit_callback(rx, on_frame_consumed),
        }
    }

    pub fn channel(&self) -> u32 {
        self.channel
    }

    pub fn sender(&self) -> mpsc::UnboundedSender<BridgeStreamOutgoing> {
        self.tx.clone()
    }

    pub fn send_data(&self, bytes: Vec<u8>) -> Result<()> {
        self.tx
            .send(BridgeStreamOutgoing::Data(bytes))
            .map_err(|_| anyhow!("流通道 {} 已关闭", self.channel))
    }

    pub fn send_resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.tx
            .send(BridgeStreamOutgoing::Resize { cols, rows })
            .map_err(|_| anyhow!("流通道 {} 已关闭", self.channel))
    }

    pub fn send_turn_decision(&self, decision: TurnControlDecision) -> Result<()> {
        self.tx
            .send(BridgeStreamOutgoing::TurnDecision(decision))
            .map_err(|_| anyhow!("流通道 {} 已关闭", self.channel))
    }

    pub fn close(&self) {
        let _ = self.tx.send(BridgeStreamOutgoing::Close);
    }

    pub async fn recv(&mut self) -> Option<BridgeStreamFrame> {
        self.rx.recv().await
    }

    pub fn into_split(
        self,
    ) -> (
        u32,
        mpsc::UnboundedSender<BridgeStreamOutgoing>,
        BridgeStreamReceiver,
    ) {
        (self.channel, self.tx, self.rx)
    }
}

/// 桥接层向上投递的后端无关领域事件
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DomainEvent {
    ConnectionStateChanged {
        mode: BridgeMode,
        #[serde(default)]
        cloud_url: Option<String>,
    },
    AgentProfilesChanged {
        machine_id: String,
        profiles: Value,
    },
    TerminalStatusChanged {
        machine_id: String,
        terminal_id: String,
        status: TerminalStatus,
        turn: u64,
    },
    TerminalExited {
        machine_id: String,
        terminal_id: String,
        #[serde(default)]
        exit_code: Option<i32>,
        #[serde(default)]
        signal: Option<String>,
    },
    AgentSessionChanged {
        machine_id: String,
        session_id: String,
        profile_id: String,
        #[serde(default)]
        parent_session_id: Option<String>,
        #[serde(default)]
        parent_tool_call_id: Option<String>,
        #[serde(default)]
        role_label: Option<String>,
        #[serde(default)]
        state: String,
    },
    AgentTurnUpdated {
        conversation_id: String,
        turn_id: String,
        state: AgentTurnState,
        #[serde(default)]
        parent_session_id: Option<String>,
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
    fn endpoint(&self) -> String;

    fn machine_id(&self) -> Option<String> {
        None
    }

    fn mode(&self) -> BridgeMode {
        BridgeMode::LocalOnly
    }

    fn connection_mode(&self) -> Option<ResolvedConnectionMode> {
        None
    }

    fn worker_version(&self) -> Option<String> {
        None
    }

    fn worker_update_available(&self) -> bool {
        false
    }

    /// 本机 Worker LocalIpc 目录（供受控编排 MCP 子进程直连本机 Worker）。
    fn local_runtime_dir(&self) -> Option<std::path::PathBuf> {
        None
    }

    /// 通用控制面 RPC 调用
    fn rpc(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>>;

    /// 在同一底层会话上原子执行流式 RPC（如 `agent.turn_attach` / `terminal.attach`）并绑定流通道
    fn open_stream(&self, method: &str, params: Value) -> BoxFuture<'_, Result<BridgeStream>>;

    /// 向流式通道发送 Turn 控制决策（审批/取消；优先使用 `BridgeStream::send_turn_decision`）
    fn send_turn_decision(
        &self,
        channel: u32,
        decision: TurnControlDecision,
    ) -> BoxFuture<'_, Result<()>>;

    /// 订阅规范化后的领域事件
    fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent>;

    /// 断线重连后按游标补拉遗漏事件
    fn poll_events(&self) -> BoxFuture<'_, Result<Value>>;
}
