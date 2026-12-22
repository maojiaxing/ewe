//! 通用 Agent 对话与 Turn 状态机（Conversation 后端内核）：
//! - 维护跨布局/跨端一致的 `Conversation`、消息记录、流式增量、`AgentTurnState` 与待审批队列；
//! - 维护当前激活会话（`active_conversation_id`）与按最近活跃排序的会话列表（供 Sidebar Recents 与 Conversation 联动）；
//! - 发送消息时结合 `Project` 指令与 `@bot` 配置装配上下文；
//! - 向 `HostRegistry` 注册 `v1.agent.{send,cancel,approve,history,active.get,active.set,delete}` 供 Mods 调用。

use crate::{
    bot::BotStore,
    bridge::{
        AgentTurnState, Bridge, BridgeStream, BridgeStreamFrame, BridgeStreamOutgoing,
        TurnControlDecision,
    },
    copy_store::{backup_corrupt_file, write_atomic},
    host::{HostModule, HostRegistry, host_methods},
    project::ProjectStore,
    snapshot::{LiveSnapshotStore, topics},
};
use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

static TURN_SEQ: AtomicU64 = AtomicU64::new(1);
static SESSION_SEQ: AtomicU64 = AtomicU64::new(2);
static UPDATE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns a strictly monotonic Unix-epoch millisecond timestamp for session ordering and UI recency.
fn next_update_seq() -> u64 {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1);
    let mut prev = UPDATE_SEQ.load(Ordering::Relaxed);
    loop {
        let next = now_ms.max(prev.saturating_add(1));
        match UPDATE_SEQ.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => prev = actual,
        }
    }
}

fn next_session_id() -> String {
    format!("session-{}", SESSION_SEQ.fetch_add(1, Ordering::Relaxed))
}

/// 会话工作台归属：普通对话（`chat`）与 Studio 编排（`studio`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionScope {
    Chat,
    Studio,
}

impl SessionScope {
    /// 从原始字符串解析（忽略大小写与前导 `@`），未匹配时返回 `None`。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().trim_start_matches('@').to_ascii_lowercase().as_str() {
            "chat" => Some(SessionScope::Chat),
            "studio" => Some(SessionScope::Studio),
            _ => None,
        }
    }
}

/// 存量无显式 `scope` 会话的 Studio 兜底判定：忽略大小写与前导 `@` 后是否为 ewe 系 Bot 标签。
fn is_studio_bot_tag(tag: Option<&str>) -> bool {
    tag.map(str::trim)
        .map(|t| t.trim_start_matches('@'))
        .is_some_and(|t| t.eq_ignore_ascii_case("ewe") || t.eq_ignore_ascii_case("coordinator"))
}

/// `is_child_of_ewe` 专用：仅匹配 `ewe` 标签（不含 `coordinator`）。
fn is_studio_bot_tag_strict_ewe(tag: Option<&str>) -> bool {
    tag.map(str::trim)
        .map(|t| t.trim_start_matches('@'))
        .is_some_and(|t| t.eq_ignore_ascii_case("ewe"))
}

fn derive_title(text: &str) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("New session");
    let mut chars = first_line.chars();
    let truncated: String = chars.by_ref().take(48).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    User,
    Assistant,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SystemNoticeLevel {
    Info,
    Warning,
    Error,
}

impl SystemNoticeLevel {
    fn from_str_lossy(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("warning" | "warn") => Self::Warning,
            Some("error" | "err") => Self::Error,
            _ => Self::Info,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolSubstep {
    pub label: String,
    #[serde(default = "default_step_status")]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolStep {
    /// 可选工具调用 ID（用于流式更新同一工具步骤的状态/输出）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// 动作类型："command" | "skill" | "subagent" | "fetch" | "search_files" | "search_text" | "search_web" | "read" | "edit" | "other"
    #[serde(default = "default_step_kind")]
    pub kind: String,
    /// 动作动词或描述标题（如 "Listed recent merge commits" / "Read" / "Searched files" / "Ran skill" / "Fetching" / "Running subagent"）
    pub label: String,
    /// 高亮目标对象（如文件名、URL、搜索模式、技能名、子代理任务名）
    #[serde(default)]
    pub target: Option<String>,
    /// 结果摘要元信息（如 "1 file"、"No results"、"3 matches in 1 file"、"(1–145)"）
    #[serde(default)]
    pub meta: Option<String>,
    /// 实际执行的命令行（用于展开渲染 `$ <command>` 语法高亮条）
    #[serde(default)]
    pub command: Option<String>,
    /// 命令或工具的输出内容（支持折叠与滚动查看）
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub detail: String,
    /// 状态："done" | "running" | "failed" | "blocked" | "cancelled"
    #[serde(default = "default_step_status")]
    pub status: String,
    /// 开始时间戳（Unix ms）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    /// 执行耗时（毫秒）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// 可选多步骤时间线明细
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub substeps: Vec<ToolSubstep>,
    /// 关联的子会话 ID（用于 `kind == "subagent"` 卡片点击跳转）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_conversation_id: Option<String>,
}

/// 子 Agent 会话来源（区分后端内生只读子会话与宿主托管可交互子会话）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubagentOrigin {
    /// 外部 ACP 进程内部派生的子 Agent（复用父流或 `session_attach`，只读观测 + 经父通道审批/定向取消）
    EmbeddedReadOnly {
        #[serde(default)]
        parent_turn_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_call_id: Option<String>,
        /// 后端归属的稳定子会话 ID（ACP v2 `subagent_update.sessionId` / `scope_session_id`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_session_id: Option<String>,
        /// 子代理任务角色/目标说明（ACP `subagent_update.description`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        /// 子代理实际工作目录（含 worktree 隔离路径）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// 子会话是否广告了可被定向取消的能力（`capabilities.cancel`）。
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        can_cancel: bool,
        /// 最近一次失败状态携带的错误说明（`state.error.message`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
        /// 是否为异步后台子代理（`state_update.background` 或旧后端启发式）：
        /// 启动工具调用立即返回不代表子代理已完成，父回合结束时也不应强制标 `Completed`。
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        background: bool,
        /// 后台子代理在后端的短标识（极老后端 `ListAgents`/`TaskStop` 兜底用）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        background_agent_id: Option<String>,
    },
    /// Sheepcote 托管独立子 Session（支持独立 steer / cancel / 追问）
    Hosted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_call_id: Option<String>,
    },
}

/// 会话间消息元信息（ACP `session_message`：父→子派发/追问 或 子→父回传）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMessageMeta {
    /// `"incoming"`（收到对端消息）或 `"outgoing"`（发往对端消息）。
    pub direction: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityRecord {
    pub id: String,
    /// "branches" | "landed" | "problems"
    pub kind: String,
    pub tag: String,
    pub summary: String,
    pub timestamp_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
}

fn default_step_kind() -> String {
    "command".to_string()
}

fn default_step_status() -> String {
    "done".to_string()
}

fn default_permission_mode() -> String {
    "manual".to_string()
}

fn estimate_tokens(messages: &[ChatMessage]) -> u64 {
    messages
        .iter()
        .map(|m| {
            let text = m.content.chars().count() as u64 + m.estimate_attachments_chars();
            (text / 3).max(1)
        })
        .sum()
}

/// 用户随消息粘贴/附带的文件附件（已由宿主写盘的文件型引用）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MessageAttachment {
    /// 宿主侧落盘的绝对路径（Worker 沙箱须可读取）。
    pub path: String,
    /// MIME 类型（如 `image/png`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// 原始文件名（展示用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 字节大小。
    #[serde(default)]
    pub size: u64,
}

impl MessageAttachment {
    /// 估算 token 用一个粗略字符数（与 estimate_tokens 同一量级）。
    fn estimate_chars(&self) -> u64 {
        (self.path.len() as u64 + self.size / 1024).max(16)
    }
}

/// v1.agent.send 载荷中的入站附件（base64 字节，尚未落盘）。
struct IncomingAttachment {
    name: String,
    mime: String,
    data: Vec<u8>,
    size: u64,
}

/// 单附件字节上限：64 MiB（协议层 harness 默认图片读盘上限为 10 MiB，
/// 超出时 harness 自动降级为路径文本，因此这里只拦明显异常的载荷）。
const MAX_ATTACHMENT_BYTES: u64 = 64 * 1024 * 1024;

/// 单次消息附件数量上限。
const MAX_ATTACHMENTS_PER_MESSAGE: usize = 10;

/// 清洗附件文件名：保留可读字符，防路径逃逸。
fn sanitize_attachment_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    // 折叠连续点号，消除 ".." 路径逃逸形态。
    let mut collapsed = String::with_capacity(cleaned.len());
    let mut last_dot = false;
    for c in cleaned.chars() {
        if c == '.' {
            if last_dot {
                continue;
            }
            last_dot = true;
        } else {
            last_dot = false;
        }
        collapsed.push(c);
    }
    let trimmed = collapsed.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        "attachment".to_string()
    } else {
        trimmed.chars().take(120).collect()
    }
}

/// MIME 到常见扩展名的窄映射（仅用于缺名附件的默认文件名）。
fn mime_ext(mime: &str) -> String {
    match mime {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "application/json" => "json",
        _ => "bin",
    }
    .to_string()
}

/// 解码附件载荷：支持标准 base64 与 data URL（`data:image/png;base64,…`）。
fn decode_attachment_data(raw: &str) -> Option<Vec<u8>> {
    let payload = raw.trim();
    let b64 = if let Some(rest) = payload.strip_prefix("data:") {
        let idx = rest.find("base64,")?;
        rest[idx + "base64,".len()..].trim()
    } else {
        payload
    };
    base64_decode(b64)
}

/// 无依赖的宽松 base64 解码（容忍空白与缺失 padding）。
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let filtered: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .collect();
    if filtered.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(filtered.len() / 4 * 3 + 3);
    for chunk in filtered.chunks(4) {
        let mut buf = [0u8; 4];
        for (i, &c) in chunk.iter().enumerate() {
            buf[i] = val(c)?;
        }
        let n = chunk.len();
        let mut acc = (buf[0] as u32) << 18 | (buf[1] as u32) << 12;
        out.push((acc >> 16) as u8);
        if n > 2 {
            acc |= (buf[2] as u32) << 6;
            out.push(((acc >> 8) & 0xFF) as u8);
            if n > 3 {
                acc |= buf[3] as u32;
                out.push((acc & 0xFF) as u8);
            }
        }
    }
    Some(out)
}

/// 附件无文本时的兜底正文。
fn describe_attachments(atts: &[IncomingAttachment]) -> &'static str {
    let _ = atts;
    "（随消息附带了文件附件，见下方附件列表）"
}

/// 将入站附件写入宿主 attachments 目录，返回消息元数据。
fn write_attachments(
    dir: &Path,
    incoming: &[IncomingAttachment],
) -> anyhow::Result<Vec<MessageAttachment>> {
    if incoming.len() > MAX_ATTACHMENTS_PER_MESSAGE {
        anyhow::bail!(
            "单条消息最多附带 {MAX_ATTACHMENTS_PER_MESSAGE} 个附件（收到 {} 个）",
            incoming.len()
        );
    }
    if incoming.is_empty() {
        return Ok(Vec::new());
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    std::fs::create_dir_all(dir)
        .with_context(|| format!("创建附件目录失败: {}", dir.display()))?;
    let mut out = Vec::with_capacity(incoming.len());
    for (idx, att) in incoming.iter().enumerate() {
        let file_name = format!("{stamp}-{idx}-{}", att.name);
        let path = dir.join(&file_name);
        std::fs::write(&path, &att.data)
            .with_context(|| format!("写入附件失败: {}", path.display()))?;
        out.push(MessageAttachment {
            path: path.to_string_lossy().into_owned(),
            mime_type: Some(att.mime.clone()),
            name: Some(att.name.clone()),
            size: att.size,
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub role: MessageRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<SystemNoticeLevel>,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_duration_ms: Option<u64>,
    #[serde(default)]
    pub bot_tag: Option<String>,
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub steps: Vec<ToolStep>,
    /// 随消息附带的文件附件（粘贴图片等；落盘路径引用，不内联字节）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<MessageAttachment>,
    /// 本轮模型家族路由溯源（仅记录在助手消息上，供 Inspector 与调试观测）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provenance: Option<crate::model_families::ResolvedModelProvenance>,
    /// 会话间消息元信息（存在时 UI 可标注来源/去向并支持点击跳转对端会话）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_message: Option<SessionMessageMeta>,
}

impl ChatMessage {
    /// 粗略估算附件元数据的 token 字符量。
    pub fn estimate_attachments_chars(&self) -> u64 {
        self.attachments.iter().map(|a| a.estimate_chars()).sum()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingPermission {
    pub request_id: String,
    pub conversation_id: String,
    pub turn_id: String,
    pub channel: u32,
    pub summary: String,
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentModelOption {
    pub model_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentEffortOption {
    pub value: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// 父会话因被动中断（如单回合超时）转入 `Idle` 等待子任务时，允许自动唤醒的最大次数（防死循环）。
pub const MAX_AUTO_RESUME_ATTEMPTS: u8 = 1;

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

#[derive(Debug, Clone)]
pub struct IdleChildSummary {
    pub conversation_id: String,
    pub backend_session_id: Option<String>,
    pub active_turn_id: Option<String>,
    pub role_label: String,
    pub title: String,
    pub state: AgentTurnState,
    pub text_excerpt: Option<String>,
}

#[derive(Debug, Clone)]
pub struct IdleParentResumePlan {
    pub parent_conversation_id: String,
    pub backend_session_id: String,
    pub turn_access: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub subagent_ctx_path: Option<PathBuf>,
    pub children: Vec<IdleChildSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub active_bot_tag: Option<String>,
    /// 用户显式选中的模型家族 ID（如 `fast`、`coding`）；与运行态 `model` 解耦，绝不从 `current_model_id` 反推。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_family: Option<String>,
    /// 用户显式 Pin 的裸模型 ID（逃生舱）；存量历史会话该字段为 `None`，避免被误判为 Pinned。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_model: Option<String>,
    /// 用户在本会话中临时微调的 Effort 覆写（高于家族默认 Effort）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_override: Option<String>,
    /// 最近一轮发消息的模型路由溯源（供右侧 Inspector 展示）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model_provenance: Option<crate::model_families::ResolvedModelProvenance>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub available_models: Vec<AgentModelOption>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub available_efforts: Vec<AgentEffortOption>,
    #[serde(default = "default_permission_mode")]
    pub permission_mode: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub context_tokens: u64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_per_sec: Option<f32>,
    #[serde(default)]
    pub diff_added: u64,
    #[serde(default)]
    pub diff_removed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SessionScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_origin: Option<SubagentOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_label: Option<String>,
    #[serde(default)]
    pub concluded: bool,
    #[serde(default)]
    pub turn_state: Option<AgentTurnState>,
    /// 父回合因被动取消（如超时）而仍有活跃 Hosted 子会话时转入 `Idle` 等待全部子会话完成后自动唤醒。
    #[serde(default, skip_serializing_if = "is_false")]
    pub awaiting_children_resume: bool,
    /// 当前用户交互周期内已触发的自动唤醒次数（用户手动发消息后重置，防无限循环）。
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub auto_resume_count: u8,
    #[serde(default)]
    pub active_turn_id: Option<String>,
    #[serde(default)]
    pub projected_seq: u64,
    #[serde(default)]
    pub session_projected_seq: u64,
    #[serde(default)]
    pub history_incomplete: bool,
    #[serde(default)]
    pub active_channel: Option<u32>,
    #[serde(skip)]
    pub session_channel: Option<u32>,
    #[serde(default)]
    pub backend_session_id: Option<String>,
    #[serde(default)]
    pub machine_id: Option<String>,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub pending_permissions: Vec<PendingPermission>,
}

impl Conversation {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: String::new(),
            updated_at: 0,
            project_id: None,
            active_bot_tag: None,
            model_family: None,
            pinned_model: None,
            effort_override: None,
            last_model_provenance: None,
            model: None,
            available_models: Vec::new(),
            effort: None,
            available_efforts: Vec::new(),
            permission_mode: default_permission_mode(),
            branch: Some("main".to_string()),
            context_tokens: 0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            context_window: None,
            tokens_per_sec: None,
            diff_added: 0,
            diff_removed: 0,
            scope: None,
            parent_conversation_id: None,
            subagent_origin: None,
            role_label: None,
            concluded: false,
            turn_state: None,
            awaiting_children_resume: false,
            auto_resume_count: 0,
            active_turn_id: None,
            projected_seq: 0,
            session_projected_seq: 0,
            history_incomplete: false,
            active_channel: None,
            session_channel: None,
            backend_session_id: None,
            machine_id: None,
            profile_id: None,
            cwd: None,
            messages: Vec::new(),
            pending_permissions: Vec::new(),
        }
    }

    /// 存量无显式 `scope` 会话的 Studio 标记兜底判定（带 `parent_conversation_id` / 子代理来源 /
    /// 非空 `role_label` / ewe 系 `active_bot_tag` 任一即视为 Studio）。
    pub fn has_legacy_studio_marker(&self) -> bool {
        self.parent_conversation_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self.subagent_origin.is_some()
            || self
                .role_label
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || is_studio_bot_tag(self.active_bot_tag.as_deref())
    }
}

/// 仅驻留内存的已授权 DevTools 会话提示上下文（不落盘、不含任何凭据或令牌）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevSessionPromptContext {
    pub instance_id: String,
    pub view_id: String,
    pub block_id: String,
    pub scope: String,
    pub sdk_path: PathBuf,
    pub skill_path: PathBuf,
    /// 私有短期句柄文件路径（仅用于向本机受信任 Worker 构造受限 MCP server，绝不写入提示词或磁盘）。
    pub handle_path: Option<PathBuf>,
}

impl DevSessionPromptContext {
    /// 装配精简的开发会话索引段落（仅提供目标与只读 Skill/SDK 路径，不暴露任何凭据或句柄路径）。
    pub fn format_prompt_section(&self) -> String {
        format!(
            "[DevTools Session]\n\
             Authorized ewe DevTools session (credentials are bound via the MCP session handle; never read human CLI token files or write directly to production config).\n\
             - Target: instanceId={} viewId={} blockId={} scope={}\n\
             - Primary skill (read on demand): {} (sibling skills in same skills/ dir: mod-authoring, ui-spec, ui-inspect)\n\
             - SDK declarations (read-only): {}",
            self.instance_id,
            self.view_id,
            self.block_id,
            self.scope,
            self.skill_path.display(),
            self.sdk_path.display(),
        )
    }

    /// 构造与 Sheepcote `McpServerSpec::Stdio` 兼容的受限 MCP Server 描述（仅当绑定了有效句柄路径时返回）。
    pub fn mcp_server_spec(&self) -> Option<Value> {
        let handle = self.handle_path.as_ref()?;
        let exe = std::env::current_exe().ok()?;
        Some(json!({
            "transport": "stdio",
            "name": "ewe-devtools",
            "command": exe.to_string_lossy(),
            "args": ["dev", "mcp", "--instance", self.instance_id, "--view", self.view_id],
            "env": {
                "EWE_DEV_AGENT_HANDLE": handle.to_string_lossy(),
            }
        }))
    }
}

/// 受控子代理编排最大嵌套深度：0=根会话（如 `@ewe` / 普通会话），1=`@coordinator`，2=叶子执行者（绝不再注入编排 MCP）。
pub const MAX_SUBAGENT_DEPTH: u8 = 2;

fn default_max_subagent_depth() -> u8 {
    MAX_SUBAGENT_DEPTH
}

/// 允许父会话通过 `subagent_spawn(bot_tag: ...)` 派发的受控 Bot 预设（由宿主从 `BotStore` 权威解析）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentBotPreset {
    pub tag: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system_prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_tools: Vec<String>,
    /// 该 Bot 作为子会话启动时，是否允许继续向下派发子代理（受 `depth + 1 < max_depth` 约束）
    #[serde(default)]
    pub can_spawn_subagents: bool,
    /// 该 Bot 自身未禁写时，允许在只读总控（如 `@ewe`）委派下以 `workspace` 权限启动
    #[serde(default)]
    pub allow_workspace_access: bool,
    /// Bot frontmatter 声明的 `model_family` / `family`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_family: Option<String>,
    /// Bot frontmatter 显式固定的裸模型 `model`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_model: Option<String>,
    /// Bot frontmatter 声明的默认 `effort` / `thinking`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// 受控子代理编排 MCP（`ewe subagent mcp`）运行时上下文文件载荷。
/// 仅保存本机 Worker IPC 目录、当前父会话/回合拓扑与宿主裁定的受控预设，不包含任何凭据；文件权限固定为 0600。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentMcpContext {
    pub runtime_dir: PathBuf,
    pub parent_conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    #[serde(default)]
    pub depth: u8,
    #[serde(default = "default_max_subagent_depth")]
    pub max_depth: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_max_access: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_bots: Vec<SubagentBotPreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev_mcp_spec: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev_prompt_section: Option<String>,
    /// 宿主预解析的全部模型家族快照（离线兜底，并透传给 depth-1 `@coordinator`）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resolved_families: BTreeMap<String, crate::model_families::ResolvedModelProvenance>,
    /// 指向宿主热更新的共享家族解析快照文件路径（depth-0 与 depth-1 共同读取，热重载即时生效）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub families_snapshot_path: Option<PathBuf>,
}

/// 生成受控子代理编排上下文文件路径（落在 Worker `runtime_dir/ewe-subagent-ctx/` 下）。
pub fn subagent_mcp_context_path(runtime_dir: &Path, conversation_id: &str) -> PathBuf {
    let safe: String = conversation_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let name = if safe.is_empty() {
        "session".to_string()
    } else {
        safe
    };
    runtime_dir
        .join("ewe-subagent-ctx")
        .join(format!("{name}.json"))
}

/// 原子写入子代理编排上下文文件，Unix 下严格设置目录 0700 / 文件 0600。
pub fn write_subagent_mcp_context(path: &Path, ctx: &SubagentMcpContext) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec(ctx)?;
    std::fs::write(&tmp, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// 构造与 Sheepcote `McpServerSpec::Stdio` 兼容的受控子代理编排 MCP 描述（仅注入根会话）。
pub fn subagent_mcp_server_spec(context_path: &Path) -> Option<Value> {
    let exe = std::env::current_exe().ok()?;
    Some(json!({
        "transport": "stdio",
        "name": "ewe-subagent",
        "command": exe.to_string_lossy(),
        "args": ["subagent", "mcp"],
        "env": {
            "EWE_SUBAGENT_CONTEXT": context_path.to_string_lossy(),
        }
    }))
}

fn default_bot_policies() -> HashMap<String, (Vec<String>, bool)> {
    let mut map = HashMap::new();
    map.insert(
        "ewe".to_string(),
        (vec!["write".to_string(), "edit".to_string()], true),
    );
    map.insert(
        "coordinator".to_string(),
        (vec!["write".to_string(), "edit".to_string()], true),
    );
    map
}

#[derive(Debug, Clone)]
struct SubagentFamilyScope {
    machine_id: Option<String>,
    default_profile_id: Option<String>,
    project_root: Option<PathBuf>,
    project_key: Option<String>,
    is_remote: bool,
}

#[derive(Debug)]
pub struct AgentManager {
    conversations: BTreeMap<String, Conversation>,
    active_conversation_id: String,
    persist_path: Option<PathBuf>,
    dev_sessions: HashMap<String, DevSessionPromptContext>,
    /// 内存记录每个会话当前后端 session 绑定时的 `access` 级别（`"read_only"` / `"workspace"`），
    /// 避免在普通会话与只读 `@bot` 之间切换时复用宽松权限的后端 session。
    session_access: HashMap<String, String>,
    /// 内存记录每个会话当前后端 session 绑定时的 DevTools MCP 句柄路径，授权/撤销后触发重开。
    session_mcp_handle: HashMap<String, Option<PathBuf>>,
    /// 内存记录每个会话当前后端 session 绑定时的 `ewe-subagent` MCP 上下文路径，变更时触发重开。
    session_subagent_mcp: HashMap<String, Option<PathBuf>>,
    /// 内存记录每个根会话绑定的子代理编排 MCP 上下文文件路径（删除会话时清理）。
    subagent_mcp_ctx_paths: HashMap<String, PathBuf>,
    /// 内存记录每个已写出的共享子代理家族快照路径及其作用域，供配置热重载时统一刷新（覆盖 depth-0 与 depth-1）。
    subagent_family_scopes: HashMap<PathBuf, SubagentFamilyScope>,
    /// 可选的模型/Effort 两源目录缓存（会话事件自动回填学习）。
    model_catalog: Option<Arc<Mutex<crate::model_families::ModelCatalogStore>>>,
    /// 内存记录每个会话当前激活 Bot 声明的 `disallowedTools`，供审批流兜底硬拦截。
    disallowed_tools: HashMap<String, Vec<String>>,
    /// 内存缓存已解析的 Bot 策略（key = 小写 bot tag，value = `(disallowed_tools, can_spawn_subagents)`），
    /// 供托管子会话建卡时即时写入只读硬拦截与会话访问级别。
    bot_policies: HashMap<String, (Vec<String>, bool)>,
    /// 内存记录经由本机显式取消（`v1.agent.cancel` / `v1.agent.delete`）中止的 `(conversation_id, turn_id)`，
    /// 用于区分「用户主动取消（严格级联）」与「后端被动取消（如超时，有活跃子会话时父转 Idle）」。
    explicitly_cancelled_turns: HashSet<(String, String)>,
}

impl Default for AgentManager {
    fn default() -> Self {
        Self {
            conversations: BTreeMap::new(),
            active_conversation_id: "session-1".to_string(),
            persist_path: None,
            dev_sessions: HashMap::new(),
            session_access: HashMap::new(),
            session_mcp_handle: HashMap::new(),
            session_subagent_mcp: HashMap::new(),
            subagent_mcp_ctx_paths: HashMap::new(),
            subagent_family_scopes: HashMap::new(),
            model_catalog: None,
            disallowed_tools: HashMap::new(),
            bot_policies: default_bot_policies(),
            explicitly_cancelled_turns: HashSet::new(),
        }
    }
}

impl AgentManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_model_catalog(
        &mut self,
        catalog: Arc<Mutex<crate::model_families::ModelCatalogStore>>,
    ) {
        self.model_catalog = Some(catalog);
    }

    /// 绑定离线本地历史持久化文件（`data_dir/conversations.json`），并恢复已有会话记录。
    pub fn load_or_new(persist_path: impl AsRef<Path>) -> Self {
        let path = persist_path.as_ref().to_path_buf();
        let mut mgr = Self {
            conversations: BTreeMap::new(),
            active_conversation_id: "session-1".to_string(),
            persist_path: Some(path.clone()),
            dev_sessions: HashMap::new(),
            session_access: HashMap::new(),
            session_mcp_handle: HashMap::new(),
            session_subagent_mcp: HashMap::new(),
            subagent_mcp_ctx_paths: HashMap::new(),
            subagent_family_scopes: HashMap::new(),
            model_catalog: None,
            disallowed_tools: HashMap::new(),
            bot_policies: default_bot_policies(),
            explicitly_cancelled_turns: HashSet::new(),
        };
        if let Ok(raw) = std::fs::read_to_string(&path) {
            match serde_json::from_str::<Vec<Conversation>>(&raw) {
                Ok(mut list) => {
                    let mut max_seq = 1u64;
                    for conv in &mut list {
                        // 进程重启后内存通道已失效，需等桥接重连再重新 attach
                        conv.active_channel = None;
                        if let Some(n) = conv
                            .id
                            .strip_prefix("session-")
                            .and_then(|s| s.parse::<u64>().ok())
                        {
                            max_seq = max_seq.max(n);
                        }
                    }
                    SESSION_SEQ.fetch_max(max_seq.saturating_add(1), Ordering::Relaxed);
                    for conv in list {
                        mgr.conversations.insert(conv.id.clone(), conv);
                    }
                    if let Some(latest) = mgr.sessions().first() {
                        mgr.active_conversation_id = latest.id.clone();
                    }
                    if mgr.heal_stale_embedded_subagents() {
                        mgr.save_to_disk();
                    }
                }
                Err(err) => {
                    let backup = backup_corrupt_file(&path);
                    log::error!(
                        "解析历史会话文件 {} 失败 ({err})，已备份至 {:?}",
                        path.display(),
                        backup
                    );
                }
            }
        }
        mgr
    }

    pub fn dev_session_context(&self, conversation_id: &str) -> Option<&DevSessionPromptContext> {
        self.dev_sessions.get(conversation_id)
    }

    pub fn set_dev_session_context(
        &mut self,
        conversation_id: impl Into<String>,
        ctx: DevSessionPromptContext,
    ) {
        self.dev_sessions.insert(conversation_id.into(), ctx);
    }

    pub fn clear_dev_session_context(&mut self, conversation_id: &str) {
        self.dev_sessions.remove(conversation_id);
    }

    pub fn clear_all_dev_session_contexts(&mut self) {
        self.dev_sessions.clear();
    }

    pub fn session_access(&self, conversation_id: &str) -> Option<&str> {
        self.session_access.get(conversation_id).map(String::as_str)
    }

    pub fn set_session_access(
        &mut self,
        conversation_id: impl Into<String>,
        access: impl Into<String>,
    ) {
        self.session_access
            .insert(conversation_id.into(), access.into());
    }

    pub fn disallowed_tools(&self, conversation_id: &str) -> &[String] {
        self.disallowed_tools
            .get(conversation_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn set_disallowed_tools(&mut self, conversation_id: impl Into<String>, tools: Vec<String>) {
        let id = conversation_id.into();
        if tools.is_empty() {
            self.disallowed_tools.remove(&id);
        } else {
            self.disallowed_tools.insert(id, tools);
        }
    }

    /// 更新单个 Bot 的内存策略缓存，供托管子会话建卡时即时生效。
    pub fn cache_bot_policy(&mut self, bot: &crate::bot::Bot) {
        let key = bot.tag.trim().trim_start_matches('@').to_ascii_lowercase();
        if !key.is_empty() {
            self.bot_policies.insert(
                key,
                (
                    bot_disallowed_tools(bot),
                    crate::bot::bot_can_spawn_subagents(bot),
                ),
            );
        }
    }

    /// 启动恢复或 BotStore 更新后，按持久化的 `active_bot_tag` 重建所有会话的只读硬拦截策略，
    /// 避免 ewe 重启后通过 `turn_attach` 续接 `@ewe` / `@coordinator` 回合时丢失 `disallowedTools` 防护，
    /// 并保持 `session_access` 与 `AGENT_SEND` 的编排者会话访问级别一致。
    pub fn sync_bot_policies(&mut self, bots: &BotStore) {
        let mut policies = default_bot_policies();
        for bot in bots.list() {
            let key = bot.tag.trim().trim_start_matches('@').to_ascii_lowercase();
            if !key.is_empty() {
                policies.insert(
                    key,
                    (
                        bot_disallowed_tools(&bot),
                        crate::bot::bot_can_spawn_subagents(&bot),
                    ),
                );
            }
        }
        self.bot_policies = policies;

        let entries: Vec<(String, Option<String>, bool, u8)> = self
            .conversations
            .iter()
            .map(|(id, c)| {
                (
                    id.clone(),
                    c.active_bot_tag.clone(),
                    matches!(c.subagent_origin, Some(SubagentOrigin::Hosted { .. })),
                    self.conversation_depth(id),
                )
            })
            .collect();
        for (conv_id, tag, is_hosted, conv_depth) in entries {
            let resolved = tag.as_deref().and_then(|t| bots.resolve_tag(t));
            let (disallowed, _turn_access, session_access, _allows_spawn) =
                compute_bot_access_policy(resolved.as_ref(), conv_depth);
            self.set_disallowed_tools(conv_id.clone(), disallowed);
            if !(tag.is_none() && is_hosted) {
                self.set_session_access(conv_id, session_access);
            }
        }
    }

    pub fn mark_history_incomplete(&mut self, conversation_id: &str, incomplete: bool) {
        let conv = self.get_or_create(conversation_id);
        if conv.history_incomplete != incomplete {
            conv.history_incomplete = incomplete;
            self.save_to_disk();
        }
    }

    pub fn session_mcp_handle(&self, conversation_id: &str) -> Option<&PathBuf> {
        self.session_mcp_handle
            .get(conversation_id)
            .and_then(Option::as_ref)
    }

    pub fn set_session_mcp_handle(
        &mut self,
        conversation_id: impl Into<String>,
        handle: Option<PathBuf>,
    ) {
        self.session_mcp_handle
            .insert(conversation_id.into(), handle);
    }

    pub fn session_subagent_mcp_entry(&self, conversation_id: &str) -> Option<&Option<PathBuf>> {
        self.session_subagent_mcp.get(conversation_id)
    }

    pub fn set_session_subagent_mcp(
        &mut self,
        conversation_id: impl Into<String>,
        path: Option<PathBuf>,
    ) {
        self.session_subagent_mcp
            .insert(conversation_id.into(), path);
    }

    pub fn prepare_disk_snapshot(&self) -> Option<(PathBuf, Vec<Conversation>)> {
        let path = self.persist_path.clone()?;
        let items: Vec<Conversation> = self
            .conversations
            .values()
            .filter(|c| {
                !c.messages.is_empty()
                    || c.backend_session_id.is_some()
                    || c.active_turn_id.is_some()
            })
            .cloned()
            .collect();
        Some((path, items))
    }

    pub fn save_to_disk(&self) {
        let Some((path, items)) = self.prepare_disk_snapshot() else {
            return;
        };
        write_conversations_snapshot(&path, &items);
    }

    pub fn find_by_backend_session_id(&self, backend_session_id: &str) -> Option<String> {
        if self.conversations.contains_key(backend_session_id) {
            return Some(backend_session_id.to_string());
        }
        self.conversations.values().find_map(|c| {
            (c.backend_session_id.as_deref() == Some(backend_session_id)).then(|| c.id.clone())
        })
    }

    pub fn set_backend_binding(
        &mut self,
        conversation_id: &str,
        backend_session_id: String,
        machine_id: Option<String>,
        profile_id: Option<String>,
        cwd: Option<String>,
    ) {
        let conv = self.get_or_create(conversation_id);
        conv.backend_session_id = Some(backend_session_id);
        if machine_id.is_some() {
            conv.machine_id = machine_id;
        }
        if profile_id.is_some() {
            conv.profile_id = profile_id;
        }
        if cwd.is_some() {
            conv.cwd = cwd;
        }
        self.save_to_disk();
    }

    /// Sheepcote 只重放 seq > after_seq 的事件，未知或不同的 Turn 从头重放。
    pub fn after_seq(&self, conversation_id: &str, turn_id: &str) -> u64 {
        self.conversations
            .get(conversation_id)
            .filter(|c| c.active_turn_id.as_deref() == Some(turn_id))
            .map_or(0, |c| c.projected_seq)
    }

    pub fn set_active_turn_and_channel(
        &mut self,
        conversation_id: &str,
        turn_id: Option<String>,
        channel: Option<u32>,
    ) {
        let cleared_turn = if let Some(tid) = turn_id {
            let conv = self.get_or_create(conversation_id);
            let turn_changed = conv.active_turn_id.as_ref() != Some(&tid);
            if turn_changed {
                conv.projected_seq = 0;
            }
            conv.active_turn_id = Some(tid.clone());
            // 重接后由服务端重推仍有效的审批，旧通道上的审批不能再使用。
            conv.pending_permissions.clear();
            conv.turn_state = Some(AgentTurnState::Running);
            conv.active_channel = channel;
            if turn_changed {
                self.explicitly_cancelled_turns
                    .retain(|(cid, old_tid)| cid != conversation_id || old_tid == &tid);
            }
            Some(tid)
        } else {
            let conv = self.get_or_create(conversation_id);
            conv.active_channel = channel;
            None
        };
        if let Some(tid) = cleared_turn {
            for child in self.conversations.values_mut() {
                if child.parent_conversation_id.as_deref() == Some(conversation_id)
                    && matches!(
                        child.subagent_origin,
                        Some(SubagentOrigin::EmbeddedReadOnly {
                            ref parent_turn_id, ..
                        }) if parent_turn_id == &tid
                    )
                {
                    child.pending_permissions.clear();
                }
            }
        }
    }

    pub fn set_context_tokens(&mut self, conversation_id: &str, tokens: u64) {
        let conv = self.get_or_create(conversation_id);
        if tokens > 0 {
            conv.context_tokens = tokens;
        }
    }

    pub fn push_pending_permission(&mut self, conversation_id: &str, perm: PendingPermission) {
        let conv = self.get_or_create(conversation_id);
        if let Some(existing) = conv
            .pending_permissions
            .iter_mut()
            .find(|p| p.request_id == perm.request_id)
        {
            *existing = perm;
        } else {
            conv.pending_permissions.push(perm);
        }
        conv.turn_state = Some(AgentTurnState::WaitingPermission);
        conv.updated_at = next_update_seq();
    }

    pub fn upsert_tool_step(&mut self, conversation_id: &str, turn_id: &str, mut step: ToolStep) {
        let now = next_update_seq();
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = now;
        if step.started_at.is_none() && step.status.eq_ignore_ascii_case("running") {
            step.started_at = Some(now);
        }
        // 1. 若带有 step.id，优先在当前 turn 已有的助手分段中就地更新（避免因已分段而重复插入）
        if let Some(ref sid) = step.id {
            for msg in conv.messages.iter_mut().rev() {
                if msg.turn_id.as_deref() != Some(turn_id) {
                    break;
                }
                if msg.role == MessageRole::Assistant {
                    if let Some(existing) = msg
                        .steps
                        .iter_mut()
                        .find(|s| s.id.as_deref() == Some(sid.as_str()))
                    {
                        if step.started_at.is_none() {
                            step.started_at = existing.started_at;
                        }
                        if step.duration_ms.is_none() && !step.status.eq_ignore_ascii_case("running")
                        {
                            if let Some(started) = step.started_at {
                                step.duration_ms = Some(now.saturating_sub(started));
                            }
                        }
                        if step.substeps.is_empty() && !existing.substeps.is_empty() {
                            step.substeps = existing.substeps.clone();
                        }
                        if step.child_conversation_id.is_none() {
                            step.child_conversation_id = existing.child_conversation_id.clone();
                        }
                        if step.output.is_none() {
                            step.output = existing.output.clone();
                        }
                        *existing = step;
                        return;
                    }
                }
            }
        }
        // 2. 仅当当前最后一条助手消息尚未输出正文时归入同一阶段；
        //    若已输出阶段性说明文本，则新工具调用开启新的助手分段（与 Claude Desktop 分段风格一致）。
        if let Some(last) = conv.messages.last_mut() {
            if last.role == MessageRole::Assistant
                && last.turn_id.as_deref() == Some(turn_id)
                && last.content.trim().is_empty()
            {
                last.steps.push(step);
                return;
            }
        }
        conv.messages.push(ChatMessage {
            id: format!("msg-a-{}", conv.messages.len() + 1),
            role: MessageRole::Assistant,
            level: None,
            content: String::new(),
            thinking: None,
            thinking_duration_ms: None,
            bot_tag: conv.active_bot_tag.clone(),
            turn_id: Some(turn_id.to_string()),
            steps: vec![step],
            attachments: Vec::new(),
            model_provenance: conv.last_model_provenance.clone(),
            session_message: None,
        });
    }

    /// 向指定 `tool_call_id` 对应的工具步骤追加流式输出块，返回 `(kind, child_conversation_id)`。
    pub fn append_tool_step_output(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        tool_call_id: &str,
        text: &str,
    ) -> Option<(String, Option<String>)> {
        let conv = self.conversations.get_mut(conversation_id)?;
        for msg in conv.messages.iter_mut().rev() {
            if msg.turn_id.as_deref() != Some(turn_id) {
                break;
            }
            if msg.role == MessageRole::Assistant {
                if let Some(step) = msg
                    .steps
                    .iter_mut()
                    .find(|s| s.id.as_deref() == Some(tool_call_id))
                {
                    step.output.get_or_insert_with(String::new).push_str(text);
                    conv.updated_at = next_update_seq();
                    return Some((step.kind.clone(), step.child_conversation_id.clone()));
                }
            }
        }
        None
    }

    pub fn set_tool_step_status(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        tool_call_id: &str,
        status: &str,
    ) {
        let Some(conv) = self.conversations.get_mut(conversation_id) else {
            return;
        };
        for msg in conv.messages.iter_mut().rev() {
            if msg.turn_id.as_deref() != Some(turn_id) {
                break;
            }
            if msg.role == MessageRole::Assistant {
                if let Some(step) = msg
                    .steps
                    .iter_mut()
                    .find(|s| s.id.as_deref() == Some(tool_call_id))
                {
                    step.status = status.to_string();
                    conv.updated_at = next_update_seq();
                    return;
                }
            }
        }
    }

    pub fn link_tool_step_child(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        tool_call_id: &str,
        child_conversation_id: &str,
    ) {
        let Some(conv) = self.conversations.get_mut(conversation_id) else {
            return;
        };
        for msg in conv.messages.iter_mut().rev() {
            if msg.turn_id.as_deref() != Some(turn_id) {
                break;
            }
            if msg.role == MessageRole::Assistant {
                if let Some(step) = msg
                    .steps
                    .iter_mut()
                    .find(|s| s.id.as_deref() == Some(tool_call_id))
                {
                    step.child_conversation_id = Some(child_conversation_id.to_string());
                    return;
                }
            }
        }
    }

    /// 按确定性幂等键创建或更新后端内生（B 类只读）子会话。
    pub fn ensure_embedded_subagent_conversation(
        &mut self,
        parent_id: &str,
        parent_turn_id: &str,
        tool_call_id: &str,
        title: &str,
        input_summary: Option<&str>,
        status: Option<&str>,
    ) -> String {
        let child_id = embedded_subagent_conversation_id(parent_id, tool_call_id);
        let parent_meta = self.conversations.get(parent_id).map(|p| {
            (
                p.project_id.clone(),
                p.machine_id.clone(),
                p.profile_id.clone(),
                p.cwd.clone(),
                p.branch.clone(),
                p.permission_mode.clone(),
            )
        });
        let (parsed_title, role_label, user_prompt) = parse_subagent_input(title, input_summary);
        let child_turn_id = format!("{parent_turn_id}:{tool_call_id}");
        let now = next_update_seq();

        let inherited_scope = self.inherit_parent_scope(Some(parent_id));
        let conv = self
            .conversations
            .entry(child_id.clone())
            .or_insert_with(|| Conversation::new(child_id.clone()));
        conv.updated_at = now;
        conv.parent_conversation_id = Some(parent_id.to_string());
        if conv.scope.is_none() {
            conv.scope = Some(inherited_scope);
        }
        let (
            prev_native_sid,
            prev_desc,
            prev_cwd,
            prev_can_cancel,
            prev_error,
            prev_background,
            prev_bg_agent_id,
        ) = match &conv.subagent_origin {
            Some(SubagentOrigin::EmbeddedReadOnly {
                native_session_id,
                description,
                cwd,
                can_cancel,
                error_message,
                background,
                background_agent_id,
                ..
            }) => (
                native_session_id.clone(),
                description.clone(),
                cwd.clone(),
                *can_cancel,
                error_message.clone(),
                *background,
                background_agent_id.clone(),
            ),
            _ => (None, None, None, false, None, false, None),
        };
        conv.subagent_origin = Some(SubagentOrigin::EmbeddedReadOnly {
            parent_turn_id: parent_turn_id.to_string(),
            parent_tool_call_id: Some(tool_call_id.to_string()),
            native_session_id: prev_native_sid,
            description: prev_desc,
            cwd: prev_cwd,
            can_cancel: prev_can_cancel,
            error_message: prev_error,
            background: prev_background,
            background_agent_id: prev_bg_agent_id,
        });
        conv.active_turn_id = Some(child_turn_id.clone());

        if let Some((project_id, machine_id, profile_id, cwd, branch, permission_mode)) =
            parent_meta
        {
            if conv.project_id.is_none() {
                conv.project_id = project_id;
            }
            if conv.machine_id.is_none() {
                conv.machine_id = machine_id;
            }
            if conv.profile_id.is_none() {
                conv.profile_id = profile_id;
            }
            if conv.cwd.is_none() {
                conv.cwd = cwd;
            }
            if conv.branch.as_deref() == Some("main") && branch.is_some() {
                conv.branch = branch;
            }
            conv.permission_mode = permission_mode;
        }

        let is_generic_title = conv.title.is_empty()
            || conv.title == tool_call_id
            || conv.title.eq_ignore_ascii_case("tool call")
            || conv.title.eq_ignore_ascii_case("subagent");
        if is_generic_title && !parsed_title.is_empty() {
            conv.title = parsed_title;
        }
        if conv.role_label.is_none() && role_label.is_some() {
            conv.role_label = role_label;
        }

        if let Some(prompt) = user_prompt {
            let has_user_msg = conv.messages.iter().any(|m| m.role == MessageRole::User);
            if !has_user_msg {
                conv.messages.insert(
                    0,
                    ChatMessage {
                        id: format!("msg-u-{tool_call_id}"),
                        role: MessageRole::User,
                        level: None,
                        content: prompt,
                        thinking: None,
                        thinking_duration_ms: None,
                        bot_tag: None,
                        turn_id: Some(child_turn_id),
                        steps: Vec::new(),
                        attachments: Vec::new(),
                        model_provenance: None,
                        session_message: None,
                    },
                );
            }
        }

        if let Some(st) = status {
            let mapped = tool_status_to_turn_state(st);
            if conv.pending_permissions.is_empty()
                || matches!(mapped, AgentTurnState::Completed | AgentTurnState::Failed)
            {
                conv.turn_state = Some(mapped);
            }
        } else if conv.turn_state.is_none() {
            conv.turn_state = Some(AgentTurnState::Running);
        }

        child_id
    }

    /// 沿 `parent_conversation_id` 向上追溯当前内生子会话树的根会话 ID（防环上限 16 层）。
    pub fn embedded_root_conversation_id(&self, conversation_id: &str) -> String {
        let mut cur = conversation_id;
        for _ in 0..16 {
            let Some(conv) = self.conversations.get(cur) else {
                break;
            };
            if !matches!(
                conv.subagent_origin,
                Some(SubagentOrigin::EmbeddedReadOnly { .. })
            ) {
                break;
            }
            let Some(pid) = conv.parent_conversation_id.as_deref() else {
                break;
            };
            if pid.is_empty() || pid == cur {
                break;
            }
            cur = pid;
        }
        cur.to_string()
    }

    /// 判断 `conv_id` 是否属于 `root_conv_id` 的内生子会话子树。
    pub fn is_embedded_descendant_of(&self, conv_id: &str, root_conv_id: &str) -> bool {
        if conv_id == root_conv_id {
            return false;
        }
        let Some(conv) = self.conversations.get(conv_id) else {
            return false;
        };
        if !matches!(
            conv.subagent_origin,
            Some(SubagentOrigin::EmbeddedReadOnly { .. })
        ) {
            return false;
        }
        self.embedded_root_conversation_id(conv_id) == root_conv_id
    }

    /// 在 `root_conv_id` 所属内生子会话树中按 `native_session_id` 查找会话 ID。
    pub fn find_embedded_subagent_by_native_session_id(
        &self,
        root_conv_id: &str,
        native_session_id: &str,
    ) -> Option<String> {
        let target = native_session_id.trim();
        if target.is_empty() {
            return None;
        }
        self.conversations
            .values()
            .find(|c| {
                matches!(
                    &c.subagent_origin,
                    Some(SubagentOrigin::EmbeddedReadOnly {
                        native_session_id: Some(sid),
                        ..
                    }) if sid == target
                ) && self.embedded_root_conversation_id(&c.id) == root_conv_id
            })
            .map(|c| c.id.clone())
    }

    /// 在指定直接父会话下按 `parent_tool_call_id` 查找已存在的内生子会话 ID。
    pub fn find_embedded_subagent_by_tool_call(
        &self,
        parent_conv_id: &str,
        tool_call_id: &str,
    ) -> Option<String> {
        self.conversations
            .values()
            .find(|c| {
                c.parent_conversation_id.as_deref() == Some(parent_conv_id)
                    && matches!(
                        &c.subagent_origin,
                        Some(SubagentOrigin::EmbeddedReadOnly {
                            parent_tool_call_id: Some(tc),
                            ..
                        }) if tc == tool_call_id
                    )
            })
            .map(|c| c.id.clone())
    }

    /// 判断 `root_conv_id` 下是否仍有活跃（运行中/待审批/后台）的内生子代理。
    pub fn has_active_embedded_subagents(&self, root_conv_id: &str) -> bool {
        self.conversations.values().any(|c| {
            self.is_embedded_descendant_of(&c.id, root_conv_id)
                && (matches!(
                    c.turn_state,
                    Some(AgentTurnState::Running | AgentTurnState::WaitingPermission)
                ) || matches!(
                    c.subagent_origin,
                    Some(SubagentOrigin::EmbeddedReadOnly {
                        background: true,
                        ..
                    })
                ))
        })
    }

    /// 以 `native_session_id` 为一等身份键创建或更新任意层级的内生只读子会话。
    /// 若此前已由 `tool_call` 创建同工具调用会话，则原地绑定 `native_session_id` 避免重复建行。
    #[allow(clippy::too_many_arguments)]
    pub fn ensure_embedded_subagent_by_session(
        &mut self,
        root_conv_id: &str,
        parent_conv_id: &str,
        parent_turn_id: &str,
        native_session_id: &str,
        parent_tool_call_id: Option<&str>,
        title: Option<&str>,
        description: Option<&str>,
        cwd: Option<&str>,
        can_cancel: Option<bool>,
        state: Option<&str>,
        stop_reason: Option<&str>,
        error_message: Option<&str>,
        background: Option<bool>,
    ) -> String {
        let child_id = self
            .find_embedded_subagent_by_native_session_id(root_conv_id, native_session_id)
            .or_else(|| {
                parent_tool_call_id
                    .and_then(|tc| self.find_embedded_subagent_by_tool_call(parent_conv_id, tc))
            })
            .unwrap_or_else(|| {
                embedded_subagent_session_conversation_id(root_conv_id, native_session_id)
            });

        let parent_meta = self.conversations.get(parent_conv_id).map(|p| {
            (
                p.project_id.clone(),
                p.machine_id.clone(),
                p.profile_id.clone(),
                p.cwd.clone(),
                p.branch.clone(),
                p.permission_mode.clone(),
            )
        });
        let inherited_scope = self.inherit_parent_scope(Some(parent_conv_id));
        let now = next_update_seq();

        let conv = self
            .conversations
            .entry(child_id.clone())
            .or_insert_with(|| Conversation::new(child_id.clone()));
        conv.updated_at = now;
        if parent_conv_id != child_id {
            conv.parent_conversation_id = Some(parent_conv_id.to_string());
        }
        if conv.scope.is_none() {
            conv.scope = Some(inherited_scope);
        }

        let (
            prev_turn_id,
            prev_tc_id,
            prev_desc,
            prev_cwd,
            prev_can_cancel,
            prev_error,
            prev_background,
            prev_bg_agent_id,
        ) = match &conv.subagent_origin {
            Some(SubagentOrigin::EmbeddedReadOnly {
                parent_turn_id: pt,
                parent_tool_call_id: tc,
                description: d,
                cwd: c,
                can_cancel: cc,
                error_message: err,
                background: bg,
                background_agent_id: bgid,
                ..
            }) => (
                pt.clone(),
                tc.clone(),
                d.clone(),
                c.clone(),
                *cc,
                err.clone(),
                *bg,
                bgid.clone(),
            ),
            _ => (String::new(), None, None, None, false, None, false, None),
        };

        let resolved_turn_id = if !parent_turn_id.is_empty() {
            parent_turn_id.to_string()
        } else {
            prev_turn_id
        };
        let resolved_tc_id = parent_tool_call_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(prev_tc_id);
        let resolved_desc = description
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(prev_desc);
        let resolved_cwd = cwd
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(prev_cwd);
        let resolved_can_cancel = can_cancel.unwrap_or(prev_can_cancel);
        let resolved_error = if let Some(err) = error_message {
            let trimmed = err.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        } else if matches!(state, Some("running" | "working" | "busy")) {
            None
        } else {
            prev_error
        };
        let resolved_background = background.unwrap_or(prev_background);

        conv.subagent_origin = Some(SubagentOrigin::EmbeddedReadOnly {
            parent_turn_id: resolved_turn_id.clone(),
            parent_tool_call_id: resolved_tc_id.clone(),
            native_session_id: Some(native_session_id.to_string()),
            description: resolved_desc.clone(),
            cwd: resolved_cwd.clone(),
            can_cancel: resolved_can_cancel,
            error_message: resolved_error.clone(),
            background: resolved_background,
            background_agent_id: prev_bg_agent_id,
        });

        let child_turn_id = if !resolved_turn_id.is_empty() {
            format!("{resolved_turn_id}:{native_session_id}")
        } else {
            format!("session:{native_session_id}")
        };
        if conv.active_turn_id.is_none() || !resolved_turn_id.is_empty() {
            conv.active_turn_id = Some(child_turn_id);
        }

        if let Some((project_id, machine_id, profile_id, p_cwd, branch, permission_mode)) =
            parent_meta
        {
            if conv.project_id.is_none() {
                conv.project_id = project_id;
            }
            if conv.machine_id.is_none() {
                conv.machine_id = machine_id;
            }
            if conv.profile_id.is_none() {
                conv.profile_id = profile_id;
            }
            if let Some(ref explicit_cwd) = resolved_cwd {
                conv.cwd = Some(explicit_cwd.clone());
            } else if conv.cwd.is_none() {
                conv.cwd = p_cwd;
            }
            if conv.branch.as_deref() == Some("main") && branch.is_some() {
                conv.branch = branch;
            }
            conv.permission_mode = permission_mode;
        } else if let Some(ref explicit_cwd) = resolved_cwd {
            conv.cwd = Some(explicit_cwd.clone());
        }

        if let Some(raw_title) = title.map(str::trim).filter(|s| !s.is_empty()) {
            conv.title = raw_title.to_string();
        } else if conv.title.is_empty() {
            conv.title = native_session_id.to_string();
        }
        if conv.role_label.is_none() {
            if let Some(ref d) = resolved_desc {
                let first_line = d.lines().next().unwrap_or(d).trim();
                if !first_line.is_empty() && first_line.chars().count() <= 48 {
                    conv.role_label = Some(first_line.to_string());
                }
            }
        }

        let mapped_state = map_subagent_state(state, stop_reason, resolved_error.as_deref());
        if let Some(next_state) = mapped_state {
            if conv.pending_permissions.is_empty()
                || matches!(
                    next_state,
                    AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Cancelled
                )
            {
                conv.turn_state = Some(next_state);
                if matches!(
                    next_state,
                    AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Cancelled
                ) {
                    conv.pending_permissions.clear();
                    if let Some(SubagentOrigin::EmbeddedReadOnly {
                        ref mut background,
                        ref mut can_cancel,
                        ..
                    }) = conv.subagent_origin
                    {
                        *background = false;
                        if can_cancel_override_needed(can_cancel, next_state) {
                            *can_cancel = false;
                        }
                    }
                }
            }
        } else if conv.turn_state.is_none() {
            conv.turn_state = Some(AgentTurnState::Running);
        }

        let parent_step_status = mapped_state.map(turn_state_to_step_status);
        if let (Some(tc_id), Some(step_status)) = (resolved_tc_id, parent_step_status) {
            self.set_latest_tool_step_status(parent_conv_id, &tc_id, step_status);
        }

        child_id
    }

    /// 写入或更新流式下发的 `user_message`（子会话入站任务/追问），替换启发式首句占位。
    pub fn upsert_stream_user_message(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        message_id: &str,
        text: &str,
    ) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        let msg_id = format!("um-{message_id}");
        if let Some(existing) = conv.messages.iter_mut().find(|m| m.id == msg_id) {
            existing.content = text.to_string();
            conv.context_tokens = estimate_tokens(&conv.messages);
            return;
        }
        // 若此前仅靠父工具入参硬拆出了合成首条 `msg-u-*` 且尚未出现真实 user_message，优先原地替换避免重复。
        if !conv.messages.iter().any(|m| m.id.starts_with("um-")) {
            if let Some(synth) = conv
                .messages
                .iter_mut()
                .find(|m| m.role == MessageRole::User && m.id.starts_with("msg-u-"))
            {
                synth.id = msg_id;
                synth.content = text.to_string();
                conv.context_tokens = estimate_tokens(&conv.messages);
                return;
            }
        }
        conv.messages.push(ChatMessage {
            id: msg_id,
            role: MessageRole::User,
            level: None,
            content: text.to_string(),
            thinking: None,
            thinking_duration_ms: None,
            bot_tag: None,
            turn_id: Some(turn_id.to_string()),
            steps: Vec::new(),
            attachments: Vec::new(),
            model_provenance: None,
            session_message: None,
        });
        conv.context_tokens = estimate_tokens(&conv.messages);
    }

    pub fn append_stream_user_message_chunk(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        message_id: &str,
        text: &str,
    ) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        let msg_id = format!("um-{message_id}");
        if let Some(existing) = conv.messages.iter_mut().find(|m| m.id == msg_id) {
            existing.content.push_str(text);
            conv.context_tokens = estimate_tokens(&conv.messages);
            return;
        }
        conv.messages.push(ChatMessage {
            id: msg_id,
            role: MessageRole::User,
            level: None,
            content: text.to_string(),
            thinking: None,
            thinking_duration_ms: None,
            bot_tag: None,
            turn_id: Some(turn_id.to_string()),
            steps: Vec::new(),
            attachments: Vec::new(),
            model_provenance: None,
            session_message: None,
        });
        conv.context_tokens = estimate_tokens(&conv.messages);
    }

    /// 写入或更新 ACP `session_message`（父→子指令/追问 或 子→父结果回传）。
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_session_message(
        &mut self,
        root_conv_id: &str,
        conversation_id: &str,
        turn_id: &str,
        message_id: &str,
        sender_session_id: Option<&str>,
        recipient_session_id: Option<&str>,
        text: Option<&str>,
    ) {
        let is_subagent_conv = self.conversations.get(conversation_id).is_some_and(|c| {
            matches!(
                c.subagent_origin,
                Some(SubagentOrigin::EmbeddedReadOnly { .. })
            )
        });
        let self_native_sid = self.conversations.get(conversation_id).and_then(|c| {
            match &c.subagent_origin {
                Some(SubagentOrigin::EmbeddedReadOnly {
                    native_session_id, ..
                }) => native_session_id.clone(),
                _ => c.backend_session_id.clone(),
            }
        });
        let is_outgoing = self_native_sid
            .as_deref()
            .is_some_and(|sid| sender_session_id == Some(sid))
            || (!is_subagent_conv
                && recipient_session_id.is_some_and(|rsid| {
                    self.find_embedded_subagent_by_native_session_id(root_conv_id, rsid)
                        .is_some()
                }));
        let direction = if is_outgoing { "outgoing" } else { "incoming" }.to_string();
        let peer_sid = if is_outgoing {
            recipient_session_id
        } else {
            sender_session_id
        };
        let peer_conv_id = peer_sid.and_then(|sid| {
            self.find_embedded_subagent_by_native_session_id(root_conv_id, sid)
                .or_else(|| {
                    let parent_id = self
                        .conversations
                        .get(conversation_id)
                        .and_then(|c| c.parent_conversation_id.clone());
                    if is_subagent_conv {
                        parent_id.or_else(|| Some(root_conv_id.to_string()))
                    } else {
                        None
                    }
                })
        });
        let peer_title = peer_conv_id.as_deref().and_then(|pid| {
            self.conversations
                .get(pid)
                .map(|c| {
                    if !c.title.trim().is_empty() {
                        c.title.clone()
                    } else {
                        c.id.clone()
                    }
                })
        });

        let meta = SessionMessageMeta {
            direction: direction.clone(),
            sender_session_id: sender_session_id.map(str::to_string),
            recipient_session_id: recipient_session_id.map(str::to_string),
            peer_conversation_id: peer_conv_id,
            peer_title,
        };
        // 子会话收到的入站派发/追问以 User 角色呈现，自然切分多轮对话；其他方向以 System 卡片呈现不打断回合分组。
        let role = if is_subagent_conv && direction == "incoming" {
            MessageRole::User
        } else {
            MessageRole::System
        };

        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        let msg_id = format!("sm-{message_id}");
        if let Some(existing) = conv.messages.iter_mut().find(|m| m.id == msg_id) {
            if let Some(t) = text {
                existing.content = t.to_string();
            }
            existing.session_message = Some(meta);
            conv.context_tokens = estimate_tokens(&conv.messages);
            return;
        }
        // 子会话首次收到入站 session_message 时，若有合成的 `msg-u-*` 占位且内容一致或为空则替换。
        if is_subagent_conv
            && direction == "incoming"
            && !conv.messages.iter().any(|m| m.id.starts_with("sm-"))
        {
            if let Some(synth) = conv
                .messages
                .iter_mut()
                .find(|m| m.role == MessageRole::User && m.id.starts_with("msg-u-"))
            {
                synth.id = msg_id;
                if let Some(t) = text {
                    synth.content = t.to_string();
                }
                synth.session_message = Some(meta);
                conv.context_tokens = estimate_tokens(&conv.messages);
                return;
            }
        }
        conv.messages.push(ChatMessage {
            id: msg_id,
            role,
            level: None,
            content: text.unwrap_or("").to_string(),
            thinking: None,
            thinking_duration_ms: None,
            bot_tag: None,
            turn_id: Some(turn_id.to_string()),
            steps: Vec::new(),
            attachments: Vec::new(),
            model_provenance: None,
            session_message: Some(meta),
        });
        conv.context_tokens = estimate_tokens(&conv.messages);
    }

    pub fn append_session_message_chunk(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        message_id: &str,
        text: &str,
    ) {
        let is_subagent_conv = self.conversations.get(conversation_id).is_some_and(|c| {
            matches!(
                c.subagent_origin,
                Some(SubagentOrigin::EmbeddedReadOnly { .. })
            )
        });
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        let msg_id = format!("sm-{message_id}");
        if let Some(existing) = conv.messages.iter_mut().find(|m| m.id == msg_id) {
            existing.content.push_str(text);
            conv.context_tokens = estimate_tokens(&conv.messages);
            return;
        }
        conv.messages.push(ChatMessage {
            id: msg_id,
            role: if is_subagent_conv {
                MessageRole::User
            } else {
                MessageRole::System
            },
            level: None,
            content: text.to_string(),
            thinking: None,
            thinking_duration_ms: None,
            bot_tag: None,
            turn_id: Some(turn_id.to_string()),
            steps: Vec::new(),
            attachments: Vec::new(),
            model_provenance: None,
            session_message: Some(SessionMessageMeta {
                direction: "incoming".to_string(),
                sender_session_id: None,
                recipient_session_id: None,
                peer_conversation_id: None,
                peer_title: None,
            }),
        });
        conv.context_tokens = estimate_tokens(&conv.messages);
    }

    /// 消费 `state_updated.background` 快照，维护根会话下所有后台子代理的运行态与收口态。
    pub fn sync_background_work_snapshot(
        &mut self,
        root_conv_id: &str,
        items: &[Value],
    ) -> bool {
        let mut active_sids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut active_tcs: std::collections::HashSet<String> = std::collections::HashSet::new();
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("subagent") => {
                    if let Some(sid) = item.get("session_id").and_then(Value::as_str) {
                        active_sids.insert(sid.to_string());
                    }
                }
                Some("tool_call") => {
                    if let Some(tc) = item.get("tool_call_id").and_then(Value::as_str) {
                        active_tcs.insert(tc.to_string());
                    }
                }
                _ => {}
            }
        }

        let descendant_ids: Vec<String> = self
            .conversations
            .keys()
            .filter(|cid| self.is_embedded_descendant_of(cid, root_conv_id))
            .cloned()
            .collect();
        let now = next_update_seq();
        let mut changed = false;
        let mut step_updates: Vec<(String, String, &'static str)> = Vec::new();

        for cid in descendant_ids {
            let Some(child) = self.conversations.get_mut(&cid) else {
                continue;
            };
            let Some(SubagentOrigin::EmbeddedReadOnly {
                ref parent_tool_call_id,
                ref native_session_id,
                ref mut background,
                ..
            }) = child.subagent_origin
            else {
                continue;
            };
            let is_active_bg = native_session_id
                .as_deref()
                .is_some_and(|sid| active_sids.contains(sid))
                || parent_tool_call_id
                    .as_deref()
                    .is_some_and(|tc| active_tcs.contains(tc));
            if is_active_bg {
                if !*background {
                    *background = true;
                    changed = true;
                }
                if child.turn_state != Some(AgentTurnState::WaitingPermission)
                    && child.turn_state != Some(AgentTurnState::Running)
                {
                    child.turn_state = Some(AgentTurnState::Running);
                    child.updated_at = now;
                    changed = true;
                }
            } else if *background {
                *background = false;
                if matches!(child.turn_state, None | Some(AgentTurnState::Running)) {
                    child.turn_state = Some(AgentTurnState::Completed);
                    child.updated_at = now;
                    if let (Some(pid), Some(tc)) = (
                        child.parent_conversation_id.clone(),
                        parent_tool_call_id.clone(),
                    ) {
                        step_updates.push((pid, tc, "done"));
                    }
                }
                changed = true;
            }
        }

        for (pid, tc, st) in step_updates {
            self.set_latest_tool_step_status(&pid, &tc, st);
        }
        changed
    }

    pub fn replace_assistant_text(&mut self, conversation_id: &str, turn_id: &str, text: &str) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        if let Some(last) = conv.messages.last_mut() {
            if last.role == MessageRole::Assistant && last.turn_id.as_deref() == Some(turn_id) {
                last.content = text.to_string();
                conv.context_tokens = estimate_tokens(&conv.messages);
                return;
            }
        }
        conv.messages.push(ChatMessage {
            id: format!("msg-a-{}", conv.messages.len() + 1),
            role: MessageRole::Assistant,
            level: None,
            content: text.to_string(),
            thinking: None,
            thinking_duration_ms: None,
            bot_tag: conv.active_bot_tag.clone(),
            turn_id: Some(turn_id.to_string()),
            steps: Vec::new(),
            attachments: Vec::new(),
            model_provenance: conv.last_model_provenance.clone(),
            session_message: None,
        });
        conv.context_tokens = estimate_tokens(&conv.messages);
    }

    pub fn replace_assistant_thinking(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        text: &str,
    ) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        if let Some(last) = conv.messages.last_mut() {
            if last.role == MessageRole::Assistant && last.turn_id.as_deref() == Some(turn_id) {
                last.thinking = Some(text.to_string());
                return;
            }
        }
        conv.messages.push(ChatMessage {
            id: format!("msg-a-{}", conv.messages.len() + 1),
            role: MessageRole::Assistant,
            level: None,
            content: String::new(),
            thinking: Some(text.to_string()),
            thinking_duration_ms: None,
            bot_tag: conv.active_bot_tag.clone(),
            turn_id: Some(turn_id.to_string()),
            steps: Vec::new(),
            attachments: Vec::new(),
            model_provenance: conv.last_model_provenance.clone(),
            session_message: None,
        });
    }

    /// 标记内生子会话为异步后台子代理（如 Pi `Agent` `run_in_background: true`），
    /// 并记录后台短 ID 以便后续通过 `ListAgents`/`TaskStop` 同步终态。
    pub fn mark_embedded_subagent_background(
        &mut self,
        child_id: &str,
        background_agent_id: Option<String>,
    ) {
        let Some(conv) = self.conversations.get_mut(child_id) else {
            return;
        };
        if let Some(SubagentOrigin::EmbeddedReadOnly {
            ref mut background,
            background_agent_id: ref mut existing_id,
            ..
        }) = conv.subagent_origin
        {
            *background = true;
            if background_agent_id.is_some() {
                *existing_id = background_agent_id;
            }
        }
        conv.turn_state = Some(AgentTurnState::Running);
        conv.updated_at = next_update_seq();
    }

    /// 根据父会话中 `ListAgents` / `TaskStop` 等工具输出，同步内生后台子代理的真实状态。
    pub fn sync_embedded_background_subagents_from_tool(
        &mut self,
        parent_id: &str,
        title: &str,
        input_summary: Option<&str>,
        output: Option<&str>,
    ) -> bool {
        let tl = title.trim().to_ascii_lowercase();
        let mut updates: Vec<(String, AgentTurnState)> = Vec::new();

        if tl == "listagents" || tl.ends_with(":listagents") || tl.contains("list_agents") {
            if let Some(out) = output {
                updates.extend(parse_list_agents_statuses(out));
            }
        } else if tl == "taskstop" || tl.ends_with(":taskstop") || tl.contains("task_stop") {
            if let Some(id) = extract_task_stop_agent_id(input_summary, output) {
                updates.push((id, AgentTurnState::Cancelled));
            }
        }

        if updates.is_empty() {
            return false;
        }

        let now = next_update_seq();
        let mut step_updates: Vec<(String, &'static str)> = Vec::new();
        let mut changed = false;

        for child in self.conversations.values_mut() {
            if child.parent_conversation_id.as_deref() != Some(parent_id) {
                continue;
            }
            let Some(SubagentOrigin::EmbeddedReadOnly {
                ref parent_tool_call_id,
                ref mut background,
                ref mut background_agent_id,
                ..
            }) = child.subagent_origin
            else {
                continue;
            };
            let matched = updates.iter().find(|(aid, _)| {
                if background_agent_id.as_deref() == Some(aid.as_str()) {
                    return true;
                }
                // 兼容从旧 conversations.json 恢复的后台子会话（尚未落盘 background_agent_id）
                let paren = format!("({aid})");
                let quoted = format!("\"{aid}\"");
                child.messages.iter().any(|m| {
                    m.role == MessageRole::Assistant
                        && (m.content.contains(&paren) || m.content.contains(&quoted))
                })
            });
            let Some((aid, next_state)) = matched else {
                continue;
            };
            *background = true;
            if background_agent_id.is_none() {
                *background_agent_id = Some(aid.clone());
            }
            if child.turn_state != Some(*next_state) {
                child.turn_state = Some(*next_state);
                if *next_state != AgentTurnState::WaitingPermission {
                    child.pending_permissions.clear();
                }
                child.updated_at = now;
                let step_status = turn_state_to_step_status(*next_state);
                if let Some(tc_id) = parent_tool_call_id.clone() {
                    step_updates.push((tc_id, step_status));
                }
                changed = true;
            }
        }

        for (tc_id, step_status) in step_updates {
            self.set_latest_tool_step_status(parent_id, &tc_id, step_status);
        }
        changed
    }

    /// 父回合结束时，将仍处于非终态的内生（B 类）子会话（含多层嵌套孙会话）收敛为终态，防止侧栏永久卡在 working：
    /// - `Completed`：仅收敛同回合的同步子代理，异步后台子代理（`background: true`）独立于父回合生命周期，不得提前标 `done`；
    /// - 非 `Completed`（`Cancelled` / `Failed` / `Unknown`）：同回合（或 `parent_turn_id` 为空时任意回合）的同步与后台子代理一并收敛。
    pub fn converge_embedded_subagents(
        &mut self,
        parent_id: &str,
        parent_turn_id: &str,
        final_state: AgentTurnState,
    ) {
        let descendant_ids: Vec<String> = self
            .conversations
            .keys()
            .filter(|cid| self.is_embedded_descendant_of(cid, parent_id))
            .cloned()
            .collect();
        let now = next_update_seq();
        let is_completed = final_state == AgentTurnState::Completed;
        let mut step_updates: Vec<(String, String)> = Vec::new();
        for cid in descendant_ids {
            let Some(child) = self.conversations.get_mut(&cid) else {
                continue;
            };
            let Some(SubagentOrigin::EmbeddedReadOnly {
                parent_turn_id: ref ptid,
                ref parent_tool_call_id,
                background,
                ..
            }) = child.subagent_origin
            else {
                continue;
            };
            let turn_matches = if is_completed {
                ptid.is_empty() || ptid == parent_turn_id
            } else {
                parent_turn_id.is_empty() || ptid.is_empty() || ptid == parent_turn_id
            };
            if !turn_matches || (is_completed && background) {
                continue;
            }
            if matches!(
                child.turn_state,
                None | Some(AgentTurnState::Running) | Some(AgentTurnState::WaitingPermission)
            ) {
                child.turn_state = Some(final_state);
                child.pending_permissions.clear();
                child.active_channel = None;
                child.updated_at = now;
                if let Some(direct_parent_id) = child.parent_conversation_id.clone()
                    && let Some(tc_id) = parent_tool_call_id.as_deref().filter(|s| !s.is_empty())
                {
                    step_updates.push((direct_parent_id, tc_id.to_string()));
                }
            }
        }
        let step_status = turn_state_to_step_status(final_state);
        for (direct_parent_id, tc_id) in step_updates {
            self.set_latest_tool_step_status(&direct_parent_id, &tc_id, step_status);
        }
    }

    /// 递归收敛指定根会话下所有仍处于活跃态的 B 类内生（`EmbeddedReadOnly`）后代子会话
    /// （覆盖直接子会话及嵌套在 Hosted 子会话/孙会话下的后代，无论同步还是 `background: true`），
    /// 并同步更新各自直接父会话中对应的 `ToolStep.status`。
    pub fn converge_embedded_descendants(
        &mut self,
        root_id: &str,
        final_state: AgentTurnState,
    ) -> bool {
        let mut queue = VecDeque::new();
        let mut visited = HashSet::new();
        queue.push_back(root_id.to_string());
        visited.insert(root_id.to_string());

        let mut targets: Vec<(String, String, Option<String>)> = Vec::new();
        while let Some(pid) = queue.pop_front() {
            for c in self.conversations.values() {
                if c.parent_conversation_id.as_deref() != Some(pid.as_str()) {
                    continue;
                }
                if !visited.insert(c.id.clone()) {
                    continue;
                }
                queue.push_back(c.id.clone());
                if let Some(SubagentOrigin::EmbeddedReadOnly {
                    parent_tool_call_id,
                    ..
                }) = &c.subagent_origin
                    && matches!(
                        c.turn_state,
                        None | Some(AgentTurnState::Running)
                            | Some(AgentTurnState::WaitingPermission)
                    )
                {
                    targets.push((c.id.clone(), pid.clone(), parent_tool_call_id.clone()));
                }
            }
        }

        if targets.is_empty() {
            return false;
        }

        let now = next_update_seq();
        let step_status = turn_state_to_step_status(final_state);
        for (child_id, direct_parent_id, tc_id) in targets {
            if let Some(child) = self.conversations.get_mut(&child_id) {
                child.turn_state = Some(final_state);
                child.pending_permissions.clear();
                child.active_channel = None;
                child.updated_at = now;
            }
            if let Some(tc_id) = tc_id.as_deref().filter(|s| !s.is_empty()) {
                self.set_latest_tool_step_status(&direct_parent_id, tc_id, step_status);
            }
        }
        true
    }

    fn heal_latest_tool_step_if_active(
        &mut self,
        parent_id: &str,
        tool_call_id: &str,
        status: &str,
    ) -> bool {
        if tool_call_id.is_empty() {
            return false;
        }
        let Some(conv) = self.conversations.get_mut(parent_id) else {
            return false;
        };
        for msg in conv.messages.iter_mut().rev() {
            if msg.role == MessageRole::Assistant {
                if let Some(step) = msg
                    .steps
                    .iter_mut()
                    .find(|s| s.id.as_deref() == Some(tool_call_id))
                {
                    if matches!(
                        step.status.to_ascii_lowercase().as_str(),
                        "running" | "blocked"
                    ) {
                        step.status = status.to_string();
                        conv.updated_at = next_update_seq();
                        return true;
                    }
                    return false;
                }
            }
        }
        false
    }

    /// 持久化加载自愈：修复陈旧的活跃 B 类内生子会话，以及终态子会话在父消息中残留的 `running`/`blocked` 步骤状态。
    pub fn heal_stale_embedded_subagents(&mut self) -> bool {
        let mut changed = false;
        let now = next_update_seq();
        let ids: Vec<String> = self.conversations.keys().cloned().collect();

        let mut embedded_heals: Vec<(String, AgentTurnState)> = Vec::new();
        for id in &ids {
            let Some(conv) = self.conversations.get(id) else {
                continue;
            };
            let Some(SubagentOrigin::EmbeddedReadOnly { background, .. }) = conv.subagent_origin
            else {
                continue;
            };
            let is_active = matches!(
                conv.turn_state,
                None | Some(AgentTurnState::Running) | Some(AgentTurnState::WaitingPermission)
            );
            if !is_active {
                continue;
            }
            let Some(parent_id) = conv.parent_conversation_id.as_deref() else {
                embedded_heals.push((id.clone(), AgentTurnState::Cancelled));
                continue;
            };
            let Some(direct_parent) = self.conversations.get(parent_id) else {
                embedded_heals.push((id.clone(), AgentTurnState::Cancelled));
                continue;
            };

            let mut ancestor_terminal: Option<AgentTurnState> = None;
            let mut visited: HashSet<&str> = HashSet::new();
            visited.insert(id.as_str());
            let mut curr: Option<&str> = Some(parent_id);
            for _ in 0..16 {
                let Some(aid) = curr else {
                    break;
                };
                if !visited.insert(aid) {
                    break;
                }
                let Some(anc) = self.conversations.get(aid) else {
                    break;
                };
                if let Some(
                    st @ (AgentTurnState::Cancelled
                    | AgentTurnState::Failed
                    | AgentTurnState::Unknown),
                ) = anc.turn_state
                {
                    ancestor_terminal = Some(st);
                    break;
                }
                if anc.turn_state == Some(AgentTurnState::Idle) {
                    ancestor_terminal = Some(AgentTurnState::Cancelled);
                    break;
                }
                curr = anc.parent_conversation_id.as_deref();
            }

            if let Some(st) = ancestor_terminal {
                embedded_heals.push((id.clone(), st));
            } else if direct_parent.turn_state == Some(AgentTurnState::Completed) && !background {
                embedded_heals.push((id.clone(), AgentTurnState::Completed));
            }
        }

        for (id, final_state) in embedded_heals {
            if let Some(child) = self.conversations.get_mut(&id) {
                child.turn_state = Some(final_state);
                child.pending_permissions.clear();
                child.active_channel = None;
                child.updated_at = now;
                changed = true;
            }
        }

        let mut step_heals: Vec<(String, String, &'static str)> = Vec::new();
        for id in &ids {
            let Some(conv) = self.conversations.get(id) else {
                continue;
            };
            let Some(
                state @ (AgentTurnState::Idle
                | AgentTurnState::Completed
                | AgentTurnState::Failed
                | AgentTurnState::Cancelled
                | AgentTurnState::Unknown),
            ) = conv.turn_state
            else {
                continue;
            };
            let Some(pid) = conv.parent_conversation_id.clone() else {
                continue;
            };
            let tc_id = match &conv.subagent_origin {
                Some(SubagentOrigin::EmbeddedReadOnly {
                    parent_tool_call_id: Some(tc_id),
                    ..
                }) if !tc_id.is_empty() => Some(tc_id.clone()),
                Some(SubagentOrigin::Hosted {
                    parent_tool_call_id: Some(tc_id),
                }) if !tc_id.is_empty() => Some(tc_id.clone()),
                _ => None,
            };
            if let Some(tc_id) = tc_id {
                step_heals.push((pid, tc_id, turn_state_to_step_status(state)));
            }
        }

        for (pid, tc_id, step_status) in step_heals {
            if self.heal_latest_tool_step_if_active(&pid, &tc_id, step_status) {
                changed = true;
            }
        }

        changed
    }

    /// 启动对账枚举完后端真实会话列表后，将父会话或最近带 `backend_session_id` 的祖先
    /// 已不在 `seen_backend_sessions` 中的活跃 B 类内生子会话（含父会话已 `Completed` 的 `background: true`）
    /// 收敛为 `Unknown`，并同步父消息对应 `ToolStep`。
    pub fn converge_orphaned_embedded_subagents(
        &mut self,
        seen_backend_sessions: &HashSet<String>,
    ) -> bool {
        let mut targets: Vec<(String, Option<String>, Option<String>)> = Vec::new();
        for conv in self.conversations.values() {
            let Some(SubagentOrigin::EmbeddedReadOnly {
                parent_tool_call_id,
                ..
            }) = &conv.subagent_origin
            else {
                continue;
            };
            if !matches!(
                conv.turn_state,
                Some(AgentTurnState::Running | AgentTurnState::WaitingPermission)
            ) {
                continue;
            }

            let mut orphaned = false;
            if conv.parent_conversation_id.is_none() {
                orphaned = true;
            } else {
                let mut visited: HashSet<&str> = HashSet::new();
                visited.insert(conv.id.as_str());
                let mut curr = conv.parent_conversation_id.as_deref();
                for _ in 0..16 {
                    let Some(pid) = curr else {
                        break;
                    };
                    if !visited.insert(pid) {
                        break;
                    }
                    let Some(parent) = self.conversations.get(pid) else {
                        orphaned = true;
                        break;
                    };
                    if let Some(sid) = parent
                        .backend_session_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                    {
                        if !seen_backend_sessions.contains(sid) {
                            orphaned = true;
                        }
                        break;
                    }
                    curr = parent.parent_conversation_id.as_deref();
                }
            }

            if orphaned {
                targets.push((
                    conv.id.clone(),
                    conv.parent_conversation_id.clone(),
                    parent_tool_call_id.clone(),
                ));
            }
        }

        if targets.is_empty() {
            return false;
        }

        let now = next_update_seq();
        let step_status = turn_state_to_step_status(AgentTurnState::Unknown);
        for (child_id, direct_parent_id, tc_id) in targets {
            if let Some(child) = self.conversations.get_mut(&child_id) {
                child.turn_state = Some(AgentTurnState::Unknown);
                child.pending_permissions.clear();
                child.active_channel = None;
                child.updated_at = now;
            }
            if let Some(pid) = direct_parent_id
                && let Some(tc_id) = tc_id.as_deref().filter(|s| !s.is_empty())
            {
                self.set_latest_tool_step_status(&pid, tc_id, step_status);
            }
        }
        true
    }

    /// 按 `backend_session_id == child_session_id` 幂等创建或更新 A 类（Sheepcote 托管）子会话。
    #[allow(clippy::too_many_arguments)]
    pub fn ensure_hosted_subagent_conversation(
        &mut self,
        parent_id: &str,
        child_session_id: &str,
        child_turn_id: Option<&str>,
        parent_tool_call_id: Option<&str>,
        role_label: Option<&str>,
        machine_id: Option<&str>,
        profile_id: Option<&str>,
    ) -> String {
        let child_id = self
            .find_by_backend_session_id(child_session_id)
            .unwrap_or_else(|| child_session_id.to_string());
        let parent_meta = self.conversations.get(parent_id).map(|p| {
            (
                p.project_id.clone(),
                p.machine_id.clone(),
                p.profile_id.clone(),
                p.cwd.clone(),
                p.branch.clone(),
                p.permission_mode.clone(),
            )
        });
        let parent_dev_ctx = self.dev_sessions.get(parent_id).cloned();
        let (parsed_bot_tag, parsed_role_label, parsed_task_title) =
            parse_hosted_role_and_bot(role_label);
        let now = next_update_seq();
        let inherited_scope = self.inherit_parent_scope(Some(parent_id));
        let conv = self
            .conversations
            .entry(child_id.clone())
            .or_insert_with(|| Conversation::new(child_id.clone()));
        conv.updated_at = now;
        conv.parent_conversation_id = Some(parent_id.to_string());
        if conv.scope.is_none() {
            conv.scope = Some(inherited_scope);
        }
        conv.backend_session_id = Some(child_session_id.to_string());
        let preserved_tc = match &conv.subagent_origin {
            Some(SubagentOrigin::Hosted {
                parent_tool_call_id: existing,
            }) => existing.clone(),
            _ => None,
        };
        conv.subagent_origin = Some(SubagentOrigin::Hosted {
            parent_tool_call_id: parent_tool_call_id
                .map(str::to_string)
                .or(preserved_tc),
        });
        if let Some((p_proj, p_mid, p_pid, p_cwd, p_branch, p_perm)) = parent_meta {
            if conv.project_id.is_none() {
                conv.project_id = p_proj;
            }
            if conv.machine_id.is_none() {
                conv.machine_id = machine_id.map(str::to_string).or(p_mid);
            }
            if conv.profile_id.is_none() {
                conv.profile_id = profile_id.map(str::to_string).or(p_pid);
            }
            if conv.cwd.is_none() {
                conv.cwd = p_cwd;
            }
            if conv.branch.as_deref() == Some("main") && p_branch.is_some() {
                conv.branch = p_branch;
            }
            conv.permission_mode = p_perm;
        } else {
            if conv.machine_id.is_none() {
                conv.machine_id = machine_id.map(str::to_string);
            }
            if conv.profile_id.is_none() {
                conv.profile_id = profile_id.map(str::to_string);
            }
        }
        if let Some(tag) = parsed_bot_tag
            && conv.active_bot_tag.is_none()
        {
            conv.active_bot_tag = Some(tag);
        }
        if let Some(ref rl) = parsed_role_label
            && conv.role_label.is_none()
        {
            conv.role_label = Some(rl.clone());
        }
        if let Some(task_title) = parsed_task_title {
            if conv.title.is_empty()
                || conv.title.eq_ignore_ascii_case("subagent")
                || conv.title.eq_ignore_ascii_case("coordinator")
            {
                conv.title = task_title;
            }
        } else if let Some(ref rl) = parsed_role_label
            && conv.title.is_empty()
        {
            conv.title = rl.clone();
        }
        if conv.title.is_empty() {
            conv.title = "Subagent".to_string();
        }
        if let Some(tid) = child_turn_id.map(str::trim).filter(|s| !s.is_empty()) {
            if conv.active_turn_id.as_deref() != Some(tid) {
                conv.active_turn_id = Some(tid.to_string());
                conv.projected_seq = 0;
            }
            if conv.turn_state.is_none() {
                conv.turn_state = Some(AgentTurnState::Running);
            }
        }
        let resolved_active_bot_tag = conv.active_bot_tag.clone();
        if let Some(dev_ctx) = parent_dev_ctx {
            let inherited_handle = dev_ctx.handle_path.clone();
            self.dev_sessions.entry(child_id.clone()).or_insert(dev_ctx);
            self.session_mcp_handle
                .entry(child_id.clone())
                .or_insert(inherited_handle);
        }
        let mut hosted_has_subagent_mcp = false;
        if let Some(tag) = resolved_active_bot_tag {
            let key = tag.trim().trim_start_matches('@').to_ascii_lowercase();
            if let Some((disallowed, bot_allows_spawn)) = self.bot_policies.get(&key).cloned() {
                let conv_depth = self.conversation_depth(&child_id);
                let (disallowed, _turn_access, session_access, allows_spawn) =
                    compute_bot_access_policy_from_parts(disallowed, bot_allows_spawn, conv_depth);
                self.set_disallowed_tools(child_id.clone(), disallowed);
                self.set_session_access(child_id.clone(), session_access);
                hosted_has_subagent_mcp = allows_spawn && conv_depth < MAX_SUBAGENT_DEPTH;
            }
        }
        if !hosted_has_subagent_mcp {
            self.session_subagent_mcp
                .entry(child_id.clone())
                .or_insert(None);
        }
        if let Some(tc_id) = parent_tool_call_id {
            self.link_latest_tool_step_child(parent_id, tc_id, &child_id);
        }
        child_id
    }

    pub fn hosted_parent_link(&self, child_id: &str) -> Option<(String, String)> {
        let conv = self.conversations.get(child_id)?;
        let pid = conv.parent_conversation_id.clone()?;
        match &conv.subagent_origin {
            Some(SubagentOrigin::Hosted {
                parent_tool_call_id: Some(tc_id),
            }) => Some((pid, tc_id.clone())),
            _ => None,
        }
    }

    pub fn link_latest_tool_step_child(
        &mut self,
        parent_id: &str,
        tool_call_id: &str,
        child_conversation_id: &str,
    ) {
        let Some(conv) = self.conversations.get_mut(parent_id) else {
            return;
        };
        for msg in conv.messages.iter_mut().rev() {
            if msg.role == MessageRole::Assistant {
                if let Some(step) = msg
                    .steps
                    .iter_mut()
                    .find(|s| s.id.as_deref() == Some(tool_call_id))
                {
                    step.child_conversation_id = Some(child_conversation_id.to_string());
                    return;
                }
            }
        }
    }

    pub fn set_latest_tool_step_status(
        &mut self,
        parent_id: &str,
        tool_call_id: &str,
        status: &str,
    ) {
        let Some(conv) = self.conversations.get_mut(parent_id) else {
            return;
        };
        for msg in conv.messages.iter_mut().rev() {
            if msg.role == MessageRole::Assistant {
                if let Some(step) = msg
                    .steps
                    .iter_mut()
                    .find(|s| s.id.as_deref() == Some(tool_call_id))
                {
                    step.status = status.to_string();
                    conv.updated_at = next_update_seq();
                    return;
                }
            }
        }
    }

    pub fn parent_tool_step_output(&self, parent_id: &str, tool_call_id: &str) -> Option<String> {
        let conv = self.conversations.get(parent_id)?;
        for msg in conv.messages.iter().rev() {
            if msg.role == MessageRole::Assistant {
                if let Some(step) = msg
                    .steps
                    .iter()
                    .find(|s| s.id.as_deref() == Some(tool_call_id))
                {
                    return step
                        .output
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }
        }
        None
    }

    /// 返回指定父会话下所有仍在运行或待审批的 A 类（Hosted）子孙会话。
    pub fn active_hosted_children(
        &self,
        parent_id: &str,
    ) -> Vec<(String, Option<String>, Option<String>)> {
        let mut visited = vec![parent_id.to_string()];
        let mut idx = 0;
        let mut out = Vec::new();
        while idx < visited.len() {
            let pid = visited[idx].clone();
            idx += 1;
            for c in self.conversations.values() {
                if c.parent_conversation_id.as_deref() != Some(pid.as_str()) {
                    continue;
                }
                if !visited.contains(&c.id) {
                    visited.push(c.id.clone());
                }
                if matches!(c.subagent_origin, Some(SubagentOrigin::Hosted { .. }))
                    && matches!(
                        c.turn_state,
                        Some(AgentTurnState::Running | AgentTurnState::WaitingPermission)
                    )
                {
                    out.push((
                        c.id.clone(),
                        c.backend_session_id.clone(),
                        c.active_turn_id.clone(),
                    ));
                }
            }
        }
        out
    }

    /// 标记某个会话（及对应回合）由用户/宿主显式取消，避免异步到达的 `Cancelled` 事件误判为被动超时并转入 `Idle`。
    pub fn mark_explicit_cancel(&mut self, conversation_id: &str, turn_id: Option<&str>) {
        if let Some(conv) = self.conversations.get_mut(conversation_id) {
            conv.awaiting_children_resume = false;
        }
        let key_tid = turn_id.unwrap_or("").to_string();
        self.explicitly_cancelled_turns
            .insert((conversation_id.to_string(), key_tid));
    }

    pub fn is_explicitly_cancelled(&self, conversation_id: &str, turn_id: &str) -> bool {
        self.explicitly_cancelled_turns
            .contains(&(conversation_id.to_string(), turn_id.to_string()))
            || self
                .explicitly_cancelled_turns
                .contains(&(conversation_id.to_string(), String::new()))
    }

    pub fn clear_explicit_cancel(&mut self, conversation_id: &str) {
        self.explicitly_cancelled_turns
            .retain(|(cid, _)| cid != conversation_id);
    }

    /// 显式取消根会话时，递归解除所有后代会话的「待命等待自动唤醒」状态；
    /// 已处于 `Idle` 等待子任务的后代一并收敛为 `Cancelled`，避免子会话取消回报时误唤醒已被取消的中间父会话。
    pub fn disarm_awaiting_resume_descendants(&mut self, root_id: &str) {
        let mut queue = VecDeque::new();
        let mut visited = HashSet::new();
        queue.push_back(root_id.to_string());
        visited.insert(root_id.to_string());
        let mut idle_to_cancel: Vec<String> = Vec::new();
        while let Some(pid) = queue.pop_front() {
            for c in self.conversations.values() {
                if c.parent_conversation_id.as_deref() != Some(pid.as_str()) {
                    continue;
                }
                if !visited.insert(c.id.clone()) {
                    continue;
                }
                queue.push_back(c.id.clone());
                if c.awaiting_children_resume || c.turn_state == Some(AgentTurnState::Idle) {
                    idle_to_cancel.push(c.id.clone());
                }
            }
        }
        if let Some(root) = self.conversations.get_mut(root_id) {
            root.awaiting_children_resume = false;
        }
        for cid in idle_to_cancel {
            if let Some(c) = self.conversations.get_mut(&cid) {
                c.awaiting_children_resume = false;
                if c.turn_state == Some(AgentTurnState::Idle) {
                    c.turn_state = Some(AgentTurnState::Cancelled);
                    c.pending_permissions.clear();
                    c.active_channel = None;
                    c.updated_at = next_update_seq();
                }
            }
            if let Some((pid, ptc)) = self.hosted_parent_link(&cid) {
                self.set_latest_tool_step_status(
                    &pid,
                    &ptc,
                    turn_state_to_step_status(AgentTurnState::Cancelled),
                );
            }
        }
    }

    /// 统一解析回合收到 `Cancelled` 时的最终状态：
    /// - B 类内生子代理附属于父回合进程，一律递归收敛为 `Cancelled`；
    /// - 若为显式取消，或无活跃 A 类 Hosted 子会话（且此前未处于待命等待态），返回 `AgentTurnState::Cancelled`；
    /// - 若为被动取消（例如 1800s 单回合超时）且仍有活跃 Hosted 子会话，保留子会话继续运行，
    ///   将父会话转为 `AgentTurnState::Idle` 并标记 `awaiting_children_resume = true`，写入去重提示。
    pub fn resolve_turn_cancelled_state(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
    ) -> AgentTurnState {
        self.converge_embedded_descendants(conversation_id, AgentTurnState::Cancelled);
        let explicit = self.is_explicitly_cancelled(conversation_id, turn_id);
        if explicit {
            if let Some(conv) = self.conversations.get_mut(conversation_id) {
                conv.awaiting_children_resume = false;
            }
            return AgentTurnState::Cancelled;
        }
        let active_children = self.active_hosted_children(conversation_id);
        let already_awaiting = self
            .conversations
            .get(conversation_id)
            .is_some_and(|c| c.awaiting_children_resume);
        if active_children.is_empty() && !already_awaiting {
            if let Some(conv) = self.conversations.get_mut(conversation_id) {
                conv.awaiting_children_resume = false;
            }
            return AgentTurnState::Cancelled;
        }
        let can_auto_resume = self
            .conversations
            .get(conversation_id)
            .is_some_and(|c| c.auto_resume_count < MAX_AUTO_RESUME_ATTEMPTS);
        let has_notice_for_turn = self.conversations.get(conversation_id).is_some_and(|c| {
            c.messages.iter().any(|m| {
                m.role == MessageRole::System
                    && m.turn_id.as_deref() == Some(turn_id)
                    && m.content.contains("已转为待命（idle）")
            })
        });
        if let Some(conv) = self.conversations.get_mut(conversation_id) {
            conv.awaiting_children_resume = true;
        }
        if !already_awaiting && !has_notice_for_turn && !active_children.is_empty() {
            let count = active_children.len();
            let notice = if can_auto_resume {
                format!(
                    "当前回合已被动中断（可能触发单回合超时），仍有 {count} 个子任务在后台运行；已转为待命（idle），待子任务全部结束后将自动唤醒继续验收。"
                )
            } else {
                format!(
                    "当前回合已被动中断（可能触发单回合超时），仍有 {count} 个子任务在后台运行；已转为待命（idle），待子任务结束后请发送消息继续验收。"
                )
            };
            self.push_system_notice(
                conversation_id,
                Some(turn_id),
                SystemNoticeLevel::Warning,
                &notice,
            );
        }
        AgentTurnState::Idle
    }

    /// 当某个托管子会话进入终态时，检查其直接父会话是否正处于 `Idle` 待命等待子任务状态；
    /// 若父会话下所有 Hosted 子孙会话均已终态，则原子认领自动唤醒计划（含防死循环计数守卫）。
    /// 返回 `(Option<IdleParentResumePlan>, state_changed)`。
    pub fn claim_idle_parent_auto_resume(
        &mut self,
        finished_child_id: &str,
    ) -> (Option<IdleParentResumePlan>, bool) {
        let Some(parent_id) = self
            .conversations
            .get(finished_child_id)
            .and_then(|c| c.parent_conversation_id.clone())
        else {
            return (None, false);
        };
        self.claim_idle_parent_auto_resume_for_parent(&parent_id)
    }

    /// 检查指定父会话是否满足自动唤醒条件，满足时原子认领并返回 `IdleParentResumePlan`。
    pub fn claim_idle_parent_auto_resume_for_parent(
        &mut self,
        parent_id: &str,
    ) -> (Option<IdleParentResumePlan>, bool) {
        let (is_idle_awaiting, active_channel, auto_resume_count, backend_session_id, model, effort, active_bot_tag) = {
            let Some(parent) = self.conversations.get(parent_id) else {
                return (None, false);
            };
            (
                parent.turn_state == Some(AgentTurnState::Idle) && parent.awaiting_children_resume,
                parent.active_channel,
                parent.auto_resume_count,
                parent.backend_session_id.clone(),
                parent.model.clone(),
                parent.effort.clone(),
                parent.active_bot_tag.clone(),
            )
        };
        if !is_idle_awaiting || active_channel.is_some() {
            return (None, false);
        }
        if !self.active_hosted_children(parent_id).is_empty() {
            return (None, false);
        }
        if auto_resume_count >= MAX_AUTO_RESUME_ATTEMPTS {
            if let Some(parent) = self.conversations.get_mut(parent_id) {
                parent.awaiting_children_resume = false;
                parent.updated_at = next_update_seq();
            }
            self.push_system_notice(
                parent_id,
                None,
                SystemNoticeLevel::Info,
                "后台子任务已全部结束（已达自动唤醒上限），请发送消息继续验收或汇总。",
            );
            self.save_to_disk();
            return (None, true);
        }
        let Some(backend_session_id) = backend_session_id.filter(|s| !s.trim().is_empty()) else {
            if let Some(parent) = self.conversations.get_mut(parent_id) {
                parent.awaiting_children_resume = false;
                parent.updated_at = next_update_seq();
            }
            self.push_system_notice(
                parent_id,
                None,
                SystemNoticeLevel::Info,
                "后台子任务已全部结束，请发送消息继续验收或汇总。",
            );
            self.save_to_disk();
            return (None, true);
        };

        let mut children: Vec<IdleChildSummary> = self
            .conversations
            .values()
            .filter(|c| {
                c.parent_conversation_id.as_deref() == Some(parent_id)
                    && matches!(c.subagent_origin, Some(SubagentOrigin::Hosted { .. }))
            })
            .map(|c| {
                let text_excerpt = c
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == MessageRole::Assistant && !m.content.trim().is_empty())
                    .map(|m| truncate_resume_excerpt(&m.content, 500));
                IdleChildSummary {
                    conversation_id: c.id.clone(),
                    backend_session_id: c.backend_session_id.clone(),
                    active_turn_id: c.active_turn_id.clone(),
                    role_label: c
                        .role_label
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "Subagent".to_string()),
                    title: if c.title.trim().is_empty() {
                        c.id.clone()
                    } else {
                        c.title.clone()
                    },
                    state: c.turn_state.unwrap_or(AgentTurnState::Unknown),
                    text_excerpt,
                }
            })
            .collect();
        children.sort_by(|a, b| a.conversation_id.cmp(&b.conversation_id));

        let mut disallowed = self.disallowed_tools(parent_id).to_vec();
        if disallowed.is_empty()
            && let Some(tag) = active_bot_tag.as_deref()
        {
            let key = tag.trim().trim_start_matches('@').to_ascii_lowercase();
            if let Some((policy_disallowed, _)) = self.bot_policies.get(&key) {
                disallowed = policy_disallowed.clone();
            }
        }
        let turn_access = if requires_read_only_access(&disallowed) {
            Some("read_only".to_string())
        } else {
            None
        };
        let subagent_ctx_path = self.subagent_mcp_ctx_paths.get(parent_id).cloned();

        if let Some(parent) = self.conversations.get_mut(parent_id) {
            parent.awaiting_children_resume = false;
            parent.auto_resume_count = parent.auto_resume_count.saturating_add(1);
            parent.turn_state = Some(AgentTurnState::Running);
            parent.pending_permissions.clear();
            parent.updated_at = next_update_seq();
        }
        self.clear_explicit_cancel(parent_id);
        self.push_system_notice(
            parent_id,
            None,
            SystemNoticeLevel::Info,
            "后台子任务已全部结束，正在自动唤醒继续验收…",
        );
        self.save_to_disk();

        (
            Some(IdleParentResumePlan {
                parent_conversation_id: parent_id.to_string(),
                backend_session_id,
                turn_access,
                model,
                effort,
                subagent_ctx_path,
                children,
            }),
            true,
        )
    }

    pub fn active_conversation_id(&self) -> &str {
        &self.active_conversation_id
    }

    pub fn active_conversation(&self) -> Conversation {
        self.conversations
            .get(&self.active_conversation_id)
            .cloned()
            .unwrap_or_else(|| Conversation::new(&self.active_conversation_id))
    }

    pub fn get_or_create(&mut self, conversation_id: &str) -> &mut Conversation {
        self.conversations
            .entry(conversation_id.to_string())
            .or_insert_with(|| Conversation::new(conversation_id))
    }

    pub fn get(&self, conversation_id: &str) -> Option<Conversation> {
        self.conversations.get(conversation_id).cloned()
    }

    /// 计算会话在父子拓扑中的嵌套深度（根会话为 `0`，带防环上限）。
    pub fn conversation_depth(&self, conversation_id: &str) -> u8 {
        let mut depth: u8 = 0;
        let mut current = conversation_id;
        while depth < 16 {
            let Some(parent) = self
                .conversations
                .get(current)
                .and_then(|c| c.parent_conversation_id.as_deref())
            else {
                break;
            };
            if parent == current {
                break;
            }
            depth = depth.saturating_add(1);
            current = parent;
        }
        depth
    }

    /// 判断是否存在 `@ewe` 祖先（最多追溯 16 层），含 coordinator 派发的孙代执行代理。
    pub fn is_child_of_ewe(&self, conversation_id: &str) -> bool {
        let mut current = conversation_id;
        for _ in 0..16 {
            let Some(parent_id) = self
                .conversations
                .get(current)
                .and_then(|c| c.parent_conversation_id.as_deref())
            else {
                break;
            };
            if parent_id == current || parent_id == conversation_id {
                break;
            }
            let Some(parent) = self.conversations.get(parent_id) else {
                break;
            };
            if is_studio_bot_tag_strict_ewe(parent.active_bot_tag.as_deref()) {
                return true;
            }
            current = parent_id;
        }
        false
    }

    /// 集中归属判定：显式 `scope` 优先；存量无 `scope` 时用 Studio 标记兜底，
    /// 再沿 `parent_conversation_id` 向上追溯（防环上限 16 层），任一祖先为 Studio 即 Studio。
    pub fn effective_scope(&self, conv: &Conversation) -> SessionScope {
        if let Some(explicit) = conv.scope {
            return explicit;
        }
        if conv.has_legacy_studio_marker() {
            return SessionScope::Studio;
        }
        let mut current = conv.id.as_str();
        for _ in 0..16 {
            let Some(parent_id) = self
                .conversations
                .get(current)
                .and_then(|c| c.parent_conversation_id.as_deref())
            else {
                break;
            };
            if parent_id == current {
                break;
            }
            match self.conversations.get(parent_id) {
                Some(parent) => {
                    if parent.scope == Some(SessionScope::Studio)
                        || (parent.scope.is_none() && parent.has_legacy_studio_marker())
                    {
                        return SessionScope::Studio;
                    }
                    current = parent_id;
                }
                None => break,
            }
        }
        SessionScope::Chat
    }

    /// 判断指定会话是否归属 Studio 工作台。
    pub fn is_studio_session(&self, conversation_id: &str) -> bool {
        self.conversations
            .get(conversation_id)
            .map(|conv| self.effective_scope(conv) == SessionScope::Studio)
            .unwrap_or(false)
    }

    /// 子代理继承父会话归属：无父会话记录时兜底 Studio（子代理天然归属 Studio 编排）。
    fn inherit_parent_scope(&self, parent_id: Option<&str>) -> SessionScope {
        parent_id
            .and_then(|pid| self.conversations.get(pid))
            .map(|p| self.effective_scope(p))
            .unwrap_or(SessionScope::Studio)
    }

    /// 返回按最近更新倒序排列的所有已产生消息或子代理会话（用于侧边栏列表）。
    pub fn sessions(&self) -> Vec<Conversation> {
        let mut list: Vec<Conversation> = self
            .conversations
            .values()
            .filter(|c| !c.messages.is_empty() || c.subagent_origin.is_some())
            .cloned()
            .collect();
        list.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        list
    }

    pub fn list(&self) -> Vec<Conversation> {
        let mut list: Vec<Conversation> = self.conversations.values().cloned().collect();
        list.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        list
    }

    /// 创建并切换到一个新的空白会话（触发 Conversation 回到欢迎输入界面）。
    pub fn create_new_session(&mut self, project_id: Option<String>) -> Conversation {
        self.create_new_session_with_scope(project_id, None)
    }

    /// 同 `create_new_session`，同时为新空白会话显式打标工作台归属。
    pub fn create_new_session_with_scope(
        &mut self,
        project_id: Option<String>,
        scope: Option<SessionScope>,
    ) -> Conversation {
        let id = next_session_id();
        self.active_conversation_id = id.clone();
        let mut conv = Conversation::new(&id);
        conv.project_id = project_id;
        conv.scope = scope;
        // 空白草稿会话也写入内存映射，保证 `active_conversation()` / `active_state_json()`
        // 返回已设置的 `scope` 与 `project_id`；`prepare_disk_snapshot` 与 `sessions()`
        // 会过滤无消息、无子代理来源、无后端绑定的空会话，不会落盘或出现在列表中。
        self.conversations.insert(id.clone(), conv.clone());
        conv
    }

    /// 切换当前激活会话；若传入空或 `"new"` 则开启新会话。
    pub fn select_session(
        &mut self,
        conversation_id: Option<&str>,
        project_id: Option<String>,
    ) -> Conversation {
        self.select_session_with_scope(conversation_id, project_id, None)
    }

    /// 同 `select_session`，新建空白会话时可显式打标 `scope`；
    /// 切到已存在会话时不覆写其已有 `scope`。
    pub fn select_session_with_scope(
        &mut self,
        conversation_id: Option<&str>,
        project_id: Option<String>,
        scope: Option<SessionScope>,
    ) -> Conversation {
        match conversation_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "new")
        {
            Some(id) => {
                self.active_conversation_id = id.to_string();
                let exists = self.conversations.contains_key(id);
                let mut conv = self
                    .conversations
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| Conversation::new(id));
                if conv.project_id.is_none() && project_id.is_some() {
                    conv.project_id = project_id;
                }
                // scope 参数只影响新记录，不能重新归类已有的存量或显式会话。
                if !exists {
                    conv.scope = scope;
                }
                self.conversations.insert(id.to_string(), conv.clone());
                conv
            }
            None => self.create_new_session_with_scope(project_id, scope),
        }
    }

    /// 删除指定会话及其全部子孙会话；若当前激活会话被删除，则自动切到一个新的空白会话。
    pub fn delete_session(&mut self, conversation_id: &str) -> bool {
        let mut to_remove = vec![conversation_id.to_string()];
        let mut idx = 0;
        while idx < to_remove.len() {
            let pid = to_remove[idx].clone();
            idx += 1;
            let children: Vec<String> = self
                .conversations
                .values()
                .filter(|c| c.parent_conversation_id.as_deref() == Some(pid.as_str()))
                .map(|c| c.id.clone())
                .collect();
            for cid in children {
                if !to_remove.contains(&cid) {
                    to_remove.push(cid);
                }
            }
        }
        let mut removed = false;
        for id in &to_remove {
            if self.conversations.remove(id).is_some() {
                removed = true;
            }
            self.dev_sessions.remove(id);
            self.disallowed_tools.remove(id);
            self.session_access.remove(id);
            self.session_mcp_handle.remove(id);
            self.session_subagent_mcp.remove(id);
            self.clear_explicit_cancel(id);
            if let Some(ctx_path) = self.subagent_mcp_ctx_paths.remove(id) {
                let _ = std::fs::remove_file(ctx_path);
            }
        }
        if to_remove.iter().any(|id| id == &self.active_conversation_id) {
            self.active_conversation_id = next_session_id();
        }
        if removed {
            self.save_to_disk();
        }
        removed
    }

    pub fn record_user_turn(
        &mut self,
        conversation_id: &str,
        project_id: Option<String>,
        bot_tag: Option<String>,
        text: String,
    ) -> (String, Conversation) {
        self.record_user_turn_with_model(conversation_id, project_id, bot_tag, None, text)
    }

    pub fn record_user_turn_with_model(
        &mut self,
        conversation_id: &str,
        project_id: Option<String>,
        bot_tag: Option<String>,
        model: Option<String>,
        text: String,
    ) -> (String, Conversation) {
        self.record_user_turn_full(
            conversation_id,
            project_id,
            bot_tag,
            model,
            text,
            Vec::new(),
        )
    }

    /// 记录一条带附件的用户消息（附件路径已由宿主写盘，不在此校验内容）。
    pub fn record_user_turn_full(
        &mut self,
        conversation_id: &str,
        project_id: Option<String>,
        bot_tag: Option<String>,
        model: Option<String>,
        text: String,
        attachments: Vec<MessageAttachment>,
    ) -> (String, Conversation) {
        let turn_id = format!("turn-{}", TURN_SEQ.fetch_add(1, Ordering::Relaxed));
        self.active_conversation_id = conversation_id.to_string();
        let conv = self.get_or_create(conversation_id);
        if conv.title.is_empty() {
            conv.title = derive_title(&text);
        }
        conv.updated_at = next_update_seq();
        if project_id.is_some() {
            conv.project_id = project_id;
        }
        if bot_tag.is_some() {
            conv.active_bot_tag = bot_tag.clone();
        }
        if model.is_some() {
            conv.model = model;
        }
        // 排队或 steer 尚未返回新 Turn 时，保留已挂载流的游标和审批状态。
        conv.awaiting_children_resume = false;
        conv.auto_resume_count = 0;
        if conv.active_channel.is_none() {
            conv.turn_state = Some(AgentTurnState::Running);
            conv.active_turn_id = Some(turn_id.clone());
            conv.projected_seq = 0;
            conv.pending_permissions.clear();
        }
        self.clear_explicit_cancel(conversation_id);
        let conv = self.conversations.get_mut(conversation_id).unwrap();
        conv.messages.push(ChatMessage {
            id: format!("msg-u-{}", conv.messages.len() + 1),
            role: MessageRole::User,
            level: None,
            content: text,
            thinking: None,
            thinking_duration_ms: None,
            bot_tag,
            turn_id: Some(turn_id.clone()),
            steps: Vec::new(),
            attachments,
            model_provenance: None,
            session_message: None,
        });
        conv.context_tokens = estimate_tokens(&conv.messages);
        (turn_id, conv.clone())
    }

    pub fn push_system_notice(
        &mut self,
        conversation_id: &str,
        turn_id: Option<&str>,
        level: SystemNoticeLevel,
        content: &str,
    ) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        conv.messages.push(ChatMessage {
            id: format!("msg-s-{}", conv.messages.len() + 1),
            role: MessageRole::System,
            level: Some(level),
            content: content.to_string(),
            thinking: None,
            thinking_duration_ms: None,
            bot_tag: None,
            turn_id: turn_id.map(str::to_string),
            steps: Vec::new(),
            attachments: Vec::new(),
            model_provenance: None,
            session_message: None,
        });
    }

    pub fn append_assistant_delta(&mut self, conversation_id: &str, turn_id: &str, delta: &str) {
        self.append_assistant_delta_with_steps(conversation_id, turn_id, delta, Vec::new());
    }

    pub fn append_assistant_delta_with_steps(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        delta: &str,
        steps: Vec<ToolStep>,
    ) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        if let Some(last) = conv.messages.last_mut() {
            if last.role == MessageRole::Assistant && last.turn_id.as_deref() == Some(turn_id) {
                last.content.push_str(delta);
                if !steps.is_empty() {
                    last.steps.extend(steps);
                }
                let added = (delta.chars().count() as u64) / 3;
                conv.context_tokens = conv.context_tokens.saturating_add(added.max(1));
                return;
            }
        }
        conv.messages.push(ChatMessage {
            id: format!("msg-a-{}", conv.messages.len() + 1),
            role: MessageRole::Assistant,
            level: None,
            content: delta.to_string(),
            thinking: None,
            thinking_duration_ms: None,
            bot_tag: conv.active_bot_tag.clone(),
            turn_id: Some(turn_id.to_string()),
            steps,
            attachments: Vec::new(),
            model_provenance: conv.last_model_provenance.clone(),
            session_message: None,
        });
        let added = ((delta.chars().count() as u64) / 3).max(1);
        conv.context_tokens = conv.context_tokens.saturating_add(added);
    }

    /// 向指定 Turn 的助手消息追加流式思考增量（`thought_delta`）。
    /// 若上一阶段已输出正文文本，则开启新的助手分段以保留「思考/工具 → 阶段说明 → 下一阶段」的自然顺序。
    pub fn append_assistant_thinking(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        delta: &str,
        duration_ms: Option<u64>,
    ) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        if let Some(last) = conv.messages.last_mut() {
            if last.role == MessageRole::Assistant
                && last.turn_id.as_deref() == Some(turn_id)
                && last.content.trim().is_empty()
            {
                last.thinking
                    .get_or_insert_with(String::new)
                    .push_str(delta);
                if let Some(ms) = duration_ms {
                    last.thinking_duration_ms = Some(ms);
                }
                return;
            }
        }
        conv.messages.push(ChatMessage {
            id: format!("msg-a-{}", conv.messages.len() + 1),
            role: MessageRole::Assistant,
            level: None,
            content: String::new(),
            thinking: Some(delta.to_string()),
            thinking_duration_ms: duration_ms,
            bot_tag: conv.active_bot_tag.clone(),
            turn_id: Some(turn_id.to_string()),
            steps: Vec::new(),
            attachments: Vec::new(),
            model_provenance: conv.last_model_provenance.clone(),
            session_message: None,
        });
    }

    pub fn set_thinking_duration(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        duration_ms: u64,
    ) {
        if let Some(conv) = self.conversations.get_mut(conversation_id) {
            if let Some(last) = conv.messages.last_mut() {
                if last.role == MessageRole::Assistant && last.turn_id.as_deref() == Some(turn_id) {
                    last.thinking_duration_ms = Some(duration_ms);
                }
            }
        }
    }

    pub fn set_session_models(
        &mut self,
        conversation_id: &str,
        current_model: Option<String>,
        available_models: Vec<AgentModelOption>,
    ) {
        let catalog = self.model_catalog.clone();
        let conv = self.get_or_create(conversation_id);
        let machine_id = conv.machine_id.clone();
        let profile_id = conv.profile_id.clone();
        if !available_models.is_empty() {
            conv.available_models = available_models.clone();
        }
        // 仅更新运行态实际生效模型 `conv.model`，绝不覆盖用户意图字段 `model_family` / `pinned_model`
        if let Some(cur) = current_model.filter(|s| !s.trim().is_empty()) {
            if conv.model.is_none() || conv.pinned_model.is_none() {
                conv.model = Some(cur);
            }
        }
        conv.updated_at = next_update_seq();
        if let (Some(cat), Some(pid)) = (catalog, profile_id.as_deref())
            && !available_models.is_empty()
        {
            cat.lock()
                .unwrap()
                .learn_session_models(machine_id.as_deref(), pid, &available_models);
        }
        self.save_to_disk();
    }

    pub fn set_session_efforts(
        &mut self,
        conversation_id: &str,
        current_effort: Option<String>,
        available_efforts: Vec<AgentEffortOption>,
    ) {
        let catalog = self.model_catalog.clone();
        let conv = self.get_or_create(conversation_id);
        let machine_id = conv.machine_id.clone();
        let profile_id = conv.profile_id.clone();
        if !available_efforts.is_empty() {
            conv.available_efforts = available_efforts.clone();
        }
        // 仅更新运行态实际生效 effort，绝不覆盖用户意图字段 `effort_override`
        if let Some(cur) = current_effort.filter(|s| !s.trim().is_empty()) {
            if conv.effort.is_none() || conv.effort_override.is_none() {
                conv.effort = Some(cur);
            }
        }
        conv.updated_at = next_update_seq();
        if let (Some(cat), Some(pid)) = (catalog, profile_id.as_deref())
            && !available_efforts.is_empty()
        {
            cat.lock()
                .unwrap()
                .learn_session_efforts(machine_id.as_deref(), pid, &available_efforts);
        }
        self.save_to_disk();
    }

    /// 记录最近一轮路由决策溯源（供 Inspector 与助手消息使用）。
    pub fn set_turn_provenance(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        provenance: crate::model_families::ResolvedModelProvenance,
    ) {
        let conv = self.get_or_create(conversation_id);
        conv.last_model_provenance = Some(provenance.clone());
        if let Some(ref mid) = provenance.resolved_model_id {
            conv.model = Some(mid.clone());
        }
        if let Some(ref eff) = provenance.resolved_effort {
            conv.effort = Some(eff.clone());
        }
        for msg in conv.messages.iter_mut().rev() {
            if msg.turn_id.as_deref() != Some(turn_id) {
                break;
            }
            if msg.role == MessageRole::Assistant && msg.model_provenance.is_none() {
                msg.model_provenance = Some(provenance.clone());
                break;
            }
        }
        conv.updated_at = next_update_seq();
    }

    /// 更新会话模型选择意图字段（`model_family` / `pinned_model` / `effort_override`）。
    pub fn update_model_selection(
        &mut self,
        conversation_id: &str,
        model_family: Option<Option<String>>,
        pinned_model: Option<Option<String>>,
        effort_override: Option<Option<String>>,
    ) -> Conversation {
        let conv = self.get_or_create(conversation_id);
        if let Some(fam) = model_family {
            conv.model_family = fam
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            if conv.model_family.is_some() {
                conv.pinned_model = None;
            }
        }
        if let Some(pin) = pinned_model {
            conv.pinned_model = pin.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            if conv.pinned_model.is_some() {
                conv.model_family = None;
                conv.model = conv.pinned_model.clone();
            }
        }
        if let Some(eff) = effort_override {
            conv.effort_override = eff.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            if let Some(ref e) = conv.effort_override {
                conv.effort = Some(e.clone());
            }
        }
        conv.updated_at = next_update_seq();
        let cloned = conv.clone();
        self.save_to_disk();
        cloned
    }

    /// 登记共享子代理家族快照作用域，供 `settings.json` 热重载时统一重写（覆盖 depth-0 与 depth-1）。
    pub fn register_subagent_family_scope(
        &mut self,
        path: PathBuf,
        machine_id: Option<String>,
        default_profile_id: Option<String>,
        project_root: Option<PathBuf>,
        project_key: Option<String>,
        is_remote: bool,
    ) {
        self.subagent_family_scopes.insert(
            path,
            SubagentFamilyScope {
                machine_id,
                default_profile_id,
                project_root,
                project_key,
                is_remote,
            },
        );
    }

    /// 配置变更或目录更新时，原子重写所有活跃的共享子代理家族快照文件。
    pub fn refresh_subagent_family_snapshots(
        &self,
        store: &mut crate::model_families::ModelFamilyStore,
        catalog: &crate::model_families::ModelCatalogStore,
        trust: Option<&crate::trust::ProjectTrustStore>,
    ) {
        for (path, scope) in &self.subagent_family_scopes {
            let resolved = store.resolve_all_for_subagent(
                scope.machine_id.as_deref(),
                scope.default_profile_id.as_deref(),
                scope.project_root.as_deref(),
                scope.project_key.as_deref(),
                scope.is_remote,
                trust,
                catalog,
            );
            if let Err(err) =
                crate::model_families::write_subagent_families_snapshot(path, &resolved)
            {
                log::warn!(
                    "[model-families] 刷新子代理共享快照失败 {}: {err}",
                    path.display()
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_metadata(
        &mut self,
        conversation_id: &str,
        title: Option<String>,
        permission_mode: Option<String>,
        project_id: Option<Option<String>>,
        bot_tag: Option<Option<String>>,
        model: Option<Option<String>>,
        effort: Option<Option<String>>,
        branch: Option<String>,
        machine_id: Option<Option<String>>,
        profile_id: Option<Option<String>>,
        cwd: Option<Option<String>>,
    ) -> Conversation {
        let conv = self.get_or_create(conversation_id);
        if let Some(t) = title {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                conv.title = trimmed.to_string();
            }
        }
        if let Some(mode) = permission_mode {
            let normalized = mode.trim().to_ascii_lowercase();
            if matches!(normalized.as_str(), "manual" | "auto") {
                conv.permission_mode = normalized;
            }
        }
        if let Some(pid) = project_id {
            conv.project_id = pid;
        }
        if let Some(tag) = bot_tag {
            conv.active_bot_tag = tag.and_then(|s| {
                let normalized = s.trim().trim_start_matches('@').to_string();
                if normalized.is_empty() {
                    None
                } else {
                    Some(normalized)
                }
            });
        }
        if let Some(m) = model {
            conv.model = m;
        }
        if let Some(e) = effort {
            conv.effort = e;
        }
        if let Some(br) = branch {
            let trimmed = br.trim();
            if !trimmed.is_empty() {
                conv.branch = Some(trimmed.to_string());
            }
        }
        if let Some(mid) = machine_id {
            if conv.machine_id != mid {
                conv.backend_session_id = None;
                conv.available_models.clear();
                conv.available_efforts.clear();
            }
            conv.machine_id = mid;
        }
        if let Some(prof) = profile_id {
            if conv.profile_id != prof {
                conv.backend_session_id = None;
                conv.available_models.clear();
                conv.available_efforts.clear();
            }
            conv.profile_id = prof;
        }
        if let Some(dir) = cwd {
            if conv.cwd != dir {
                conv.backend_session_id = None;
            }
            conv.cwd = dir;
        }
        conv.updated_at = next_update_seq();
        let cloned = conv.clone();
        self.save_to_disk();
        cloned
    }

    /// 显式设置/清除会话归属（不覆写语义由调用方判断，这里直接落盘）。
    pub fn set_session_scope(
        &mut self,
        conversation_id: &str,
        scope: Option<SessionScope>,
    ) -> Conversation {
        let conv = self.get_or_create(conversation_id);
        conv.scope = scope;
        conv.updated_at = next_update_seq();
        let cloned = conv.clone();
        self.save_to_disk();
        cloned
    }

    pub fn update_studio_fields(
        &mut self,
        conversation_id: &str,
        parent_conversation_id: Option<Option<String>>,
        role_label: Option<Option<String>>,
        concluded: Option<bool>,
    ) -> Conversation {
        let inherited_scope = parent_conversation_id
            .as_ref()
            .and_then(|pid| pid.as_deref())
            .map(|pid| self.inherit_parent_scope(Some(pid)));
        let conv = self.get_or_create(conversation_id);
        if let Some(pid) = parent_conversation_id {
            conv.parent_conversation_id = pid;
            if conv.scope.is_none()
                && (conv.parent_conversation_id.is_some() || conv.subagent_origin.is_some())
            {
                conv.scope = Some(inherited_scope.unwrap_or(SessionScope::Studio));
            }
        }
        if let Some(role) = role_label {
            conv.role_label = role;
        }
        if let Some(done) = concluded {
            conv.concluded = done;
        }
        conv.updated_at = next_update_seq();
        let cloned = conv.clone();
        self.save_to_disk();
        cloned
    }

    pub fn list_activity(
        &self,
        project_names: &HashMap<String, String>,
        filter: Option<&str>,
        since_ms: Option<u64>,
        limit: usize,
        scope: Option<SessionScope>,
    ) -> Vec<ActivityRecord> {
        let mut items = Vec::new();
        for conv in self.conversations.values() {
            if let Some(target) = scope {
                if self.effective_scope(conv) != target {
                    continue;
                }
            }
            let ts = conv.updated_at;
            if let Some(since) = since_ms {
                if ts > 0 && ts < since {
                    continue;
                }
            }
            let tag = conv
                .project_id
                .as_deref()
                .and_then(|pid| project_names.get(pid).cloned())
                .or_else(|| conv.active_bot_tag.as_ref().map(|b| format!("@{b}")))
                .or_else(|| {
                    conv.branch
                        .as_deref()
                        .filter(|b| !matches!(*b, "" | "main" | "master"))
                        .map(str::to_string)
                })
                .or_else(|| {
                    conv.cwd.as_deref().and_then(|c| {
                        Path::new(c)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(str::to_string)
                    })
                })
                .unwrap_or_else(|| "Session".to_string());

            let has_diff = conv.diff_added > 0 || conv.diff_removed > 0;
            let is_problem = matches!(
                conv.turn_state,
                Some(AgentTurnState::Failed | AgentTurnState::WaitingPermission | AgentTurnState::Unknown)
            ) || !conv.pending_permissions.is_empty();

            let (kind, summary) = if is_problem {
                let detail = if !conv.pending_permissions.is_empty()
                    || conv.turn_state == Some(AgentTurnState::WaitingPermission)
                {
                    "waiting approval"
                } else if conv.turn_state == Some(AgentTurnState::Unknown) {
                    "unknown outcome"
                } else {
                    "failed"
                };
                (
                    "problems",
                    format!(
                        "#{} {} · {}",
                        conv.id,
                        detail,
                        if conv.title.is_empty() { "Untitled" } else { conv.title.as_str() }
                    ),
                )
            } else if conv.turn_state == Some(AgentTurnState::Completed) && has_diff {
                (
                    "landed",
                    format!(
                        "#{} +{} -{} · {}",
                        conv.id,
                        conv.diff_added,
                        conv.diff_removed,
                        if conv.title.is_empty() { "Untitled" } else { conv.title.as_str() }
                    ),
                )
            } else {
                let suffix = conv
                    .parent_conversation_id
                    .as_deref()
                    .map(|p| format!(" from #{p}"))
                    .unwrap_or_default();
                (
                    "branches",
                    format!(
                        "#{}{} {}",
                        conv.id,
                        suffix,
                        if conv.title.is_empty() { "Untitled" } else { conv.title.as_str() }
                    ),
                )
            };

            if let Some(f) = filter {
                if f != "all" && f != kind {
                    continue;
                }
            }

            items.push(ActivityRecord {
                id: format!("act-{kind}-{}", conv.id),
                kind: kind.to_string(),
                tag,
                summary,
                timestamp_ms: ts,
                conversation_id: Some(conv.id.clone()),
            });
        }
        items.sort_by(|a, b| b.timestamp_ms.cmp(&a.timestamp_ms));
        items.truncate(limit.clamp(1, 500));
        items
    }

    pub fn set_turn_state(&mut self, conversation_id: &str, state: AgentTurnState) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        conv.turn_state = Some(state);
        if matches!(
            state,
            AgentTurnState::Idle
                | AgentTurnState::Completed
                | AgentTurnState::Cancelled
                | AgentTurnState::Failed
                | AgentTurnState::Unknown
        ) {
            conv.pending_permissions.clear();
            conv.active_channel = None;
        }
        self.save_to_disk();
    }

    pub fn resolve_permission(
        &mut self,
        conversation_id: &str,
        request_id: &str,
    ) -> Option<PendingPermission> {
        let conv = self.conversations.get_mut(conversation_id)?;
        let idx = conv
            .pending_permissions
            .iter()
            .position(|p| p.request_id == request_id)?;
        let removed = conv.pending_permissions.remove(idx);
        if conv.pending_permissions.is_empty()
            && conv.turn_state == Some(AgentTurnState::WaitingPermission)
        {
            conv.turn_state = Some(AgentTurnState::Running);
        }
        Some(removed)
    }

    pub fn active_state_json(&self) -> serde_json::Value {
        json!({
            "activeConversationId": self.active_conversation_id,
            "conversation": self.active_conversation(),
            "sessions": self.sessions(),
        })
    }

    pub fn sync_snapshot(&self, snapshots: &mut LiveSnapshotStore) {
        snapshots.publish(topics::AGENTS, self.active_state_json());
    }

    /// 在无外部 Bridge 的本地预览模式下，注入一个完整示例会话与配套 Project / Bot，
    /// 用于直观展示对话排版、Markdown 代码块、双层嵌套工具轨迹、Inspector 面板与全局搜索。
    pub fn seed_showcase_session(&mut self, projects: &mut ProjectStore, bots: &mut BotStore) {
        if !self.conversations.is_empty() {
            return;
        }

        let proj_id = "proj-bulletin-board".to_string();
        if projects.get(&proj_id).is_none() {
            let agents_md = "\
# AGENTS.md

This file provides guidance to coding agents when working with code in this repository.

## Project Overview

This is a Spring Boot microservice application for a CPMS (Centralized Procurement Management System) bulletin board system. The project is a multi-module Maven project built on the LBX framework.

## Build Commands

```bash
# Build the entire project
mvn clean install -Palimaven,changsha,cs,gz
```

## Git & Merge Conventions

- Keep both branches' `.gitignore` rules when resolving tail-append conflicts.
- Validate merges offline with `git merge-tree` before pushing to `test` or `release`.";

            projects.upsert(crate::project::Project {
                id: proj_id.clone(),
                name: "test".to_string(),
                description: "CPMS bulletin board service".to_string(),
                instructions: agents_md.to_string(),
                machine_id: Some("local".to_string()),
                workspace_path: Some("lbx-ms-biz-cpms-bulletin-board".to_string()),
                default_bot_id: None,
                knowledge_refs: vec!["AGENTS.md".to_string()],
                metadata: json!({
                    "instructions_file": "AGENTS.md",
                    "local_instructions": "# AGENTS.local.md\n\n- Prefer concise Chinese summaries with exact commit hashes.\n- Avoid modifying `.worktrees/` or `.scratch/` files."
                }),
            });
        }

        if bots.list().is_empty() {
            bots.upsert(crate::bot::Bot {
                id: "bot-coder".to_string(),
                tag: "coder".to_string(),
                name: "Code Assistant".to_string(),
                description: "Repository analysis & patch authoring".to_string(),
                system_prompt: "Focus on concise root-cause analysis and minimal diffs."
                    .to_string(),
                model: Some("claude-sonnet".to_string()),
                model_family: Some("coding".to_string()),
                tools: vec!["shell".into(), "read".into(), "search".into()],
                metadata: serde_json::Value::Null,
            });
            bots.upsert(crate::bot::Bot {
                id: "bot-reviewer".to_string(),
                tag: "reviewer".to_string(),
                name: "PR Reviewer".to_string(),
                description: "Git merge and regression review".to_string(),
                system_prompt: "Check merge conflicts, edge cases, and test coverage.".to_string(),
                model: Some("claude-opus".to_string()),
                model_family: Some("review".to_string()),
                tools: vec!["read".into(), "search".into()],
                metadata: serde_json::Value::Null,
            });
        }

        let conv_id = "session-showcase".to_string();
        let git_log_output = "\
9cd46f5cf | parents: cf516c29c 5479bbce3 | maojiaxing | 2026-11-27 09:07:49 +0800 | Merge branch 'feat_fskb-3220_20261217' into test
fc7812d7c | parents: 38ed121f3 9a8439495 | maojiaxing | 2026-11-26 23:33:01 +0800 | Merge branch 'feat_fskb-3220-integration' into fskb-3220/review-fixes
cc18d0263 | parents: 1206c1ebc 25f481dcf | maojiaxing | 2026-11-26 22:25:51 +0800 | Merge branch 'feat_fskb-3220-integration' into fskb-3220/review-fixes
589feb486 | parents: dd698c30a f138e2c3f | maojiaxing | 2026-11-26 20:01:24 +0800 | Merge branch 'feat_fskb-3220-integration' into fskb-3220/10-unified-export
cf516c29c | parents: 2346b20fa 873f7af7c | maojiaxing | 2026-11-26 13:24:08 +0800 | Merge branch 'feat_fskb-3220_20261217' into test
945777316 | parents: 6a5e8f579 903fdd4fe | maojiaxing | 2026-11-26 10:38:31 +0800 | Merge branch 'release' into 'master'
903fdd4fe | parents: a9db678e1 eb3803653 | maojiaxing | 2026-11-25 16:00:47 +0800 | Merge branch 'feat_fskb-3146_20261028' into release
2346b20fa | parents: a4e6ba7d5 dbf019b66 | 毛佳兴 | 2026-11-24 09:29:30 +0000 | Merge branch 'feat_fsbk-3192_20261118' into 'test'
a4e6ba7d5 | parents: 16b8ac747 338ed392f | 毛佳兴 | 2026-11-20 09:06:02 +0000 | Merge branch 'feat_fsbk-3192_20261118' into 'test'
6a5e8f579 | parents: 662ce7d4c a9db678e1 | 毛佳兴 | 2026-11-20 00:43:09 +0000 | Merge branch 'release' into 'master'
16b8ac747 | parents: db279824f 87b49901e | 毛佳兴 | 2026-11-19 08:22:47 +0000 | Merge branch 'feat_fsbk-3192_20261118' into 'test'";

        let turn1_steps = vec![
            ToolStep {
                id: None,
                kind: "command".into(),
                label: "Listed recent merge commits with their parents".into(),
                target: None,
                meta: None,
                command: Some("git log --merges -n 15 --format='%h | parents: %p | %an | %ci | %s'".into()),
                output: Some(git_log_output.into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "command".into(),
                label: "Showed files in last merge that differ from both parents".into(),
                target: None,
                meta: None,
                command: Some("git show --cc --stat 9cd46f5cf".into()),
                output: Some("commit 9cd46f5cf\nMerge: cf516c29c 5479bbce3\n\n .gitignore | 5 +++++\n 1 file changed, 5 insertions(+)".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "command".into(),
                label: "Showed recent reflog entries to find conflicted merges".into(),
                target: None,
                meta: None,
                command: Some("git reflog -n 12 --date=iso".into()),
                output: Some("9cd46f5cf HEAD@{2026-11-27 09:07:49 +0800}: merge feat_fskb-3220_20261217: Merge made by the 'ort' strategy.".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "command".into(),
                label: "Computed merge-base between cf516c29c and 5479bbce3".into(),
                target: None,
                meta: None,
                command: Some("git merge-base cf516c29c 5479bbce3".into()),
                output: Some("873f7af7c".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "command".into(),
                label: "Replayed merge offline with git merge-tree".into(),
                target: None,
                meta: None,
                command: Some("git merge-tree --write-tree cf516c29c 5479bbce3".into()),
                output: Some("CONFLICT (content): Merge conflict in .gitignore\nAuto-merging CONTEXT.md\nAuto-merging TaskTypeEnum.java".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "command".into(),
                label: "Inspected tail of .gitignore at merge-base 873f7af7c".into(),
                target: None,
                meta: None,
                command: Some("git show 873f7af7c:.gitignore | tail -n 5".into()),
                output: Some(".idea/\n*.iml\ntarget/\n.claude/".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "command".into(),
                label: "Diffed .gitignore on test side (873f7af7c..cf516c29c)".into(),
                target: None,
                meta: None,
                command: Some("git diff 873f7af7c..cf516c29c -- .gitignore".into()),
                output: Some("+ # Local parity verification artifacts are not repository deliverables.\n+ /.scratch/fskb-3192-implementation/parity/\n+ /.scratch/**/*.sql\n+ /.scratch/**/*.tsv".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "command".into(),
                label: "Diffed .gitignore on feature side (873f7af7c..5479bbce3)".into(),
                target: None,
                meta: None,
                command: Some("git diff 873f7af7c..5479bbce3 -- .gitignore".into()),
                output: Some("+\n+ # Local Git worktrees\n+ /.worktrees/".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "command".into(),
                label: "Located introducing commit 6b7e3889d on test branch".into(),
                target: None,
                meta: None,
                command: Some("git log -n 1 --oneline 6b7e3889d".into()),
                output: Some("6b7e3889d chore: ignore local parity scratch files".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "command".into(),
                label: "Located introducing commit bd43d0953 on feature branch".into(),
                target: None,
                meta: None,
                command: Some("git log -n 1 --oneline bd43d0953".into()),
                output: Some("bd43d0953 认领 SQL 回归和导出并忽略本地工作树".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "command".into(),
                label: "Verified final resolved .gitignore in 9cd46f5cf".into(),
                target: None,
                meta: None,
                command: Some("git show 9cd46f5cf:.gitignore | tail -n 10".into()),
                output: Some(".claude/\n# Local parity verification artifacts are not repository deliverables.\n/.scratch/fskb-3192-implementation/parity/\n/.scratch/**/*.sql\n/.scratch/**/*.tsv\n\n# Local Git worktrees\n/.worktrees/".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "command".into(),
                label: "Confirmed CONTEXT.md and TaskTypeEnum.java auto-merged cleanly".into(),
                target: None,
                meta: None,
                command: Some("git diff 9cd46f5cf^1..9cd46f5cf --stat CONTEXT.md TaskTypeEnum.java".into()),
                output: Some(" CONTEXT.md        | 14 ++++++++++++++\n TaskTypeEnum.java |  6 ++++++".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
        ];

        let turn1_reply = "\
上一次合并是 `9cd46f5cf`（11-27 09:07，把 `feat_fskb-3220_20261217` 合入 `test`）。冲突只出在一个文件上：`.gitignore`。

**根因：两边都在 `.gitignore` 末尾追加内容**

合并基是 `873f7af7c`（11-26 12:24，fskb-3220 的第一个提交），此时 `.gitignore` 以 `.claude/` 结尾，共 28 行。

- **test 侧**（经 `2346b20fa`，由 fskb-3192 合入）：`6b7e3889d` 在 `.claude/` 后面紧接着追加了 3 行 `.scratch/` 过滤规则。
- **feature 侧**：`bd43d0953`（“认领 SQL 回归和导出并忽略本地工作树”）在同一个位置追加了空行加 `# Local Git worktrees` / `/.worktrees/`。

两边在同一位置（文件末尾同一个 hunk）做了不同的插入，git 无法自动合并，所以报 **content conflict**。我用 `git merge-tree` 离线重放了这次合并，结果一致：只有 `.gitignore` 报 CONFLICT，`CONTEXT.md` 和 `TaskTypeEnum.java` 都是自动合并成功的。

**当时的解决方式**

结果是两边都保留，顺序为 test 侧的 3 行在前，feature 侧的 2 行在后：

```gitignore
.claude/
# Local parity verification artifacts are not repository deliverables.
/.scratch/fskb-3192-implementation/parity/
# Keep scratch specifications and conclusions, but exclude validation SQL and raw results.
/.scratch/**/*.sql
/.scratch/**/*.tsv

# Local Git worktrees
/.worktrees/
```";

        let turn2_steps = vec![
            ToolStep {
                id: None,
                kind: "subagent".into(),
                label: "Running subagent".into(),
                target: Some("核实 Cube 迁移可行性".into()),
                meta: None,
                command: None,
                output: None,
                detail: String::new(),
                status: "blocked".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "fetch".into(),
                label: "Fetching".into(),
                target: Some("https://code.claude.com/docs/llms.txt".into()),
                meta: None,
                command: None,
                output: Some("Error: Failed to fetch URL (HTTP 404 Not Found)".into()),
                detail: String::new(),
                status: "failed".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "search_files".into(),
                label: "Searched files".into(),
                target: Some("docs/agents/**/*.md".into()),
                meta: Some("2 files".into()),
                command: None,
                output: Some("docs/agents/migration.md\ndocs/agents/parity-checklist.md".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "search_files".into(),
                label: "Searched files".into(),
                target: Some("bulletin-board-domain/src/main/java/**/*Analyze*".into()),
                meta: Some("No files".into()),
                command: None,
                output: Some("No matching files found.".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "search_files".into(),
                label: "Searched files".into(),
                target: Some("settings*.json".into()),
                meta: Some("1 file".into()),
                command: None,
                output: Some(".claude/settings.json".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "read".into(),
                label: "Read".into(),
                target: Some("FactTableDef.java".into()),
                meta: Some("(1–145)".into()),
                command: None,
                output: Some("public final class FactTableDef {\n    private final String tableName;\n    private final List<MetricColumn> metrics;\n}".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "read".into(),
                label: "Read".into(),
                target: Some("FactTable.java".into()),
                meta: Some("(1–149)".into()),
                command: None,
                output: Some("public interface FactTable {\n    FactTableDef definition();\n}".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "read".into(),
                label: "Read".into(),
                target: Some("ActualReceiptsRecoveryEm.java".into()),
                meta: Some("(1–144)".into()),
                command: None,
                output: Some("// Actual receipts recovery entity model (lines 1-144)".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "skill".into(),
                label: "Ran skill".into(),
                target: Some("/claude-api".into()),
                meta: None,
                command: None,
                output: Some("Loaded API migration reference skill.".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "skill".into(),
                label: "Ran skill".into(),
                target: Some("/update-config".into()),
                meta: None,
                command: None,
                output: Some("Verified local configuration schema.".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "search_web".into(),
                label: "Searched web".into(),
                target: Some("Claude Code Code Mode codemode enable configuration".into()),
                meta: Some("No results".into()),
                command: None,
                output: Some("0 results returned.".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "search_text".into(),
                label: "Searched".into(),
                target: Some("code.?mode|CLAUDE_CODE.*(CODE|MODE)|\"env\"|enable.*code".into()),
                meta: Some("3 matches in 1 file".into()),
                command: None,
                output: Some(".claude/settings.json:4:  \"env\": {\n.claude/settings.json:5:    \"CLAUDE_CODE_ENABLE_CODE_MODE\": \"1\"\n.claude/settings.json:6:  }".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
            ToolStep {
                id: None,
                kind: "command".into(),
                label: "Checked Claude Code version and available startup options".into(),
                target: None,
                meta: None,
                command: Some("claude --version && claude --help | head -n 6".into()),
                output: Some("2.1.0 (Claude Code)\nUsage: claude [options] [command]".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
        ];

        let turn2_reply = "\
已完成本地配置与 Cube 迁移前置检查，结论如下：

- **本地配置**：在 `.claude/settings.json` 中命中 3 处相关配置项，已通过 `/update-config` 校验格式有效。
- **代码结构**：核对了 `FactTableDef.java`、`FactTable.java` 与 `ActualReceiptsRecoveryEm.java`，实体字段与指标定义保持一致。
- **阻塞与失败项**：子代理任务 `核实 Cube 迁移可行性` 当前处于 **Blocked** 状态（等待确认目标数据源），外网文档拉取 `llms.txt` 返回 **Failed**，但不影响本地代码分析。";

        let messages = vec![
            ChatMessage {
                id: "msg-u-1".into(),
                role: MessageRole::User,
                level: None,
                content: "上一次合并为什么会存在冲突".into(),
                thinking: None,
                thinking_duration_ms: None,
                bot_tag: None,
                turn_id: Some("turn-demo-1".into()),
                steps: vec![],
                attachments: Vec::new(),
                model_provenance: None,
                session_message: None,
            },
            ChatMessage {
                id: "msg-a-2".into(),
                role: MessageRole::Assistant,
                level: None,
                content: turn1_reply.into(),
                thinking: Some(
                    "用户想定位上一次合并产生冲突的具体原因。\n\n先查看最近的 git merge 提交记录与双亲差异，确认冲突集中在哪些文件以及各自引入的改动。"
                        .into(),
                ),
                thinking_duration_ms: Some(3200),
                bot_tag: None,
                turn_id: Some("turn-demo-1".into()),
                steps: turn1_steps,
                attachments: Vec::new(),
                model_provenance: None,
                session_message: None,
            },
            ChatMessage {
                id: "msg-u-3".into(),
                role: MessageRole::User,
                level: None,
                content: "再帮我检查一下本地配置和 Cube 迁移可行性".into(),
                thinking: None,
                thinking_duration_ms: None,
                bot_tag: None,
                turn_id: Some("turn-demo-2".into()),
                steps: vec![],
                attachments: Vec::new(),
                model_provenance: None,
                session_message: None,
            },
            ChatMessage {
                id: "msg-a-4".into(),
                role: MessageRole::Assistant,
                level: None,
                content: turn2_reply.into(),
                thinking: None,
                thinking_duration_ms: None,
                bot_tag: None,
                turn_id: Some("turn-demo-2".into()),
                steps: turn2_steps,
                attachments: Vec::new(),
                model_provenance: None,
                session_message: None,
            },
        ];

        let tokens = estimate_tokens(&messages);
        let conv = Conversation {
            id: conv_id.clone(),
            title: "上次合并冲突原因".into(),
            updated_at: next_update_seq(),
            project_id: Some(proj_id),
            active_bot_tag: None,
            model_family: None,
            pinned_model: None,
            effort_override: None,
            last_model_provenance: None,
            model: None,
            available_models: vec![],
            effort: None,
            available_efforts: vec![],
            permission_mode: "manual".into(),
            branch: Some("test".into()),
            context_tokens: tokens,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            context_window: None,
            tokens_per_sec: None,
            diff_added: 11_543,
            diff_removed: 408,
            scope: None,
            parent_conversation_id: None,
            subagent_origin: None,
            role_label: None,
            concluded: false,
            turn_state: Some(AgentTurnState::Completed),
            awaiting_children_resume: false,
            auto_resume_count: 0,
            active_turn_id: Some("turn-demo-2".into()),
            projected_seq: 0,
            session_projected_seq: 0,
            history_incomplete: false,
            active_channel: None,
            session_channel: None,
            backend_session_id: None,
            machine_id: None,
            profile_id: None,
            cwd: None,
            messages,
            pending_permissions: vec![],
        };

        self.conversations.insert(conv_id.clone(), conv);
        self.active_conversation_id = conv_id;
    }
}

pub type ActiveStreamMap = Arc<Mutex<HashMap<String, mpsc::UnboundedSender<BridgeStreamOutgoing>>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct MirroredDeltaKey {
    scope_sid: Option<String>,
    scope_tc: Option<String>,
    ev_type: String,
    text: String,
}

/// 在 `turn_attach` 与 `session_attach` 并存期间，对镜像的非幂等增量帧做对称去重（消除通道时序竞态）。
#[derive(Default)]
struct StreamDeduper {
    seen_on_turn: std::collections::VecDeque<MirroredDeltaKey>,
    seen_on_session: std::collections::VecDeque<MirroredDeltaKey>,
}

impl StreamDeduper {
    const MAX_ENTRIES: usize = 4096;

    fn should_skip(&mut self, from_session_stream: bool, key: MirroredDeltaKey) -> bool {
        let (other, mine) = if from_session_stream {
            (&mut self.seen_on_turn, &mut self.seen_on_session)
        } else {
            (&mut self.seen_on_session, &mut self.seen_on_turn)
        };
        if let Some(pos) = other.iter().position(|k| k == &key) {
            other.remove(pos);
            return true;
        }
        if mine.len() >= Self::MAX_ENTRIES {
            mine.pop_front();
        }
        mine.push_back(key);
        false
    }

    fn clear_session_pending(&mut self) {
        self.seen_on_session.clear();
    }
}

/// 持久化 `agent.session_attach` 会话流注册表（独立于 `turn_attach`，承载 post-idle 后台子代理流、审批与定向取消）。
#[derive(Clone, Default)]
pub struct SessionStreamMap {
    streams: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<BridgeStreamOutgoing>>>>,
    dedupers: Arc<Mutex<HashMap<String, Arc<Mutex<StreamDeduper>>>>>,
    closed: Arc<Mutex<std::collections::HashSet<String>>>,
}

impl SessionStreamMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_sender(&self, conversation_id: &str) -> Option<mpsc::UnboundedSender<BridgeStreamOutgoing>> {
        self.streams.lock().unwrap().get(conversation_id).cloned()
    }

    pub fn is_attached(&self, conversation_id: &str) -> bool {
        self.streams.lock().unwrap().contains_key(conversation_id)
    }

    fn insert_sender(
        &self,
        conversation_id: String,
        tx: mpsc::UnboundedSender<BridgeStreamOutgoing>,
    ) -> Option<mpsc::UnboundedSender<BridgeStreamOutgoing>> {
        self.closed.lock().unwrap().remove(&conversation_id);
        self.streams.lock().unwrap().insert(conversation_id, tx)
    }

    fn remove_if_same(
        &self,
        conversation_id: &str,
        tx: &mpsc::UnboundedSender<BridgeStreamOutgoing>,
    ) -> bool {
        let mut guard = self.streams.lock().unwrap();
        if guard
            .get(conversation_id)
            .is_some_and(|current| current.same_channel(tx))
        {
            guard.remove(conversation_id);
            true
        } else {
            false
        }
    }

    fn is_current(
        &self,
        conversation_id: &str,
        tx: &mpsc::UnboundedSender<BridgeStreamOutgoing>,
    ) -> bool {
        self.streams
            .lock()
            .unwrap()
            .get(conversation_id)
            .is_some_and(|current| current.same_channel(tx))
    }

    fn deduper_for(&self, conversation_id: &str) -> Arc<Mutex<StreamDeduper>> {
        self.dedupers
            .lock()
            .unwrap()
            .entry(conversation_id.to_string())
            .or_default()
            .clone()
    }

    pub fn is_closed(&self, conversation_id: &str) -> bool {
        self.closed.lock().unwrap().contains(conversation_id)
    }

    pub fn reopen(&self, conversation_id: &str) {
        self.closed.lock().unwrap().remove(conversation_id);
    }

    pub fn close(&self, conversation_id: &str) {
        self.closed
            .lock()
            .unwrap()
            .insert(conversation_id.to_string());
        if let Some(tx) = self.streams.lock().unwrap().remove(conversation_id) {
            let _ = tx.send(BridgeStreamOutgoing::Close);
        }
        self.dedupers.lock().unwrap().remove(conversation_id);
    }
}

fn map_subagent_state(
    state: Option<&str>,
    stop_reason: Option<&str>,
    error_message: Option<&str>,
) -> Option<AgentTurnState> {
    let raw = state?.trim().to_ascii_lowercase();
    match raw.as_str() {
        "running" | "working" | "busy" | "in_progress" => Some(AgentTurnState::Running),
        "waiting_permission" | "blocked" => Some(AgentTurnState::WaitingPermission),
        "cancelled" | "canceled" => Some(AgentTurnState::Cancelled),
        "failed" | "error" => Some(AgentTurnState::Failed),
        "idle" | "completed" | "done" => {
            let sr = stop_reason.unwrap_or("").trim().to_ascii_lowercase();
            if sr == "cancelled" || sr == "canceled" || sr == "steered" {
                Some(AgentTurnState::Cancelled)
            } else if sr == "failed" || sr == "error" || error_message.is_some() {
                Some(AgentTurnState::Failed)
            } else {
                Some(AgentTurnState::Completed)
            }
        }
        _ => None,
    }
}

fn can_cancel_override_needed(can_cancel: &bool, next_state: AgentTurnState) -> bool {
    *can_cancel
        && matches!(
            next_state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Cancelled
        )
}

fn embedded_subagent_session_conversation_id(root_id: &str, native_session_id: &str) -> String {
    format!("sub:{root_id}:s:{native_session_id}")
}

fn normalize_tool_kind(raw: Option<&str>) -> String {
    match raw.unwrap_or("").to_ascii_lowercase().as_str() {
        "read" | "read_file" => "read".into(),
        "edit" | "write" | "write_file" => "edit".into(),
        "search_files" | "glob" | "find" => "search_files".into(),
        "search_text" | "grep" | "search" => "search_text".into(),
        "search_web" | "web_search" => "search_web".into(),
        "fetch" | "web_fetch" => "fetch".into(),
        "skill" => "skill".into(),
        "subagent" | "task" => "subagent".into(),
        "execute" | "shell" | "bash" | "command" => "command".into(),
        _ => "other".into(),
    }
}

fn turn_state_to_step_status(state: AgentTurnState) -> &'static str {
    match state {
        AgentTurnState::Idle => "idle",
        AgentTurnState::Running => "running",
        AgentTurnState::WaitingPermission => "blocked",
        AgentTurnState::Completed => "done",
        AgentTurnState::Cancelled => "cancelled",
        AgentTurnState::Failed | AgentTurnState::Unknown => "failed",
    }
}

fn truncate_resume_excerpt(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(max_chars).collect();
    format!("{head}…")
}

fn normalize_tool_status(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "completed" | "done" | "ok" | "succeeded" => "done".into(),
        "cancelled" | "canceled" | "aborted" => "cancelled".into(),
        "failed" | "error" => "failed".into(),
        "blocked" | "waiting" | "waiting_permission" => "blocked".into(),
        _ => "running".into(),
    }
}

fn tool_status_to_turn_state(status: &str) -> AgentTurnState {
    match status.to_ascii_lowercase().as_str() {
        "done" | "completed" => AgentTurnState::Completed,
        "cancelled" | "canceled" | "aborted" => AgentTurnState::Cancelled,
        "failed" | "error" => AgentTurnState::Failed,
        "blocked" | "waiting_permission" => AgentTurnState::WaitingPermission,
        _ => AgentTurnState::Running,
    }
}

fn embedded_subagent_conversation_id(parent_id: &str, tool_call_id: &str) -> String {
    format!("sub:{parent_id}:{tool_call_id}")
}

fn is_hosted_subagent_mcp_tool(title: &str) -> bool {
    let tl = title.trim().to_ascii_lowercase();
    let tail = tl
        .rsplit([':', '/', '.'])
        .next()
        .unwrap_or(&tl)
        .trim();
    let tail = tail.strip_prefix("mcp__ewe_subagent__").unwrap_or(tail);
    matches!(
        tail,
        "subagent_spawn" | "subagent_wait" | "subagent_message" | "subagent_cancel"
    )
}

fn is_subagent_tool_call(kind: &str, title: &str, input_summary: Option<&str>) -> bool {
    // A 类托管子代理编排 MCP 工具由 Sheepcote `AgentSessionChanged` / `subagent_linked` 建会话，
    // 绝不能再走 B 类 `EmbeddedReadOnly` 路径制造重复卡片。
    if is_hosted_subagent_mcp_tool(title) {
        return false;
    }
    if kind == "subagent" {
        return true;
    }
    let tl = title.trim().to_ascii_lowercase();
    if tl.starts_with("agent:") || tl.starts_with("subagent") || tl.starts_with("run subagent") {
        return true;
    }
    if let Some(raw) = input_summary {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) {
            if obj.contains_key("subagent_type")
                || obj.contains_key("subagentType")
                || obj.contains_key("agent_type")
            {
                return true;
            }
            if tl == "agent" && (obj.contains_key("prompt") || obj.contains_key("description")) {
                return true;
            }
        }
    }
    false
}

/// 判断内生子代理工具输出是否表明子代理只是异步启动并在后台继续运行（例如 Pi `Agent` 默认 `run_in_background: true`）。
fn is_background_subagent_output(output: Option<&str>) -> bool {
    let Some(raw) = output.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let lower = raw.to_ascii_lowercase();
    if lower.contains("running in the background")
        || lower.contains("started in the background")
        || lower.contains("launched in the background")
    {
        return true;
    }
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        let details_status = val
            .pointer("/details/status")
            .or_else(|| val.get("status"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase());
        if matches!(details_status.as_deref(), Some("running" | "in_progress")) {
            return true;
        }
    }
    false
}

/// 从后台子代理启动输出中提取短 ID，例如：
/// - `Agent "coordinator" (e9b0719b) is running in the background. ... Address it as "e9b0719b"`
/// - `{"details": {"agentId": "dd570b2c", "status": "running"}}`
fn extract_background_agent_id(output: Option<&str>) -> Option<String> {
    let raw = output.map(str::trim).filter(|s| !s.is_empty())?;
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        if let Some(id) = val
            .pointer("/details/agentId")
            .or_else(|| val.pointer("/details/agent_id"))
            .or_else(|| val.get("agentId"))
            .or_else(|| val.get("agent_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(id.to_string());
        }
    }
    if let Some(idx) = raw.find("Address it as \"") {
        let rest = &raw[idx + "Address it as \"".len()..];
        if let Some(end) = rest.find('"') {
            let candidate = rest[..end].trim();
            if !candidate.is_empty() && candidate.len() <= 64 {
                return Some(candidate.to_string());
            }
        }
    }
    if let Some(bg_idx) = raw.to_ascii_lowercase().find("is running in the background") {
        let prefix = raw[..bg_idx].trim_end();
        if let Some(stripped) = prefix.strip_suffix(')')
            && let Some(open_idx) = stripped.rfind('(')
        {
            let candidate = stripped[open_idx + 1..].trim();
            if !candidate.is_empty()
                && candidate.len() <= 64
                && !candidate.chars().any(char::is_whitespace)
            {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

/// 解析 Pi `ListAgents` 输出中的各后台子代理状态，例如：
/// `coordinator (be2a3d16) · coordinator · stopped · 修复 Studio 侧栏切换`
fn parse_list_agents_statuses(output: &str) -> Vec<(String, AgentTurnState)> {
    let mut out = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(open) = line.find('(') else {
            continue;
        };
        let Some(close_rel) = line[open + 1..].find(')') else {
            continue;
        };
        let agent_id = line[open + 1..open + 1 + close_rel].trim();
        if agent_id.is_empty() || agent_id.chars().any(char::is_whitespace) {
            continue;
        }
        let rest = &line[open + 1 + close_rel + 1..];
        let mut found_state = None;
        for part in rest.split('·').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "running" | "in_progress" | "working" => {
                    found_state = Some(AgentTurnState::Running);
                    break;
                }
                "stopped" | "completed" | "done" | "finished" => {
                    found_state = Some(AgentTurnState::Completed);
                    break;
                }
                "failed" | "error" => {
                    found_state = Some(AgentTurnState::Failed);
                    break;
                }
                "cancelled" | "canceled" | "aborted" => {
                    found_state = Some(AgentTurnState::Cancelled);
                    break;
                }
                _ => {}
            }
        }
        if let Some(st) = found_state {
            out.push((agent_id.to_string(), st));
        }
    }
    out
}

fn extract_task_stop_agent_id(input_summary: Option<&str>, output: Option<&str>) -> Option<String> {
    if let Some(raw) = input_summary.map(str::trim).filter(|s| !s.is_empty())
        && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw)
    {
        for key in ["agent_id", "agentId", "id", "task_id", "taskId", "target"] {
            if let Some(v) = obj
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(v.to_string());
            }
        }
    }
    extract_background_agent_id(output)
}

fn parse_subagent_input(
    title: &str,
    input_summary: Option<&str>,
) -> (String, Option<String>, Option<String>) {
    let mut role_label: Option<String> = None;
    let mut desc: Option<String> = None;
    let mut prompt: Option<String> = None;

    if let Some(raw) = input_summary.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) {
            let pick = |keys: &[&str]| {
                keys.iter().find_map(|k| {
                    obj.get(*k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
            };
            role_label =
                pick(&["subagent_type", "subagentType", "agent_type", "role", "agent", "name"]);
            desc = pick(&["description", "title", "summary"]);
            prompt = pick(&["prompt", "task", "instructions", "message"]);
        } else {
            prompt = Some(raw.to_string());
        }
    }

    let cleaned_title = title.trim();
    let conv_title = desc
        .or_else(|| {
            (!cleaned_title.is_empty() && !cleaned_title.eq_ignore_ascii_case("tool call"))
                .then(|| cleaned_title.to_string())
        })
        .or_else(|| role_label.clone())
        .unwrap_or_else(|| "Subagent".to_string());

    (conv_title, role_label, prompt)
}

fn pick_ready_profile(profiles_resp: &Value) -> Option<(String, Option<String>)> {
    let items = profiles_resp.get("items").and_then(Value::as_array)?;
    let machine_id = profiles_resp
        .get("machine_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    // 优先选择 available == true 且 auth_status == "ready" 的 profile
    let best = items
        .iter()
        .find(|p| {
            p.get("available").and_then(Value::as_bool) == Some(true)
                && p.get("auth_status").and_then(Value::as_str) == Some("ready")
        })
        .or_else(|| {
            items
                .iter()
                .find(|p| p.get("available").and_then(Value::as_bool) == Some(true))
        })?;
    let pid = best.get("profile_id").and_then(Value::as_str)?.to_string();
    Some((pid, machine_id))
}

fn extract_models_from_event(event: &Value) -> (Option<String>, Vec<AgentModelOption>) {
    if let Some(models) = event.get("models").and_then(Value::as_object) {
        let current = models
            .get("current_model_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let available: Vec<AgentModelOption> = models
            .get("available_models")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let model_id = item
                            .get("model_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())?
                            .to_string();
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&model_id)
                            .to_string();
                        let description = item
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        Some(AgentModelOption {
                            model_id,
                            name,
                            description,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if current.is_some() || !available.is_empty() {
            return (current, available);
        }
    }

    if let Some(opts) = event.get("config_options").and_then(Value::as_array) {
        for opt in opts {
            let is_model = opt.get("id").and_then(Value::as_str) == Some("model")
                || opt.get("category").and_then(Value::as_str) == Some("model");
            if !is_model {
                continue;
            }
            let current = opt
                .get("current_value")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let available: Vec<AgentModelOption> = opt
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let model_id = item
                                .get("value")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())?
                                .to_string();
                            let name = item
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(&model_id)
                                .to_string();
                            let description = item
                                .get("description")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            Some(AgentModelOption {
                                model_id,
                                name,
                                description,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if current.is_some() || !available.is_empty() {
                return (current, available);
            }
        }
    }

    (None, Vec::new())
}

fn extract_efforts_from_event(event: &Value) -> (Option<String>, Vec<AgentEffortOption>) {
    let Some(opts) = event.get("config_options").and_then(Value::as_array) else {
        return (None, Vec::new());
    };
    for opt in opts {
        let category = opt.get("category").and_then(Value::as_str);
        let id = opt.get("id").and_then(Value::as_str);
        let is_effort = category == Some("thought_level")
            || matches!(id, Some("thought_level" | "effort" | "reasoning_effort"));
        if !is_effort {
            continue;
        }
        let current = opt
            .get("current_value")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let available: Vec<AgentEffortOption> = opt
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let value = item
                            .get("value")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())?
                            .to_string();
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&value)
                            .to_string();
                        let description = item
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        Some(AgentEffortOption {
                            value,
                            name,
                            description,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if current.is_some() || !available.is_empty() {
            return (current, available);
        }
    }
    (None, Vec::new())
}

fn write_conversations_snapshot(path: &Path, items: &[Conversation]) {
    if let Ok(json) = serde_json::to_vec_pretty(items)
        && let Err(err) = write_atomic(path, &json)
    {
        log::warn!("保存会话失败: {err}");
    }
}

struct StreamProjectState {
    thinking_started_at: Option<std::time::Instant>,
    scoped_text_seen: std::collections::HashSet<String>,
    chunked_subagents: std::collections::HashSet<String>,
}

impl StreamProjectState {
    fn new() -> Self {
        Self {
            thinking_started_at: None,
            scoped_text_seen: std::collections::HashSet::new(),
            chunked_subagents: std::collections::HashSet::new(),
        }
    }
}

struct ProjectedOutcome {
    changed: bool,
    saw_terminal: bool,
    should_notify_now: bool,
    saw_subagent_activity: bool,
    resume_plan: Option<IdleParentResumePlan>,
}

/// 将单条下行 `AgentTurnStreamEnvelope` 投影到 `AgentManager`（同时复用于 `agent.turn_attach` 与 `agent.session_attach`）。
#[allow(clippy::too_many_arguments)]
fn project_stream_envelope(
    guard: &mut AgentManager,
    root_conv_id: &str,
    turn_id: &str,
    channel: u32,
    tx: &mpsc::UnboundedSender<BridgeStreamOutgoing>,
    env: &Value,
    from_session_stream: bool,
    deduper: Option<&Arc<Mutex<StreamDeduper>>>,
    state: &mut StreamProjectState,
) -> ProjectedOutcome {
    let mut outcome = ProjectedOutcome {
        changed: false,
        saw_terminal: false,
        should_notify_now: false,
        saw_subagent_activity: false,
        resume_plan: None,
    };
    let event = env.get("event").unwrap_or(env);
    let Some(ev_type) = event.get("type").and_then(Value::as_str) else {
        return outcome;
    };

    let root_backend_sid = guard
        .conversations
        .get(root_conv_id)
        .and_then(|c| c.backend_session_id.clone());
    let scope_sid = env
        .get("scope_session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && root_backend_sid.as_deref() != Some(*s))
        .map(str::to_string);
    let scope_tc_id = env
        .get("scope_tool_call_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let is_scoped = scope_sid.is_some() || scope_tc_id.is_some();
    if is_scoped {
        outcome.saw_subagent_activity = true;
    }

    // `turn_attach` 与 `session_attach` 并存期间，对镜像的非幂等文本增量对称去重，防止双倍拼接。
    if let Some(dedup) = deduper {
        let is_mirrored_delta = match ev_type {
            "text_delta"
            | "thought_delta"
            | "thinking_delta"
            | "tool_call_content_chunk"
            | "user_message_chunk" => is_scoped,
            "session_message_chunk" => true,
            _ => false,
        };
        if is_mirrored_delta {
            let delta_text = event
                .get("text")
                .or_else(|| event.get("thinking"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let key = MirroredDeltaKey {
                scope_sid: scope_sid.clone(),
                scope_tc: scope_tc_id.clone(),
                ev_type: ev_type.to_string(),
                text: delta_text,
            };
            if dedup.lock().unwrap().should_skip(from_session_stream, key) {
                return outcome;
            }
        }
    }

    // 优先处理 `subagent_updated`（可声明/更新任意层级的子会话，包括孙子会话）
    if ev_type == "subagent_updated" {
        if let Some(child_sid) = event
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let parent_sid = event
                .get("parent_session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let parent_conv_id = parent_sid
                .and_then(|psid| guard.find_embedded_subagent_by_native_session_id(root_conv_id, psid))
                .unwrap_or_else(|| root_conv_id.to_string());
            let meta_tc = event
                .get("meta")
                .and_then(|m| {
                    m.get("parentToolCallId")
                        .or_else(|| m.get("parent_tool_call_id"))
                })
                .and_then(Value::as_str)
                .or(scope_tc_id.as_deref());
            let title = event.get("title").and_then(Value::as_str);
            let description = event.get("description").and_then(Value::as_str);
            let cwd = event.get("cwd").and_then(Value::as_str);
            let can_cancel = event.get("can_cancel").and_then(Value::as_bool);
            let sub_state = event.get("state").and_then(Value::as_str);
            let stop_reason = event.get("stop_reason").and_then(Value::as_str);
            let error_message = event.get("error_message").and_then(Value::as_str);
            let parent_turn = if from_session_stream { "" } else { turn_id };
            let child_id = guard.ensure_embedded_subagent_by_session(
                root_conv_id,
                &parent_conv_id,
                parent_turn,
                child_sid,
                meta_tc,
                title,
                description,
                cwd,
                can_cancel,
                sub_state,
                stop_reason,
                error_message,
                None,
            );
            if let Some(tc_id) = meta_tc {
                let p_turn = guard
                    .conversations
                    .get(&parent_conv_id)
                    .and_then(|c| c.active_turn_id.clone())
                    .unwrap_or_else(|| turn_id.to_string());
                guard.link_tool_step_child(&parent_conv_id, &p_turn, tc_id, &child_id);
            }
            outcome.changed = true;
            outcome.saw_subagent_activity = true;
        }
        return outcome;
    }

    // 路由优先级：`scope_session_id` → `scope_tool_call_id` → root
    let (target_conv_id, target_turn_id, scope_key) = if let Some(ref child_sid) = scope_sid {
        let child_id = if let Some(existing) =
            guard.find_embedded_subagent_by_native_session_id(root_conv_id, child_sid)
        {
            if let Some(ref ptc) = scope_tc_id {
                let mut parent_id_for_link: Option<String> = None;
                if let Some(c) = guard.conversations.get_mut(&existing) {
                    parent_id_for_link = c.parent_conversation_id.clone();
                    if let Some(SubagentOrigin::EmbeddedReadOnly {
                        ref mut parent_tool_call_id,
                        ..
                    }) = c.subagent_origin
                    {
                        if parent_tool_call_id.is_none() {
                            *parent_tool_call_id = Some(ptc.clone());
                        }
                    }
                }
                if let Some(pid) = parent_id_for_link {
                    let p_turn = guard
                        .conversations
                        .get(&pid)
                        .and_then(|c| c.active_turn_id.clone())
                        .unwrap_or_else(|| turn_id.to_string());
                    guard.link_tool_step_child(&pid, &p_turn, ptc, &existing);
                }
            }
            existing
        } else {
            let parent_turn = if from_session_stream { "" } else { turn_id };
            let cid = guard.ensure_embedded_subagent_by_session(
                root_conv_id,
                root_conv_id,
                parent_turn,
                child_sid,
                scope_tc_id.as_deref(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            if let Some(ref ptc) = scope_tc_id {
                guard.link_tool_step_child(root_conv_id, turn_id, ptc, &cid);
            }
            cid
        };
        let child_turn = guard
            .conversations
            .get(&child_id)
            .and_then(|c| c.active_turn_id.clone())
            .unwrap_or_else(|| format!("{turn_id}:{child_sid}"));
        (child_id, child_turn, Some(child_sid.clone()))
    } else if let Some(ref parent_tc) = scope_tc_id {
        let child_id = guard.ensure_embedded_subagent_conversation(
            root_conv_id,
            turn_id,
            parent_tc,
            parent_tc,
            None,
            None,
        );
        guard.link_tool_step_child(root_conv_id, turn_id, parent_tc, &child_id);
        (
            child_id,
            format!("{turn_id}:{parent_tc}"),
            Some(parent_tc.clone()),
        )
    } else {
        (root_conv_id.to_string(), turn_id.to_string(), None)
    };

    match ev_type {
        "session_bound" | "config_updated" if !is_scoped => {
            let (current_model, available_models) = extract_models_from_event(event);
            if current_model.is_some() || !available_models.is_empty() {
                guard.set_session_models(root_conv_id, current_model, available_models);
                outcome.changed = true;
            }
            let (current_effort, available_efforts) = extract_efforts_from_event(event);
            if current_effort.is_some() || !available_efforts.is_empty() {
                guard.set_session_efforts(root_conv_id, current_effort, available_efforts);
                outcome.changed = true;
            }
        }
        // 主会话与宿主托管会话（!is_scoped）只保留宿主写入的干净 `msg-u-*` 用户气泡；
        // 后端回显的 `user_message` / `user_message_chunk` 携带注入前缀的完整 prompt_text，必须忽略。
        // 仅内生子代理（is_scoped）才将这些事件投影为入站任务/追问。
        "user_message" if is_scoped => {
            if let (Some(msg_id), Some(text)) = (
                event.get("message_id").and_then(Value::as_str),
                event.get("text").and_then(Value::as_str),
            ) {
                guard.upsert_stream_user_message(&target_conv_id, &target_turn_id, msg_id, text);
                outcome.changed = true;
            }
        }
        "user_message_chunk" if is_scoped => {
            if let (Some(msg_id), Some(text)) = (
                event.get("message_id").and_then(Value::as_str),
                event.get("text").and_then(Value::as_str),
            ) {
                guard.append_stream_user_message_chunk(
                    &target_conv_id,
                    &target_turn_id,
                    msg_id,
                    text,
                );
                outcome.changed = true;
            }
        }
        "session_message" => {
            if let Some(msg_id) = event.get("message_id").and_then(Value::as_str) {
                let sender_sid = event.get("sender_session_id").and_then(Value::as_str);
                let recipient_sid = event.get("recipient_session_id").and_then(Value::as_str);
                let text = event.get("text").and_then(Value::as_str);
                guard.upsert_session_message(
                    root_conv_id,
                    &target_conv_id,
                    &target_turn_id,
                    msg_id,
                    sender_sid,
                    recipient_sid,
                    text,
                );
                outcome.changed = true;
            }
        }
        "session_message_chunk" => {
            if let (Some(msg_id), Some(text)) = (
                event.get("message_id").and_then(Value::as_str),
                event.get("text").and_then(Value::as_str),
            ) {
                guard.append_session_message_chunk(
                    &target_conv_id,
                    &target_turn_id,
                    msg_id,
                    text,
                );
                outcome.changed = true;
            }
        }
        "thought_delta" | "thinking_delta" => {
            let text = event
                .get("text")
                .or_else(|| event.get("thinking"))
                .and_then(Value::as_str);
            if let Some(text) = text {
                let duration = if !is_scoped && !from_session_stream {
                    let started = state
                        .thinking_started_at
                        .get_or_insert_with(std::time::Instant::now);
                    Some(started.elapsed().as_millis() as u64)
                } else {
                    None
                };
                guard.append_assistant_thinking(&target_conv_id, &target_turn_id, text, duration);
                outcome.changed = true;
            }
        }
        "thought_replaced" => {
            if let Some(text) = event.get("text").and_then(Value::as_str) {
                guard.replace_assistant_thinking(&target_conv_id, &target_turn_id, text);
                outcome.changed = true;
            }
        }
        "text_delta" => {
            if !is_scoped {
                if let Some(started) = state.thinking_started_at.take() {
                    guard.set_thinking_duration(
                        root_conv_id,
                        turn_id,
                        started.elapsed().as_millis() as u64,
                    );
                }
            } else {
                if let Some(ref k) = scope_key {
                    state.scoped_text_seen.insert(k.clone());
                }
                if let Some(ref ptc) = scope_tc_id {
                    state.scoped_text_seen.insert(ptc.clone());
                }
            }
            if let Some(text) = event.get("text").and_then(Value::as_str) {
                guard.append_assistant_delta(&target_conv_id, &target_turn_id, text);
                outcome.changed = true;
            }
        }
        "text_replaced" => {
            if let Some(ref k) = scope_key {
                state.scoped_text_seen.insert(k.clone());
            }
            if let Some(ref ptc) = scope_tc_id {
                state.scoped_text_seen.insert(ptc.clone());
            }
            if let Some(text) = event.get("text").and_then(Value::as_str) {
                guard.replace_assistant_text(&target_conv_id, &target_turn_id, text);
                outcome.changed = true;
            }
        }
        "tool_call_content_chunk" => {
            if let (Some(tc_id), Some(text)) = (
                event.get("tool_call_id").and_then(Value::as_str),
                event.get("text").and_then(Value::as_str),
            ) {
                if let Some((step_kind, child_conv_id)) =
                    guard.append_tool_step_output(&target_conv_id, &target_turn_id, tc_id, text)
                {
                    if !is_scoped
                        && step_kind == "subagent"
                        && !state.scoped_text_seen.contains(tc_id)
                    {
                        if let Some(child_id) = child_conv_id {
                            let has_native_sid = guard
                                .conversations
                                .get(&child_id)
                                .is_some_and(|c| {
                                    matches!(
                                        &c.subagent_origin,
                                        Some(SubagentOrigin::EmbeddedReadOnly {
                                            native_session_id: Some(_),
                                            ..
                                        })
                                    )
                                });
                            if !has_native_sid {
                                state.chunked_subagents.insert(tc_id.to_string());
                                guard.append_assistant_delta(
                                    &child_id,
                                    &format!("{turn_id}:{tc_id}"),
                                    text,
                                );
                            }
                        }
                    }
                    outcome.changed = true;
                }
            }
        }
        "subagent_linked" if !is_scoped => {
            if let (Some(tc_id), Some(child_sid)) = (
                event.get("tool_call_id").and_then(Value::as_str),
                event.get("child_session_id").and_then(Value::as_str),
            ) {
                let child_tid = event.get("child_turn_id").and_then(Value::as_str);
                let role = event.get("role_label").and_then(Value::as_str);
                let child_id = guard.ensure_hosted_subagent_conversation(
                    root_conv_id,
                    child_sid,
                    child_tid,
                    Some(tc_id),
                    role,
                    None,
                    None,
                );
                guard.link_tool_step_child(root_conv_id, turn_id, tc_id, &child_id);
                outcome.changed = true;
            }
        }
        "tool_call" => {
            if !is_scoped {
                if let Some(started) = state.thinking_started_at.take() {
                    guard.set_thinking_duration(
                        root_conv_id,
                        turn_id,
                        started.elapsed().as_millis() as u64,
                    );
                }
            }
            let tool_id = event
                .get("tool_call_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let mut kind = normalize_tool_kind(event.get("kind").and_then(Value::as_str));
            let title = event
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Tool call")
                .to_string();
            let mut status = normalize_tool_status(
                event
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("running"),
            );
            let target = event
                .get("locations")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|loc| loc.get("path"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let command = event
                .get("input_summary")
                .and_then(Value::as_str)
                .map(str::to_string);
            let output = event
                .get("output_summary")
                .and_then(Value::as_str)
                .or_else(|| event.get("diff").and_then(Value::as_str))
                .map(str::to_string);
            let session_refs: Vec<String> = event
                .get("session_refs")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();

            let mut child_conversation_id = None;
            if let Some(ref_sid) = session_refs.first() {
                kind = "subagent".into();
                let child_id = if let Some(existing) =
                    guard.find_embedded_subagent_by_native_session_id(root_conv_id, ref_sid)
                {
                    if let (Some(tc), Some(c)) =
                        (tool_id.as_deref(), guard.conversations.get_mut(&existing))
                    {
                        if let Some(SubagentOrigin::EmbeddedReadOnly {
                            ref mut parent_tool_call_id,
                            ..
                        }) = c.subagent_origin
                        {
                            if parent_tool_call_id.is_none() {
                                *parent_tool_call_id = Some(tc.to_string());
                            }
                        }
                    }
                    existing
                } else {
                    let parent_turn = if from_session_stream { "" } else { turn_id };
                    guard.ensure_embedded_subagent_by_session(
                        root_conv_id,
                        &target_conv_id,
                        parent_turn,
                        ref_sid,
                        tool_id.as_deref(),
                        Some(&title),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                };
                // 若子会话仍处于后台运行态，避免父启动工具返回 `done` 误把父工具卡过早标 done。
                let child_still_running = guard.conversations.get(&child_id).is_some_and(|c| {
                    matches!(
                        c.turn_state,
                        Some(AgentTurnState::Running | AgentTurnState::WaitingPermission)
                    ) && matches!(
                        c.subagent_origin,
                        Some(SubagentOrigin::EmbeddedReadOnly {
                            background: true,
                            ..
                        })
                    )
                });
                if child_still_running && status == "done" {
                    status = "running".into();
                }
                child_conversation_id = Some(child_id);
                outcome.saw_subagent_activity = true;
            } else if !is_scoped && is_subagent_tool_call(&kind, &title, command.as_deref()) {
                kind = "subagent".into();
                let is_bg_launch = is_background_subagent_output(output.as_deref());
                if is_bg_launch && status == "done" {
                    // 后台子代理启动工具返回不等于任务完成：保持 running 避免侧栏提前标 done。
                    status = "running".into();
                }
                if let Some(ref tc_id) = tool_id {
                    let child_id = guard.ensure_embedded_subagent_conversation(
                        root_conv_id,
                        turn_id,
                        tc_id,
                        &title,
                        command.as_deref(),
                        Some(&status),
                    );
                    if is_bg_launch {
                        guard.mark_embedded_subagent_background(
                            &child_id,
                            extract_background_agent_id(output.as_deref()),
                        );
                    }
                    if let Some(ref out) = output {
                        if !out.trim().is_empty()
                            && !state.scoped_text_seen.contains(tc_id)
                            && !state.chunked_subagents.contains(tc_id)
                        {
                            guard.replace_assistant_text(
                                &child_id,
                                &format!("{turn_id}:{tc_id}"),
                                out,
                            );
                        }
                    }
                    child_conversation_id = Some(child_id);
                }
            } else if !is_scoped && status == "done" {
                let _ = guard.sync_embedded_background_subagents_from_tool(
                    root_conv_id,
                    &title,
                    command.as_deref(),
                    output.as_deref(),
                );
            }

            guard.upsert_tool_step(
                &target_conv_id,
                &target_turn_id,
                ToolStep {
                    id: tool_id,
                    kind,
                    label: title,
                    target,
                    meta: None,
                    command,
                    output,
                    detail: String::new(),
                    status,
                    child_conversation_id,
                    ..Default::default()
                },
            );
            outcome.changed = true;
        }
        "state_updated" => {
            if is_scoped {
                let raw_state = event.get("state").and_then(Value::as_str);
                let stop_reason = event.get("stop_reason").and_then(Value::as_str);
                let error_message = event
                    .get("error_message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(mapped) = map_subagent_state(raw_state, stop_reason, error_message) {
                    let mut parent_step_link: Option<(String, String)> = None;
                    if let Some(c) = guard.conversations.get_mut(&target_conv_id) {
                        if let Some(SubagentOrigin::EmbeddedReadOnly {
                            ref parent_tool_call_id,
                            error_message: ref mut err_slot,
                            ref mut background,
                            ref mut can_cancel,
                            ..
                        }) = c.subagent_origin
                        {
                            if let Some(err) = error_message {
                                *err_slot = Some(err.to_string());
                            } else if mapped == AgentTurnState::Running {
                                *err_slot = None;
                            }
                            if matches!(
                                mapped,
                                AgentTurnState::Completed
                                    | AgentTurnState::Failed
                                    | AgentTurnState::Cancelled
                            ) {
                                *background = false;
                                if can_cancel_override_needed(can_cancel, mapped) {
                                    *can_cancel = false;
                                }
                            }
                            if let (Some(pid), Some(tc)) = (
                                c.parent_conversation_id.clone(),
                                parent_tool_call_id.clone(),
                            ) {
                                parent_step_link = Some((pid, tc));
                            }
                        }
                    }
                    guard.set_turn_state(&target_conv_id, mapped);
                    if let Some((pid, tc)) = parent_step_link {
                        guard.set_latest_tool_step_status(
                            &pid,
                            &tc,
                            turn_state_to_step_status(mapped),
                        );
                    }
                    outcome.changed = true;
                }
            } else if let Some(bg_arr) = event.get("background").and_then(Value::as_array) {
                if !bg_arr.is_empty() {
                    outcome.saw_subagent_activity = true;
                }
                if guard.sync_background_work_snapshot(root_conv_id, bg_arr) {
                    outcome.changed = true;
                }
            }
        }
        "events_truncated" if !is_scoped && !from_session_stream => {
            guard.mark_history_incomplete(root_conv_id, true);
            guard.push_system_notice(
                root_conv_id,
                Some(turn_id),
                SystemNoticeLevel::Warning,
                "后台回合的部分历史已过期，以下输出可能不完整。",
            );
            outcome.changed = true;
        }
        "permission_requested" => {
            if let Some(req_id) = event.get("request_id").and_then(Value::as_str) {
                let summary = event
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Permission requested")
                    .to_string();
                let kind = event.get("kind").and_then(Value::as_str);
                let disallowed = guard.disallowed_tools(&target_conv_id).to_vec();
                if is_tool_disallowed(&disallowed, kind, &summary) {
                    let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                        TurnControlDecision::PermissionResponse {
                            request_id: req_id.to_string(),
                            allow: false,
                            option_id: None,
                            remember: None,
                        },
                    ));
                    guard.push_system_notice(
                        &target_conv_id,
                        Some(&target_turn_id),
                        SystemNoticeLevel::Warning,
                        &format!("已根据当前角色禁用工具策略自动拒绝权限请求：{summary}"),
                    );
                    outcome.changed = true;
                    outcome.should_notify_now = true;
                } else {
                    let options = event
                        .get("options")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|o| {
                                    o.get("name")
                                        .or_else(|| o.get("option_id"))
                                        .and_then(Value::as_str)
                                        .map(str::to_string)
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    guard.push_pending_permission(
                        &target_conv_id,
                        PendingPermission {
                            request_id: req_id.to_string(),
                            conversation_id: target_conv_id.clone(),
                            turn_id: turn_id.to_string(),
                            channel,
                            summary,
                            options,
                        },
                    );
                    let embedded_link = guard.conversations.get(&target_conv_id).and_then(|c| {
                        match (&c.parent_conversation_id, &c.subagent_origin) {
                            (
                                Some(pid),
                                Some(SubagentOrigin::EmbeddedReadOnly {
                                    parent_tool_call_id: Some(ptc),
                                    ..
                                }),
                            ) => Some((pid.clone(), ptc.clone())),
                            _ => None,
                        }
                    });
                    if let Some((pid, ptc)) = embedded_link {
                        guard.set_latest_tool_step_status(&pid, &ptc, "blocked");
                    } else if let Some(ref ptc) = scope_tc_id {
                        guard.set_tool_step_status(root_conv_id, turn_id, ptc, "blocked");
                    } else if let Some((pid, ptc)) = guard.hosted_parent_link(&target_conv_id) {
                        guard.set_latest_tool_step_status(&pid, &ptc, "blocked");
                    }
                    outcome.changed = true;
                }
            }
        }
        "permission_resolved" => {
            if let Some(req_id) = event.get("request_id").and_then(Value::as_str) {
                guard.resolve_permission(&target_conv_id, req_id);
                let still_pending = guard
                    .conversations
                    .get(&target_conv_id)
                    .is_some_and(|c| !c.pending_permissions.is_empty());
                if !still_pending {
                    let embedded_link = guard.conversations.get(&target_conv_id).and_then(|c| {
                        match (&c.parent_conversation_id, &c.subagent_origin) {
                            (
                                Some(pid),
                                Some(SubagentOrigin::EmbeddedReadOnly {
                                    parent_tool_call_id: Some(ptc),
                                    ..
                                }),
                            ) => Some((pid.clone(), ptc.clone())),
                            _ => None,
                        }
                    });
                    if let Some((pid, ptc)) = embedded_link {
                        guard.set_latest_tool_step_status(&pid, &ptc, "running");
                    } else if let Some(ref ptc) = scope_tc_id {
                        guard.set_tool_step_status(root_conv_id, turn_id, ptc, "running");
                    } else if let Some((pid, ptc)) = guard.hosted_parent_link(&target_conv_id) {
                        guard.set_latest_tool_step_status(&pid, &ptc, "running");
                    }
                }
                outcome.changed = true;
            }
        }
        "usage_reported" => {
            let tokens = event
                .get("context_used")
                .and_then(Value::as_u64)
                .or_else(|| {
                    let i = event
                        .get("input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let o = event
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    (i + o > 0).then_some(i + o)
                });
            if let Some(t) = tokens {
                guard.set_context_tokens(&target_conv_id, t);
                outcome.changed = true;
            }
        }
        "warning" => {
            if let Some(msg) = event.get("message").and_then(Value::as_str) {
                log::warn!(
                    "[agent-stream] conv={} turn={} warning: {}",
                    target_conv_id,
                    target_turn_id,
                    msg
                );
                if !msg.trim().is_empty() {
                    guard.push_system_notice(
                        &target_conv_id,
                        Some(&target_turn_id),
                        SystemNoticeLevel::Warning,
                        msg.trim(),
                    );
                    outcome.changed = true;
                }
            }
        }
        "extension_ui_request" => {
            if event.get("method").and_then(Value::as_str) == Some("notify") {
                if let Some(msg) = event
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let level = SystemNoticeLevel::from_str_lossy(
                        event
                            .get("notifyType")
                            .or_else(|| event.get("notify_type"))
                            .and_then(Value::as_str),
                    );
                    guard.push_system_notice(&target_conv_id, Some(&target_turn_id), level, msg);
                    outcome.changed = true;
                }
            }
        }
        "notice" => {
            if let Some(msg) = event
                .get("message")
                .or_else(|| event.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let level = SystemNoticeLevel::from_str_lossy(
                    event
                        .get("severity")
                        .or_else(|| event.get("level"))
                        .or_else(|| event.get("notifyType"))
                        .and_then(Value::as_str),
                );
                guard.push_system_notice(&target_conv_id, Some(&target_turn_id), level, msg);
                outcome.changed = true;
            }
        }
        "turn_completed" if !is_scoped && !from_session_stream => {
            if let Some(started) = state.thinking_started_at.take() {
                guard.set_thinking_duration(
                    root_conv_id,
                    turn_id,
                    started.elapsed().as_millis() as u64,
                );
            }
            let stop_reason = event
                .get("stop_reason")
                .and_then(Value::as_str)
                .unwrap_or("end_turn");
            let final_text = event
                .get("final_text")
                .and_then(Value::as_str)
                .unwrap_or("");
            // 若整轮未收到任何增量文本，用 final_text 补齐
            let has_assistant_text = guard
                .get(root_conv_id)
                .map(|c| {
                    c.messages
                        .iter()
                        .rev()
                        .take_while(|m| m.turn_id.as_deref() == Some(turn_id))
                        .any(|m| m.role == MessageRole::Assistant && !m.content.is_empty())
                })
                .unwrap_or(false);
            if !has_assistant_text && !final_text.is_empty() {
                guard.append_assistant_delta(root_conv_id, turn_id, final_text);
            }
            let final_state = match stop_reason {
                "cancelled" => guard.resolve_turn_cancelled_state(root_conv_id, turn_id),
                "steered" => {
                    guard.converge_embedded_subagents(
                        root_conv_id,
                        turn_id,
                        AgentTurnState::Cancelled,
                    );
                    AgentTurnState::Cancelled
                }
                "failed" | "error" => {
                    guard.converge_embedded_subagents(
                        root_conv_id,
                        turn_id,
                        AgentTurnState::Failed,
                    );
                    AgentTurnState::Failed
                }
                _ => {
                    guard.converge_embedded_subagents(
                        root_conv_id,
                        turn_id,
                        AgentTurnState::Completed,
                    );
                    AgentTurnState::Completed
                }
            };
            guard.set_turn_state(root_conv_id, final_state);
            if let Some((pid, ptc)) = guard.hosted_parent_link(root_conv_id) {
                guard.set_latest_tool_step_status(
                    &pid,
                    &ptc,
                    turn_state_to_step_status(final_state),
                );
            }
            if matches!(
                final_state,
                AgentTurnState::Completed
                    | AgentTurnState::Failed
                    | AgentTurnState::Cancelled
                    | AgentTurnState::Unknown
            ) {
                let (plan, _) = guard.claim_idle_parent_auto_resume(root_conv_id);
                if plan.is_some() {
                    outcome.resume_plan = plan;
                }
            }
            outcome.saw_terminal = true;
            outcome.changed = true;
        }
        _ => {}
    }

    outcome
}

/// 启动后台流消费任务：将 `agent.turn_attach` 下行的 `AgentTurnStreamEnvelope`
/// 实时投影到 `AgentManager`、`LiveSnapshotStore` 与 `on_changed`。
pub fn spawn_turn_stream_consumer(
    conversation_id: String,
    turn_id: String,
    stream: BridgeStream,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    active_streams: ActiveStreamMap,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) {
    spawn_turn_stream_consumer_with_session_streams(
        conversation_id,
        turn_id,
        stream,
        None,
        manager,
        snapshots,
        active_streams,
        None,
        on_changed,
    );
}

/// 启动后台流消费任务（携带可选 `Bridge`，用于在子会话终态时自动唤醒等待中的 `Idle` 父会话）。
#[allow(clippy::too_many_arguments)]
pub fn spawn_turn_stream_consumer_with_bridge(
    conversation_id: String,
    turn_id: String,
    stream: BridgeStream,
    bridge: Option<Arc<dyn Bridge>>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    active_streams: ActiveStreamMap,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) {
    spawn_turn_stream_consumer_with_session_streams(
        conversation_id,
        turn_id,
        stream,
        bridge,
        manager,
        snapshots,
        active_streams,
        None,
        on_changed,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_turn_stream_consumer_with_session_streams(
    conversation_id: String,
    turn_id: String,
    stream: BridgeStream,
    bridge: Option<Arc<dyn Bridge>>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    active_streams: ActiveStreamMap,
    session_streams: Option<SessionStreamMap>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) {
    let (channel, tx, mut rx) = stream.into_split();
    let deduper = session_streams
        .as_ref()
        .map(|sm| sm.deduper_for(&conversation_id));
    {
        let mut guard = manager.lock().unwrap();
        if let Some(old_tx) = active_streams
            .lock()
            .unwrap()
            .insert(conversation_id.clone(), tx.clone())
        {
            let _ = old_tx.send(BridgeStreamOutgoing::Close);
        }
        guard.set_active_turn_and_channel(&conversation_id, Some(turn_id.clone()), Some(channel));
        guard.save_to_disk();
        guard.sync_snapshot(&mut snapshots.lock().unwrap());
    }
    on_changed();

    tokio::spawn(async move {
        let mut last_checkpoint: Option<std::time::Instant> = None;
        let mut last_publish: Option<std::time::Instant> = None;
        let mut pending_save: Option<tokio::task::JoinHandle<()>> = None;
        let mut proj_state = StreamProjectState::new();
        let mut session_attach_requested = false;
        while let Some(frame) = rx.recv().await {
            match frame {
                BridgeStreamFrame::Data(bytes) => {
                    let Ok(env) = serde_json::from_slice::<Value>(&bytes) else {
                        continue;
                    };
                    let event = env.get("event").unwrap_or(&env);
                    let Some(ev_type) = event.get("type").and_then(Value::as_str) else {
                        continue;
                    };
                    let mut disk_snapshot: Option<(PathBuf, Vec<Conversation>)> = None;
                    let saw_terminal;
                    let mut should_notify_now;
                    let saw_subagent_activity;
                    let mut resume_plan: Option<IdleParentResumePlan>;
                    {
                        let mut guard = manager.lock().unwrap();
                        // 重连后同一 turn 甚至可能复用相同的数字通道。
                        if !active_streams
                            .lock()
                            .unwrap()
                            .get(&conversation_id)
                            .is_some_and(|current| current.same_channel(&tx))
                        {
                            return;
                        }
                        let Some(conv) = guard.conversations.get_mut(&conversation_id) else {
                            break;
                        };
                        if conv.active_turn_id.as_deref() != Some(&turn_id)
                            || conv.active_channel != Some(channel)
                        {
                            break;
                        }
                        if let Some(seq) = env.get("seq").and_then(Value::as_u64).filter(|s| *s > 0)
                        {
                            // 仍未决的审批用当前 cursor 重推，不能当作普通重复帧丢弃。
                            if seq < conv.projected_seq
                                || (seq == conv.projected_seq && ev_type != "permission_requested")
                            {
                                continue;
                            }
                            conv.projected_seq = seq;
                        }
                        let outcome = project_stream_envelope(
                            &mut guard,
                            &conversation_id,
                            &turn_id,
                            channel,
                            &tx,
                            &env,
                            false,
                            deduper.as_ref(),
                            &mut proj_state,
                        );
                        saw_terminal = outcome.saw_terminal;
                        should_notify_now = outcome.should_notify_now;
                        saw_subagent_activity = outcome.saw_subagent_activity;

                        resume_plan = outcome.resume_plan;
                        // 高频增量合并落盘，在锁外后台线程写入以避免阻塞 Tokio 工作线程。
                        if !saw_terminal
                            && (ev_type.starts_with("permission_")
                                || last_checkpoint.is_none_or(|t| t.elapsed().as_millis() >= 500))
                        {
                            disk_snapshot = guard.prepare_disk_snapshot();
                            last_checkpoint = Some(std::time::Instant::now());
                        }
                        if outcome.changed {
                            let is_delta = matches!(
                                ev_type,
                                "text_delta" | "thought_delta" | "thinking_delta"
                            );
                            let burst_pending = is_delta
                                && !saw_terminal
                                && !rx.is_empty()
                                && last_publish.is_some_and(|t| t.elapsed().as_millis() < 50);
                            if !burst_pending {
                                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                last_publish = Some(std::time::Instant::now());
                                should_notify_now = true;
                            }
                        }
                    }
                    if let Some((path, items)) = disk_snapshot {
                        // 保证后台落盘严格有序，避免旧检查点覆盖更新后的 conversations.json。
                        if let Some(prev) = pending_save.take() {
                            let _ = prev.await;
                        }
                        let handle = tokio::task::spawn_blocking(move || {
                            write_conversations_snapshot(&path, &items);
                        });
                        if ev_type.starts_with("permission_") {
                            let _ = handle.await;
                        } else {
                            pending_save = Some(handle);
                        }
                    }
                    if saw_subagent_activity && !session_attach_requested {
                        if let (Some(br), Some(sstreams)) =
                            (bridge.as_ref(), session_streams.as_ref())
                        {
                            if !sstreams.is_attached(&conversation_id) {
                                session_attach_requested = true;
                                let cid = conversation_id.clone();
                                let br_clone = Arc::clone(br);
                                let mgr = Arc::clone(&manager);
                                let snaps = Arc::clone(&snapshots);
                                let sm = sstreams.clone();
                                let notify = Arc::clone(&on_changed);
                                tokio::spawn(async move {
                                    let _ = ensure_session_stream(
                                        cid, br_clone, mgr, snaps, sm, notify,
                                    )
                                    .await;
                                });
                            }
                        }
                    }
                    if should_notify_now {
                        on_changed();
                    }
                    if let (Some(plan), Some(br)) = (resume_plan.take(), bridge.as_ref()) {
                        let br = Arc::clone(br);
                        let mgr = Arc::clone(&manager);
                        let snaps = Arc::clone(&snapshots);
                        let streams = Arc::clone(&active_streams);
                        let notify = Arc::clone(&on_changed);
                        tokio::spawn(async move {
                            execute_idle_parent_auto_resume(
                                plan, br, mgr, snaps, streams, notify,
                            )
                            .await;
                        });
                    }
                    if saw_terminal {
                        break;
                    }
                }
                BridgeStreamFrame::Stderr(_) => {}
                BridgeStreamFrame::Closed => break,
            }
        }
        if let Some(prev) = pending_save.take() {
            let _ = prev.await;
        }
        if let Some(ref dedup) = deduper {
            dedup.lock().unwrap().clear_session_pending();
        }
        let mut should_notify = false;
        let post_close_resume: Option<IdleParentResumePlan>;
        {
            let mut guard = manager.lock().unwrap();
            let mut streams = active_streams.lock().unwrap();
            if !streams
                .get(&conversation_id)
                .is_some_and(|current| current.same_channel(&tx))
            {
                return;
            }
            streams.remove(&conversation_id);
            drop(streams);
            if guard.conversations.get(&conversation_id).is_some_and(|c| {
                c.active_turn_id.as_deref() == Some(&turn_id) && c.active_channel == Some(channel)
            }) {
                guard.set_active_turn_and_channel(&conversation_id, None, None);
                if guard
                    .conversations
                    .get(&conversation_id)
                    .is_some_and(|c| c.awaiting_children_resume)
                {
                    guard.set_turn_state(&conversation_id, AgentTurnState::Idle);
                }
                guard.save_to_disk();
                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                should_notify = true;
            }
            let (plan, changed) = guard.claim_idle_parent_auto_resume_for_parent(&conversation_id);
            if changed {
                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                should_notify = true;
            }
            post_close_resume = plan;
        }
        if should_notify {
            on_changed();
        }
        if let (Some(plan), Some(br)) = (post_close_resume, bridge) {
            tokio::spawn(async move {
                execute_idle_parent_auto_resume(
                    plan,
                    br,
                    manager,
                    snapshots,
                    active_streams,
                    on_changed,
                )
                .await;
            });
        }
    });
}

/// 消费持久化 `agent.session_attach` 流：父回合 `idle` 后持续刷新后台子代理对话与权限审批，
/// 断线时按 `session_projected_seq` 自动重连直至会话关闭或无活跃后台任务。
#[allow(clippy::too_many_arguments)]
pub fn spawn_session_stream_consumer(
    conversation_id: String,
    stream: BridgeStream,
    bridge: Option<Arc<dyn Bridge>>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    session_streams: SessionStreamMap,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) {
    let (channel, tx, mut rx) = stream.into_split();
    let deduper = session_streams.deduper_for(&conversation_id);
    if let Some(old_tx) = session_streams.insert_sender(conversation_id.clone(), tx.clone()) {
        let _ = old_tx.send(BridgeStreamOutgoing::Close);
    }
    {
        let mut guard = manager.lock().unwrap();
        if let Some(conv) = guard.conversations.get_mut(&conversation_id) {
            conv.session_channel = Some(channel);
        }
    }

    tokio::spawn(async move {
        let mut last_checkpoint: Option<std::time::Instant> = None;
        let mut last_publish: Option<std::time::Instant> = None;
        let mut pending_save: Option<tokio::task::JoinHandle<()>> = None;
        let mut proj_state = StreamProjectState::new();
        while let Some(frame) = rx.recv().await {
            match frame {
                BridgeStreamFrame::Data(bytes) => {
                    let Ok(env) = serde_json::from_slice::<Value>(&bytes) else {
                        continue;
                    };
                    let event = env.get("event").unwrap_or(&env);
                    let Some(ev_type) = event.get("type").and_then(Value::as_str) else {
                        continue;
                    };
                    let mut disk_snapshot: Option<(PathBuf, Vec<Conversation>)> = None;
                    let mut should_notify_now;
                    {
                        let mut guard = manager.lock().unwrap();
                        if !session_streams.is_current(&conversation_id, &tx) {
                            return;
                        }
                        let Some(conv) = guard.conversations.get_mut(&conversation_id) else {
                            break;
                        };
                        if let Some(seq) = env.get("seq").and_then(Value::as_u64).filter(|s| *s > 0)
                        {
                            if seq < conv.session_projected_seq
                                || (seq == conv.session_projected_seq
                                    && ev_type != "permission_requested")
                            {
                                continue;
                            }
                            conv.session_projected_seq = seq;
                        }
                        let turn_id = conv
                            .active_turn_id
                            .clone()
                            .unwrap_or_else(|| "session".to_string());
                        let outcome = project_stream_envelope(
                            &mut guard,
                            &conversation_id,
                            &turn_id,
                            channel,
                            &tx,
                            &env,
                            true,
                            Some(&deduper),
                            &mut proj_state,
                        );
                        should_notify_now = outcome.should_notify_now;
                        if ev_type.starts_with("permission_")
                            || last_checkpoint.is_none_or(|t| t.elapsed().as_millis() >= 500)
                        {
                            disk_snapshot = guard.prepare_disk_snapshot();
                            last_checkpoint = Some(std::time::Instant::now());
                        }
                        if outcome.changed {
                            let is_delta = matches!(
                                ev_type,
                                "text_delta" | "thought_delta" | "thinking_delta"
                            );
                            let burst_pending = is_delta
                                && !rx.is_empty()
                                && last_publish.is_some_and(|t| t.elapsed().as_millis() < 50);
                            if !burst_pending {
                                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                last_publish = Some(std::time::Instant::now());
                                should_notify_now = true;
                            }
                        }
                    }
                    if let Some((path, items)) = disk_snapshot {
                        if let Some(prev) = pending_save.take() {
                            let _ = prev.await;
                        }
                        let handle = tokio::task::spawn_blocking(move || {
                            write_conversations_snapshot(&path, &items);
                        });
                        if ev_type.starts_with("permission_") {
                            let _ = handle.await;
                        } else {
                            pending_save = Some(handle);
                        }
                    }
                    if should_notify_now {
                        on_changed();
                    }
                }
                BridgeStreamFrame::Stderr(_) => {}
                BridgeStreamFrame::Closed => break,
            }
        }
        if let Some(prev) = pending_save.take() {
            let _ = prev.await;
        }
        if !session_streams.remove_if_same(&conversation_id, &tx) {
            return;
        }
        let reconnect_target = {
            let mut guard = manager.lock().unwrap();
            if let Some(conv) = guard.conversations.get_mut(&conversation_id) {
                if conv.session_channel == Some(channel) {
                    conv.session_channel = None;
                }
            }
            guard.save_to_disk();
            guard.sync_snapshot(&mut snapshots.lock().unwrap());
            let should_reconnect = !session_streams.is_closed(&conversation_id)
                && guard.has_active_embedded_subagents(&conversation_id);
            if should_reconnect {
                guard.conversations.get(&conversation_id).and_then(|c| {
                    c.backend_session_id
                        .clone()
                        .map(|sid| (sid, c.session_projected_seq))
                })
            } else {
                None
            }
        };
        on_changed();

        if let (Some(br), Some((backend_sid, after_seq))) = (bridge, reconnect_target) {
            for delay_ms in [500u64, 1500, 3000] {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                if session_streams.is_closed(&conversation_id)
                    || session_streams.is_attached(&conversation_id)
                {
                    return;
                }
                let still_needed = {
                    let guard = manager.lock().unwrap();
                    guard.conversations.contains_key(&conversation_id)
                        && guard.has_active_embedded_subagents(&conversation_id)
                };
                if !still_needed {
                    return;
                }
                let mut params = json!({ "session_id": backend_sid });
                if after_seq > 0 {
                    params["after_seq"] = json!(after_seq);
                }
                match br.open_stream("agent.session_attach", params).await {
                    Ok(next_stream) => {
                        spawn_session_stream_consumer(
                            conversation_id,
                            next_stream,
                            Some(br),
                            manager,
                            snapshots,
                            session_streams,
                            on_changed,
                        );
                        return;
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        if msg.contains("not found") || msg.contains("no active session stream") {
                            return;
                        }
                    }
                }
            }
        }
    });
}

/// 为已绑定 `backend_session_id` 的活跃根会话按需挂载 `agent.session_attach` 长流（幂等）。
#[allow(clippy::too_many_arguments)]
pub async fn ensure_session_stream(
    conversation_id: String,
    bridge: Arc<dyn Bridge>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    session_streams: SessionStreamMap,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) -> bool {
    let (root_id, backend_sid, after_seq) = {
        let guard = manager.lock().unwrap();
        let root_id = guard.embedded_root_conversation_id(&conversation_id);
        if session_streams.is_attached(&root_id) || session_streams.is_closed(&root_id) {
            return false;
        }
        let Some(conv) = guard.conversations.get(&root_id) else {
            return false;
        };
        let Some(sid) = conv.backend_session_id.clone() else {
            return false;
        };
        (root_id, sid, conv.session_projected_seq)
    };
    let mut params = json!({ "session_id": backend_sid });
    if after_seq > 0 {
        params["after_seq"] = json!(after_seq);
    }
    match bridge.open_stream("agent.session_attach", params).await {
        Ok(stream) => {
            spawn_session_stream_consumer(
                root_id,
                stream,
                Some(bridge),
                manager,
                snapshots,
                session_streams,
                on_changed,
            );
            true
        }
        Err(err) => {
            log::debug!("[agent-session-attach] conv={root_id} skipped: {err}");
            false
        }
    }
}

/// 后台异步执行 `Idle` 父会话的自动唤醒：
/// - 对本地尚未拉取到终态文本的子会话，尽力只读查询 `agent.turn_get` 补齐摘要/错误；
/// - 汇总所有托管子任务终态后发送一轮 `agent.turn_start` 并挂载 `agent.turn_attach`；
/// - 若唤醒或挂载失败，安全回退父会话到 `AgentTurnState::Idle` 并记录告警。
pub async fn execute_idle_parent_auto_resume(
    mut plan: IdleParentResumePlan,
    bridge: Arc<dyn Bridge>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    active_streams: ActiveStreamMap,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) {
    for child in &mut plan.children {
        if child.text_excerpt.is_some() {
            continue;
        }
        let (Some(sid), Some(tid)) = (
            child.backend_session_id.as_deref(),
            child.active_turn_id.as_deref(),
        ) else {
            continue;
        };
        if let Ok(info) = bridge
            .rpc("agent.turn_get", json!({ "session_id": sid, "turn_id": tid }))
            .await
        {
            if let Some(text) = info
                .get("final_text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                child.text_excerpt = Some(truncate_resume_excerpt(text, 500));
            } else if let Some(err) = info
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                child.text_excerpt = Some(truncate_resume_excerpt(err, 300));
            }
        }
    }

    let mut prompt = String::from(
        "[系统自动唤醒] 你上一轮回合因被动中断（如单回合超时）转入待命，现在所有后台托管子任务均已结束。请基于以下子任务终态，结合只读检查（git status / diff / 必要测试或核查）完成验收与最终总结，不要重复派发已完成的子任务。\n\n子任务结果汇总：",
    );
    for (idx, child) in plan.children.iter().enumerate() {
        let state_str = match child.state {
            AgentTurnState::Completed => "completed",
            AgentTurnState::Cancelled => "cancelled",
            AgentTurnState::Failed => "failed",
            AgentTurnState::Unknown => "unknown",
            AgentTurnState::Idle => "idle",
            AgentTurnState::Running => "running",
            AgentTurnState::WaitingPermission => "waiting_permission",
        };
        prompt.push_str(&format!(
            "\n{}. [{}] {}（session={}，state={}）",
            idx + 1,
            child.role_label,
            child.title,
            child
                .backend_session_id
                .as_deref()
                .unwrap_or(child.conversation_id.as_str()),
            state_str
        ));
        if let Some(excerpt) = child.text_excerpt.as_deref() {
            prompt.push_str(&format!("\n   摘要：{excerpt}"));
        }
    }

    let mut start_params = json!({
        "session_id": plan.backend_session_id,
        "text": prompt,
    });
    if let Some(access) = plan.turn_access.as_deref() {
        start_params["access"] = json!(access);
    }
    if let Some(model) = plan.model.as_deref().filter(|s| !s.trim().is_empty()) {
        start_params["model"] = json!(model);
    }
    if let Some(effort) = plan.effort.as_deref().filter(|s| !s.trim().is_empty()) {
        start_params["effort"] = json!(effort);
    }

    let start_res = bridge.rpc("agent.turn_start", start_params).await;
    let new_turn_id = match start_res {
        Ok(val) => val
            .get("turn_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        Err(err) => {
            log::warn!(
                "[agent-auto-resume] conv={} turn_start 失败: {err}",
                plan.parent_conversation_id
            );
            let mut guard = manager.lock().unwrap();
            guard.set_turn_state(&plan.parent_conversation_id, AgentTurnState::Idle);
            guard.push_system_notice(
                &plan.parent_conversation_id,
                None,
                SystemNoticeLevel::Warning,
                &format!("后台子任务已全部结束，但自动唤醒失败（{err}）；请手动发送消息继续验收。"),
            );
            guard.save_to_disk();
            guard.sync_snapshot(&mut snapshots.lock().unwrap());
            drop(guard);
            on_changed();
            return;
        }
    };

    let Some(new_turn_id) = new_turn_id else {
        let mut guard = manager.lock().unwrap();
        guard.set_turn_state(&plan.parent_conversation_id, AgentTurnState::Idle);
        guard.push_system_notice(
            &plan.parent_conversation_id,
            None,
            SystemNoticeLevel::Warning,
            "后台子任务已全部结束，但自动唤醒未返回有效 turn_id；请手动发送消息继续验收。",
        );
        guard.save_to_disk();
        guard.sync_snapshot(&mut snapshots.lock().unwrap());
        drop(guard);
        on_changed();
        return;
    };

    // 若会话关联了 subagent MCP 上下文文件，同步更新 parent_turn_id 以便后续派发继续挂接当前回合。
    if let Some(ctx_path) = plan.subagent_ctx_path.as_ref()
        && let Ok(raw) = std::fs::read_to_string(ctx_path)
        && let Ok(mut ctx_val) = serde_json::from_str::<Value>(&raw)
        && let Some(obj) = ctx_val.as_object_mut()
    {
        obj.insert("parent_turn_id".to_string(), json!(new_turn_id));
        if let Ok(bytes) = serde_json::to_vec_pretty(&ctx_val) {
            let _ = write_atomic(ctx_path, &bytes);
        }
    }

    match bridge
        .open_stream(
            "agent.turn_attach",
            json!({
                "session_id": plan.backend_session_id,
                "turn_id": new_turn_id,
            }),
        )
        .await
    {
        Ok(stream) => {
            spawn_turn_stream_consumer_with_bridge(
                plan.parent_conversation_id,
                new_turn_id,
                stream,
                Some(bridge),
                manager,
                snapshots,
                active_streams,
                on_changed,
            );
        }
        Err(err) => {
            log::warn!(
                "[agent-auto-resume] conv={} turn={} attach 失败: {err}",
                plan.parent_conversation_id,
                new_turn_id
            );
            let mut guard = manager.lock().unwrap();
            if let Some(conv) = guard.conversations.get_mut(&plan.parent_conversation_id) {
                conv.active_turn_id = Some(new_turn_id);
            }
            guard.push_system_notice(
                &plan.parent_conversation_id,
                None,
                SystemNoticeLevel::Warning,
                &format!("自动唤醒已发出但挂载输出流失败（{err}）；稍后重连或刷新可查看结果。"),
            );
            guard.save_to_disk();
            guard.sync_snapshot(&mut snapshots.lock().unwrap());
            drop(guard);
            on_changed();
        }
    }
}

/// 懒挂载指定会话的 `agent.turn_attach` 流（点击子会话、待审批唤醒或终态补拉复用）。
/// 若 Worker 端已淘汰日志（`evicted` 或挂载失败），标记 `history_incomplete` 并从父 `ToolStep.output` 回填兜底文本。
pub async fn lazy_attach_conversation(
    conversation_id: String,
    bridge: Arc<dyn Bridge>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    active_streams: ActiveStreamMap,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) -> bool {
    let attach_target = {
        let guard = manager.lock().unwrap();
        let Some(conv) = guard.get(&conversation_id) else {
            return false;
        };
        if conv.active_channel.is_some() {
            return false;
        }
        let (Some(sid), Some(tid)) = (conv.backend_session_id, conv.active_turn_id) else {
            return false;
        };
        (sid, tid, conv.projected_seq)
    };
    let (session_id, turn_id, after_seq) = attach_target;

    if let Ok(turn_info) = bridge
        .rpc(
            "agent.turn_get",
            json!({ "session_id": session_id, "turn_id": turn_id }),
        )
        .await
    {
        if turn_info.get("evicted").and_then(Value::as_bool) == Some(true) {
            backfill_evicted_hosted_subagent(
                &conversation_id,
                &turn_id,
                &manager,
                &snapshots,
                &on_changed,
            );
            return false;
        }
    }

    match bridge
        .open_stream(
            "agent.turn_attach",
            json!({
                "session_id": session_id,
                "turn_id": turn_id,
                "after_seq": after_seq,
            }),
        )
        .await
    {
        Ok(stream) => {
            spawn_turn_stream_consumer_with_bridge(
                conversation_id,
                turn_id,
                stream,
                Some(bridge),
                manager,
                snapshots,
                active_streams,
                on_changed,
            );
            true
        }
        Err(err) => {
            log::warn!(
                "[agent-lazy-attach] conv={} turn={} attach 失败，降级兜底: {err}",
                conversation_id,
                turn_id
            );
            backfill_evicted_hosted_subagent(
                &conversation_id,
                &turn_id,
                &manager,
                &snapshots,
                &on_changed,
            );
            false
        }
    }
}

fn backfill_evicted_hosted_subagent(
    conversation_id: &str,
    turn_id: &str,
    manager: &Arc<Mutex<AgentManager>>,
    snapshots: &Arc<Mutex<LiveSnapshotStore>>,
    on_changed: &Arc<dyn Fn() + Send + Sync>,
) {
    {
        let mut guard = manager.lock().unwrap();
        let has_text = guard.get(conversation_id).is_some_and(|c| {
            c.messages
                .iter()
                .any(|m| m.role == MessageRole::Assistant && !m.content.trim().is_empty())
        });
        guard.mark_history_incomplete(conversation_id, true);
        if !has_text {
            if let Some((pid, ptc)) = guard.hosted_parent_link(conversation_id) {
                if let Some(fallback) = guard.parent_tool_step_output(&pid, &ptc) {
                    guard.append_assistant_delta(conversation_id, turn_id, &fallback);
                }
            }
        }
        guard.save_to_disk();
        guard.sync_snapshot(&mut snapshots.lock().unwrap());
    }
    on_changed();
}

/// 串行终态补拉队列（并发度 = 1）：在 Worker 保留窗口过期前拉齐未挂载托管子会话的完整历史并落盘。
#[derive(Clone)]
pub struct TerminalCatchupQueue {
    tx: mpsc::UnboundedSender<String>,
    queued: Arc<Mutex<std::collections::HashSet<String>>>,
}

impl TerminalCatchupQueue {
    pub fn spawn(
        bridge: Arc<dyn Bridge>,
        manager: Arc<Mutex<AgentManager>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        active_streams: ActiveStreamMap,
        on_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let queued = Arc::new(Mutex::new(std::collections::HashSet::new()));
        let queued_worker = Arc::clone(&queued);
        tokio::spawn(async move {
            while let Some(conv_id) = rx.recv().await {
                let attached = lazy_attach_conversation(
                    conv_id.clone(),
                    Arc::clone(&bridge),
                    Arc::clone(&manager),
                    Arc::clone(&snapshots),
                    Arc::clone(&active_streams),
                    Arc::clone(&on_changed),
                )
                .await;
                if attached {
                    // 等待该终态流排空释放通道后再处理下一条，严格维持串行并发度 = 1。
                    for _ in 0..200 {
                        let still_open = manager
                            .lock()
                            .unwrap()
                            .get(&conv_id)
                            .is_some_and(|c| c.active_channel.is_some());
                        if !still_open {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                }
                queued_worker.lock().unwrap().remove(&conv_id);
            }
        });
        Self { tx, queued }
    }

    pub fn enqueue(&self, conversation_id: String) {
        let mut set = self.queued.lock().unwrap();
        if set.insert(conversation_id.clone()) {
            let _ = self.tx.send(conversation_id);
        }
    }
}

/// 消费 Bridge 广播的 `AgentSessionChanged` / `AgentTurnUpdated`：
/// - 零通道开销刷新托管子会话树与状态；
/// - 收到 `WaitingPermission` 时立即触发懒挂载以便用户审批；
/// - 收到托管子会话终态时入队串行终态补拉队列。
#[allow(clippy::too_many_arguments)]
pub fn handle_hosted_domain_event(
    event: &crate::bridge::DomainEvent,
    bridge: Option<Arc<dyn Bridge>>,
    manager: &Arc<Mutex<AgentManager>>,
    snapshots: &Arc<Mutex<LiveSnapshotStore>>,
    active_streams: &ActiveStreamMap,
    catchup: Option<&TerminalCatchupQueue>,
    on_changed: &Arc<dyn Fn() + Send + Sync>,
) -> bool {
    match event {
        crate::bridge::DomainEvent::AgentSessionChanged {
            machine_id,
            session_id,
            profile_id,
            parent_session_id: Some(parent_sid),
            parent_tool_call_id,
            role_label,
            ..
        } => {
            let mut guard = manager.lock().unwrap();
            let Some(parent_conv_id) = guard.find_by_backend_session_id(parent_sid) else {
                return false;
            };
            guard.ensure_hosted_subagent_conversation(
                &parent_conv_id,
                session_id,
                None,
                parent_tool_call_id.as_deref(),
                role_label.as_deref(),
                Some(machine_id.as_str()),
                Some(profile_id.as_str()),
            );
            guard.save_to_disk();
            guard.sync_snapshot(&mut snapshots.lock().unwrap());
            drop(guard);
            on_changed();
            true
        }
        crate::bridge::DomainEvent::AgentTurnUpdated {
            conversation_id: session_id,
            turn_id,
            state,
            parent_session_id,
            delta,
        } => {
            let (target_conv, is_hosted, needs_wake_attach, needs_terminal_catchup, resume_plan) =
                {
                    let mut guard = manager.lock().unwrap();
                    let target_conv = match guard.find_by_backend_session_id(session_id) {
                        Some(id) => id,
                        None => {
                            if let Some(parent_sid) = parent_session_id.as_deref() {
                                if let Some(parent_conv_id) =
                                    guard.find_by_backend_session_id(parent_sid)
                                {
                                    guard.ensure_hosted_subagent_conversation(
                                        &parent_conv_id,
                                        session_id,
                                        Some(turn_id),
                                        None,
                                        None,
                                        None,
                                        None,
                                    )
                                } else {
                                    session_id.clone()
                                }
                            } else {
                                session_id.clone()
                            }
                        }
                    };
                    // 有专属流时以带 seq 的流为准；同时忽略过期旧 Turn 的迟到状态事件。
                    if guard.get(&target_conv).is_some_and(|c| {
                        c.active_channel.is_some()
                            || (c
                                .active_turn_id
                                .as_deref()
                                .is_some_and(|cur| cur != turn_id)
                                && !matches!(
                                    c.subagent_origin,
                                    Some(SubagentOrigin::Hosted { .. })
                                ))
                    }) {
                        return false;
                    }
                    let is_hosted = guard.get(&target_conv).is_some_and(|c| {
                        matches!(c.subagent_origin, Some(SubagentOrigin::Hosted { .. }))
                    });
                    if is_hosted {
                        if let Some(c) = guard.conversations.get_mut(&target_conv) {
                            if c.active_turn_id.as_deref() != Some(turn_id.as_str()) {
                                c.active_turn_id = Some(turn_id.clone());
                                c.projected_seq = 0;
                            }
                        }
                    }
                    if let Some(chunk) = delta {
                        guard.append_assistant_delta(&target_conv, turn_id, chunk);
                    }
                    let resolved_state = match state {
                        AgentTurnState::Cancelled => {
                            guard.resolve_turn_cancelled_state(&target_conv, turn_id)
                        }
                        AgentTurnState::Completed
                        | AgentTurnState::Failed
                        | AgentTurnState::Unknown => {
                            guard.converge_embedded_subagents(&target_conv, turn_id, *state);
                            *state
                        }
                        AgentTurnState::Idle
                        | AgentTurnState::Running
                        | AgentTurnState::WaitingPermission => *state,
                    };
                    if is_hosted {
                        if let Some((pid, ptc)) = guard.hosted_parent_link(&target_conv) {
                            guard.set_latest_tool_step_status(
                                &pid,
                                &ptc,
                                turn_state_to_step_status(resolved_state),
                            );
                        }
                    }
                    guard.set_turn_state(&target_conv, resolved_state);
                    let resume_plan = if matches!(
                        resolved_state,
                        AgentTurnState::Completed
                            | AgentTurnState::Failed
                            | AgentTurnState::Cancelled
                            | AgentTurnState::Unknown
                    ) {
                        guard.claim_idle_parent_auto_resume(&target_conv).0
                    } else {
                        None
                    };
                    guard.sync_snapshot(&mut snapshots.lock().unwrap());
                    let wake_perm =
                        is_hosted && resolved_state == AgentTurnState::WaitingPermission;
                    let term_catchup = is_hosted
                        && matches!(
                            resolved_state,
                            AgentTurnState::Idle
                                | AgentTurnState::Completed
                                | AgentTurnState::Failed
                                | AgentTurnState::Cancelled
                        );
                    if term_catchup {
                        guard.save_to_disk();
                    }
                    (target_conv, is_hosted, wake_perm, term_catchup, resume_plan)
                };
            on_changed();

            if let (Some(plan), Some(br)) = (resume_plan, bridge.as_ref()) {
                let br = Arc::clone(br);
                let mgr = Arc::clone(manager);
                let snaps = Arc::clone(snapshots);
                let streams = Arc::clone(active_streams);
                let notify = Arc::clone(on_changed);
                tokio::spawn(async move {
                    execute_idle_parent_auto_resume(plan, br, mgr, snaps, streams, notify).await;
                });
            }

            if needs_wake_attach {
                if let Some(br) = bridge {
                    let mgr = Arc::clone(manager);
                    let snaps = Arc::clone(snapshots);
                    let streams = Arc::clone(active_streams);
                    let notify = Arc::clone(on_changed);
                    tokio::spawn(async move {
                        let _ = lazy_attach_conversation(
                            target_conv,
                            br,
                            mgr,
                            snaps,
                            streams,
                            notify,
                        )
                        .await;
                    });
                }
            } else if needs_terminal_catchup {
                if let Some(q) = catchup {
                    q.enqueue(target_conv);
                } else if let Some(br) = bridge {
                    let mgr = Arc::clone(manager);
                    let snaps = Arc::clone(snapshots);
                    let streams = Arc::clone(active_streams);
                    let notify = Arc::clone(on_changed);
                    tokio::spawn(async move {
                        let _ = lazy_attach_conversation(
                            target_conv,
                            br,
                            mgr,
                            snaps,
                            streams,
                            notify,
                        )
                        .await;
                    });
                }
            }
            let _ = is_hosted;
            true
        }
        _ => false,
    }
}

pub struct AgentModule {
    manager: Arc<Mutex<AgentManager>>,
    projects: Arc<Mutex<ProjectStore>>,
    bots: Arc<Mutex<BotStore>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    bridge: Option<Arc<dyn Bridge>>,
    active_streams: ActiveStreamMap,
    session_streams: SessionStreamMap,
    memory: Option<Arc<crate::memory::MemoryStore>>,
    model_families: Option<Arc<Mutex<crate::model_families::ModelFamilyStore>>>,
    model_catalog: Option<Arc<Mutex<crate::model_families::ModelCatalogStore>>>,
    trust: Option<Arc<Mutex<crate::trust::ProjectTrustStore>>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
    /// 用户附件落盘根目录（默认 `<state_dir>/attachments`，测试可覆盖）。
    attachments_root: Option<PathBuf>,
}

impl AgentModule {
    pub fn new(
        manager: Arc<Mutex<AgentManager>>,
        projects: Arc<Mutex<ProjectStore>>,
        bots: Arc<Mutex<BotStore>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        bridge: Option<Arc<dyn Bridge>>,
        on_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self::new_with_streams(
            manager,
            projects,
            bots,
            snapshots,
            bridge,
            Arc::new(Mutex::new(HashMap::new())),
            on_changed,
        )
    }

    pub fn new_with_streams(
        manager: Arc<Mutex<AgentManager>>,
        projects: Arc<Mutex<ProjectStore>>,
        bots: Arc<Mutex<BotStore>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        bridge: Option<Arc<dyn Bridge>>,
        active_streams: ActiveStreamMap,
        on_changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            manager,
            projects,
            bots,
            snapshots,
            bridge,
            active_streams,
            session_streams: SessionStreamMap::new(),
            memory: None,
            model_families: None,
            model_catalog: None,
            trust: None,
            on_changed,
            attachments_root: None,
        }
    }

    pub fn with_session_streams(mut self, session_streams: SessionStreamMap) -> Self {
        self.session_streams = session_streams;
        self
    }

    pub fn with_memory(mut self, memory: Arc<crate::memory::MemoryStore>) -> Self {
        self.memory = Some(memory);
        self
    }

    pub fn with_model_families(
        mut self,
        model_families: Arc<Mutex<crate::model_families::ModelFamilyStore>>,
        model_catalog: Arc<Mutex<crate::model_families::ModelCatalogStore>>,
        trust: Arc<Mutex<crate::trust::ProjectTrustStore>>,
    ) -> Self {
        self.model_families = Some(model_families);
        self.model_catalog = Some(model_catalog);
        self.trust = Some(trust);
        self
    }

    /// 覆盖用户附件落盘根目录（默认 `<state_dir>/attachments`）。
    pub fn with_attachments_root(mut self, root: PathBuf) -> Self {
        self.attachments_root = Some(root);
        self
    }
}

impl HostModule for AgentModule {
    fn name(&self) -> &'static str {
        "agent"
    }

    fn register(&self, reg: &mut HostRegistry) {
        // 1. v1.agent.history
        {
            let manager = Arc::clone(&self.manager);
            reg.register_method(
                host_methods::AGENT_HISTORY,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    Box::pin(async move {
                        let guard = manager.lock().unwrap();
                        if let Some(id) = payload["conversationId"].as_str() {
                            Ok(json!(
                                guard.get(id).unwrap_or_else(|| Conversation::new(id))
                            ))
                        } else {
                            Ok(json!(guard.sessions()))
                        }
                    })
                }),
            );
        }

        // 2. v1.agent.active.get
        {
            let manager = Arc::clone(&self.manager);
            reg.register_method(
                host_methods::AGENT_ACTIVE_GET,
                Arc::new(move |_| {
                    let manager = Arc::clone(&manager);
                    Box::pin(async move {
                        let guard = manager.lock().unwrap();
                        Ok(guard.active_state_json())
                    })
                }),
            );
        }

        // 3. v1.agent.active.set
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let active_streams = Arc::clone(&self.active_streams);
            let session_streams = self.session_streams.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_ACTIVE_SET,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let active_streams = Arc::clone(&active_streams);
                    let session_streams = session_streams.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"].as_str();
                        let project_id = payload["projectId"].as_str().map(str::to_string);
                        let scope = payload
                            .get("scope")
                            .and_then(|v| v.as_str())
                            .and_then(SessionScope::parse);
                        let (state, lazy_target, session_attach_root) = {
                            let mut guard = manager.lock().unwrap();
                            guard.select_session_with_scope(conversation_id, project_id, scope);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            let active_id = guard.active_conversation_id().to_string();
                            // 点击未挂载的 A 类托管子会话时按需触发懒挂载。
                            let should_attach = guard.get(&active_id).is_some_and(|c| {
                                matches!(c.subagent_origin, Some(SubagentOrigin::Hosted { .. }))
                                    && c.active_channel.is_none()
                                    && c.backend_session_id.is_some()
                                    && c.active_turn_id.is_some()
                                    && (matches!(
                                        c.turn_state,
                                        Some(
                                            AgentTurnState::Running
                                                | AgentTurnState::WaitingPermission
                                        )
                                    ) || c.projected_seq == 0)
                            });
                            let root_id = guard.embedded_root_conversation_id(&active_id);
                            let need_session_attach = !session_streams.is_attached(&root_id)
                                && guard.conversations.get(&root_id).is_some_and(|r| {
                                    r.backend_session_id.is_some()
                                        && (active_id != root_id
                                            || guard.has_active_embedded_subagents(&root_id))
                                });
                            (
                                guard.active_state_json(),
                                should_attach.then_some(active_id),
                                need_session_attach.then_some(root_id),
                            )
                        };
                        on_changed();
                        if let (Some(cid), Some(br)) = (lazy_target, bridge.clone()) {
                            let mgr = Arc::clone(&manager);
                            let snaps = Arc::clone(&snapshots);
                            let streams = Arc::clone(&active_streams);
                            let notify = Arc::clone(&on_changed);
                            tokio::spawn(async move {
                                let _ = lazy_attach_conversation(
                                    cid, br, mgr, snaps, streams, notify,
                                )
                                .await;
                            });
                        }
                        if let (Some(root_id), Some(br)) = (session_attach_root, bridge) {
                            let mgr = Arc::clone(&manager);
                            let snaps = Arc::clone(&snapshots);
                            let sstreams = session_streams.clone();
                            let notify = Arc::clone(&on_changed);
                            tokio::spawn(async move {
                                let _ = ensure_session_stream(
                                    root_id, br, mgr, snaps, sstreams, notify,
                                )
                                .await;
                            });
                        }
                        Ok(state)
                    })
                }),
            );
        }

        // 3.5 v1.agent.update（重命名会话、切换 Manual/Auto 权限模式、更新绑定项目/分支/模型家族）
        {
            let manager = Arc::clone(&self.manager);
            let projects = Arc::clone(&self.projects);
            let snapshots = Arc::clone(&self.snapshots);
            let model_families = self.model_families.clone();
            let trust = self.trust.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_UPDATE,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let projects = Arc::clone(&projects);
                    let snapshots = Arc::clone(&snapshots);
                    let model_families = model_families.clone();
                    let trust = trust.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let title = payload
                            .get("title")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        let permission_mode = payload
                            .get("permissionMode")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        let project_id = payload.get("projectId").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let bot_tag = payload.get("botTag").map(|v| {
                            v.as_str()
                                .map(|s| s.trim().trim_start_matches('@'))
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let model = payload.get("model").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let effort = payload.get("effort").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let mut model_family = payload.get("modelFamily").map(|v| {
                            v.as_str()
                                .map(|s| s.trim().to_ascii_lowercase())
                                .filter(|s| !s.is_empty())
                        });
                        let pinned_model = payload.get("pinnedModel").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let mut effort_override = payload.get("effortOverride").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let branch = payload
                            .get("branch")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        let machine_id = payload.get("machineId").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let mut profile_id = payload.get("profileId").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let cwd = payload.get("cwd").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let parent_conversation_id = payload.get("parentConversationId").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let role_label = payload.get("roleLabel").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let concluded = payload.get("concluded").and_then(|v| v.as_bool());
                        let scope = payload.get("scope").and_then(|v| {
                            if v.is_null() {
                                Some(None)
                            } else {
                                v.as_str().and_then(SessionScope::parse).map(Some)
                            }
                        });

                        // Profile <-> Family 双向联动：
                        // 1) 选择指定了固定 `spec.profile` 的家族时，同步切换会话 `profile_id` 并清空 `effort_override`；
                        // 2) 手动切换 `profileId` 时，若当前会话家族绑定了不同的 `spec.profile`，清空 `model_family` 回落到新 profile 的 `default`。
                        if let Some(ref mf_store) = model_families {
                            let existing_conv = manager.lock().unwrap().get(&conversation_id);
                            let eff_pid = project_id
                                .as_ref()
                                .and_then(|p| p.clone())
                                .or_else(|| existing_conv.as_ref().and_then(|c| c.project_id.clone()));
                            let eff_cwd = cwd
                                .as_ref()
                                .and_then(|c| c.clone())
                                .or_else(|| existing_conv.as_ref().and_then(|c| c.cwd.clone()))
                                .or_else(|| {
                                    eff_pid
                                        .as_deref()
                                        .and_then(|id| projects.lock().unwrap().get(id))
                                        .and_then(|p| p.workspace_path)
                                });
                            let eff_machine = machine_id
                                .as_ref()
                                .and_then(|m| m.clone())
                                .or_else(|| existing_conv.as_ref().and_then(|c| c.machine_id.clone()));
                            let is_remote = eff_machine
                                .as_deref()
                                .is_some_and(|m| !m.is_empty() && m != "local");
                            let trust_guard = trust.as_ref().map(|t| t.lock().unwrap());
                            let merged = mf_store.lock().unwrap().merged_families(
                                eff_cwd.as_deref().map(Path::new),
                                None,
                                is_remote,
                                trust_guard.as_deref(),
                            );
                            drop(trust_guard);

                            if let Some(Some(ref fid)) = model_family {
                                if profile_id.is_none()
                                    && let Some((spec, _)) = merged.get(fid)
                                    && let Some(ref target_prof) = spec.profile
                                {
                                    profile_id = Some(Some(target_prof.clone()));
                                }
                                if effort_override.is_none() {
                                    effort_override = Some(None);
                                }
                            } else if let Some(ref next_prof) = profile_id
                                && model_family.is_none()
                                && let Some(ref cur_fid) =
                                    existing_conv.as_ref().and_then(|c| c.model_family.clone())
                                && let Some((spec, _)) = merged.get(cur_fid)
                                && let Some(ref bound_prof) = spec.profile
                                && next_prof.as_deref() != Some(bound_prof.as_str())
                            {
                                model_family = Some(None);
                            }
                        }

                        let (conv, state) = {
                            let mut guard = manager.lock().unwrap();
                            let mut conv = guard.update_metadata(
                                &conversation_id,
                                title,
                                permission_mode,
                                project_id,
                                bot_tag,
                                model,
                                effort,
                                branch,
                                machine_id,
                                profile_id,
                                cwd,
                            );
                            if model_family.is_some()
                                || pinned_model.is_some()
                                || effort_override.is_some()
                            {
                                conv = guard.update_model_selection(
                                    &conversation_id,
                                    model_family,
                                    pinned_model,
                                    effort_override,
                                );
                            }
                            if parent_conversation_id.is_some()
                                || role_label.is_some()
                                || concluded.is_some()
                            {
                                conv = guard.update_studio_fields(
                                    &conversation_id,
                                    parent_conversation_id,
                                    role_label,
                                    concluded,
                                );
                            }
                            if let Some(s) = scope {
                                conv = guard.set_session_scope(&conversation_id, s);
                            }
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            (conv, guard.active_state_json())
                        };
                        on_changed();
                        Ok(json!({
                            "conversation": conv,
                            "sessions": state["sessions"],
                        }))
                    })
                }),
            );
        }

        // 4. v1.activity.list（跨会话活动时间流只读投影）
        {
            let manager = Arc::clone(&self.manager);
            let projects = Arc::clone(&self.projects);
            reg.register_method(
                host_methods::ACTIVITY_LIST,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let projects = Arc::clone(&projects);
                    Box::pin(async move {
                        let filter = payload.get("filter").and_then(|v| v.as_str());
                        let since_ms = payload
                            .get("sinceMs")
                            .or_else(|| payload.get("since_ms"))
                            .and_then(|v| v.as_u64());
                        let limit = payload
                            .get("limit")
                            .and_then(|v| v.as_u64())
                            .map(|n| n as usize)
                            .unwrap_or(100);
                        let proj_map: HashMap<String, String> = projects
                            .lock()
                            .unwrap()
                            .list()
                            .into_iter()
                            .map(|p| (p.id, p.name))
                            .collect();
                        let scope = payload
                            .get("scope")
                            .and_then(|v| v.as_str())
                            .and_then(SessionScope::parse);
                        let items = manager
                            .lock()
                            .unwrap()
                            .list_activity(&proj_map, filter, since_ms, limit, scope);
                        Ok(json!({ "items": items }))
                    })
                }),
            );
        }

        // 5. v1.agent.delete
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let active_streams = Arc::clone(&self.active_streams);
            let session_streams = self.session_streams.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_DELETE,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let active_streams = Arc::clone(&active_streams);
                    let session_streams = session_streams.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .context("缺少 payload.conversationId")?
                            .to_string();
                        let (deleted, state, running_turn, hosted_children) = {
                            let mut guard = manager.lock().unwrap();
                            let children = guard.active_hosted_children(&conversation_id);
                            let running = guard.get(&conversation_id).and_then(|c| {
                                matches!(
                                    c.turn_state,
                                    Some(
                                        AgentTurnState::Running | AgentTurnState::WaitingPermission
                                    )
                                )
                                .then(|| (c.backend_session_id, c.active_turn_id))
                            });
                            let deleted = guard.delete_session(&conversation_id);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            (deleted, guard.active_state_json(), running, children)
                        };
                        session_streams.close(&conversation_id);
                        if let Some(tx) = active_streams.lock().unwrap().remove(&conversation_id) {
                            let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                                TurnControlDecision::Cancel {
                                    reason: Some("conversation_deleted".into()),
                                },
                            ));
                            let _ = tx.send(BridgeStreamOutgoing::Close);
                        }
                        if let (Some(br), Some((Some(sid), Some(tid)))) =
                            (bridge.as_ref(), running_turn)
                        {
                            let _ = br
                                .rpc(
                                    "agent.turn_cancel",
                                    json!({
                                        "session_id": sid,
                                        "turn_id": tid,
                                        "reason": "conversation_deleted",
                                    }),
                                )
                                .await;
                        }
                        for (child_cid, child_sid, child_tid) in hosted_children {
                            if let Some(tx) = active_streams.lock().unwrap().remove(&child_cid) {
                                let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                                    TurnControlDecision::Cancel {
                                        reason: Some("conversation_deleted".into()),
                                    },
                                ));
                                let _ = tx.send(BridgeStreamOutgoing::Close);
                            }
                            if let (Some(br), Some(sid), Some(tid)) =
                                (bridge.as_ref(), child_sid, child_tid)
                            {
                                let _ = br
                                    .rpc(
                                        "agent.turn_cancel",
                                        json!({
                                            "session_id": sid,
                                            "turn_id": tid,
                                            "reason": "conversation_deleted",
                                        }),
                                    )
                                    .await;
                            }
                        }
                        on_changed();
                        Ok(json!({
                            "deleted": deleted,
                            "activeConversationId": state["activeConversationId"],
                            "conversation": state["conversation"],
                            "sessions": state["sessions"],
                        }))
                    })
                }),
            );
        }

        // 5. v1.agent.send / v1.agent.steer（装配 Project + @bot 上下文并经由 Bridge 执行 session_open -> turn_start/turn_steer -> turn_attach）
        for (method_name, default_delivery) in [
            (host_methods::AGENT_SEND, None::<&'static str>),
            (host_methods::AGENT_STEER, Some("steer")),
        ] {
            let manager = Arc::clone(&self.manager);
            let projects = Arc::clone(&self.projects);
            let bots = Arc::clone(&self.bots);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let active_streams = Arc::clone(&self.active_streams);
            let session_streams = self.session_streams.clone();
            let memory = self.memory.clone();
            let model_families = self.model_families.clone();
            let model_catalog = self.model_catalog.clone();
            let trust = self.trust.clone();
            let on_changed = Arc::clone(&self.on_changed);
            let attachments_root = self.attachments_root.clone();
            reg.register_method(
                method_name,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let projects = Arc::clone(&projects);
                    let bots = Arc::clone(&bots);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let active_streams = Arc::clone(&active_streams);
                    let session_streams = session_streams.clone();
                    let memory = memory.clone();
                    let model_families = model_families.clone();
                    let model_catalog = model_catalog.clone();
                    let trust = trust.clone();
                    let on_changed = Arc::clone(&on_changed);
                    let attachments_root = attachments_root.clone();
                    Box::pin(async move {
                        let mut text = payload["text"]
                            .as_str()
                            .map(str::trim)
                            .unwrap_or("")
                            .to_string();
                        // 解析附件：文件型（data + name + mimeType）由宿主写盘到 attachments 目录；
                        // 文本与图片必须有附件或正文之一，否则拒绝。
                        let mut pending_attachments: Vec<IncomingAttachment> = Vec::new();
                        if let Some(arr) = payload["attachments"].as_array() {
                            for (idx, item) in arr.iter().enumerate() {
                                let mime = item
                                    .get("mimeType")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("application/octet-stream")
                                    .to_string();
                                let name = item
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(sanitize_attachment_name)
                                    .unwrap_or_else(|| {
                                        let ext = mime_ext(&mime);
                                        format!("attachment-{idx}.{ext}")
                                    });
                                let data_b64 = item
                                    .get("data")
                                    .and_then(Value::as_str)
                                    .context("附件缺少 data 字段")?;
                                let data = decode_attachment_data(data_b64)
                                    .context(format!("附件 {name} base64 解码失败"))?;
                                if data.is_empty() {
                                    bail!("附件 {name} 内容为空");
                                }
                                let size = data.len() as u64;
                                if size > MAX_ATTACHMENT_BYTES {
                                    bail!("附件 {name} 超过单文件上限（{size} > {MAX_ATTACHMENT_BYTES} 字节）");
                                }
                                pending_attachments.push(IncomingAttachment {
                                    name,
                                    mime,
                                    data,
                                    size,
                                });
                            }
                        }
                        if text.is_empty() && pending_attachments.is_empty() {
                            bail!("消息内容不能为空");
                        }
                        if text.is_empty() {
                            text.push_str(describe_attachments(&pending_attachments));
                        }
                        // 附件写盘：先解析会话（拿到稳定 id）再落盘到宿主 attachments 目录。
                        let delivery = payload["delivery"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| matches!(*s, "steer" | "queue"))
                            .map(str::to_string)
                            .or_else(|| default_delivery.map(str::to_string));
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && *s != "new")
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let attachments_dir = attachments_root
                            .unwrap_or_else(|| std::env::temp_dir().join("ewe-attachments"))
                            .join(&conversation_id);
                        let attachments = write_attachments(&attachments_dir, &pending_attachments)?;
                        if manager
                            .lock()
                            .unwrap()
                            .conversations
                            .get(&conversation_id)
                            .is_some_and(|c| {
                                matches!(
                                    c.subagent_origin,
                                    Some(SubagentOrigin::EmbeddedReadOnly { .. })
                                )
                            })
                        {
                            bail!("该子 Agent 由父会话进程托管，当前仅支持只读查看与权限审批");
                        }
                        let project_id = payload["projectId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let bot_tag = payload["botTag"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let model = payload["model"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let requested_family = payload["modelFamily"]
                            .as_str()
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty());
                        let effort = payload["effort"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let requested_profile = payload["profileId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let requested_machine = payload["machineId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let requested_cwd = payload["cwd"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let requested_scope = payload
                            .get("scope")
                            .and_then(|v| v.as_str())
                            .and_then(SessionScope::parse);

                        let (mut turn_id, mut conv) = {
                            let mut guard = manager.lock().unwrap();
                            // 归属固化：仅当会话尚未有显式 `scope` 时写入，已有则不覆写。
                            if guard.get(&conversation_id).is_none_or(|c| c.scope.is_none()) {
                                let scope = requested_scope.unwrap_or_else(|| {
                                    if guard.is_studio_session(&conversation_id)
                                        || is_studio_bot_tag(bot_tag.as_deref())
                                    {
                                        SessionScope::Studio
                                    } else {
                                        SessionScope::Chat
                                    }
                                });
                                guard.get_or_create(&conversation_id).scope = Some(scope);
                            }
                            let out = guard.record_user_turn_full(
                                &conversation_id,
                                project_id.clone(),
                                bot_tag.clone(),
                                model.clone(),
                                text.clone(),
                                attachments.clone(),
                            );
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            out
                        };
                        let project = project_id
                            .as_deref()
                            .or(conv.project_id.as_deref())
                            .and_then(|id| projects.lock().unwrap().get(id));
                        let bot = bot_tag
                            .as_deref()
                            .or(conv.active_bot_tag.as_deref())
                            .and_then(|tag| bots.lock().unwrap().resolve_tag(tag));
                        on_changed();

                        if let Some(br) = bridge {
                            let target_cwd = requested_cwd
                                .or_else(|| conv.cwd.clone())
                                .or_else(|| project.as_ref().and_then(|p| p.workspace_path.clone()))
                                .filter(|p| Path::new(p).is_absolute());
                            let target_machine = requested_machine
                                .or_else(|| conv.machine_id.clone())
                                .or_else(|| project.as_ref().and_then(|p| p.machine_id.clone()))
                                .filter(|m| !m.is_empty() && m != "local");
                            let is_remote_machine = target_machine.is_some();
                            let project_key = project.as_ref().and_then(|p| {
                                if is_remote_machine {
                                    Some(p.id.clone())
                                } else {
                                    p.workspace_path
                                        .as_deref()
                                        .map(|w| {
                                            crate::model_families::normalize_project_root(Path::new(
                                                w,
                                            ))
                                            .to_string_lossy()
                                            .into_owned()
                                        })
                                        .or_else(|| Some(p.id.clone()))
                                }
                            });

                            // 0.5) Model Families 路由解析（单次覆写 > 会话 Pin > 会话家族 > Bot Pin > Bot 家族 > default）
                            let bot_effort = bot
                                .as_ref()
                                .and_then(|b| b.metadata.get("effort"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            let user_effort_override =
                                effort.clone().or_else(|| conv.effort_override.clone());
                            let mut resolved_provenance: Option<
                                crate::model_families::ResolvedModelProvenance,
                            > = None;
                            let mut family_routed_profile: Option<String> = None;
                            let resolved_model_for_rpc: Option<String>;
                            let resolved_effort_for_rpc: Option<String>;

                            if let (Some(mf_store), Some(cat_store)) =
                                (model_families.as_ref(), model_catalog.as_ref())
                            {
                                let explicit_pin =
                                    model.clone().or_else(|| conv.pinned_model.clone());
                                let session_family =
                                    requested_family.clone().or_else(|| conv.model_family.clone());
                                let bot_pin = bot.as_ref().and_then(|b| b.model.clone());
                                let bot_family = bot.as_ref().and_then(|b| b.model_family.clone());
                                let cur_prof_hint = requested_profile
                                    .as_deref()
                                    .or(conv.profile_id.as_deref());
                                let cat_guard = cat_store.lock().unwrap();

                                if let Some(pin) = explicit_pin
                                    .filter(|m| !crate::model_families::is_regex_pattern(m))
                                {
                                    let eff_prof = cur_prof_hint
                                        .map(str::to_string)
                                        .or_else(|| cat_guard.pick_ready_profile(target_machine.as_deref()));
                                    let effs = eff_prof
                                        .as_deref()
                                        .and_then(|p| cat_guard.get(target_machine.as_deref(), p))
                                        .map(|e| e.available_efforts.as_slice())
                                        .unwrap_or(&[]);
                                    let clamped = crate::model_families::clamp_effort(
                                        user_effort_override.as_deref().or(bot_effort.as_deref()),
                                        effs,
                                    );
                                    resolved_model_for_rpc = Some(pin.clone());
                                    resolved_effort_for_rpc = clamped.clone();
                                    resolved_provenance = Some(
                                        crate::model_families::ResolvedModelProvenance {
                                            family_id: None,
                                            profile_id: eff_prof,
                                            resolved_model_id: Some(pin.clone()),
                                            resolved_model_name: Some(pin),
                                            resolved_effort: clamped,
                                            matched_rule: Some("pinned".to_string()),
                                            fell_back: false,
                                            available: true,
                                            error: None,
                                        },
                                    );
                                } else if let Some(fid) = session_family {
                                    let trust_guard = trust.as_ref().map(|t| t.lock().unwrap());
                                    let prov = mf_store.lock().unwrap().resolve_family_target(
                                        &fid,
                                        target_machine.as_deref(),
                                        cur_prof_hint,
                                        user_effort_override.as_deref().or(bot_effort.as_deref()),
                                        target_cwd.as_deref().map(Path::new),
                                        project_key.as_deref(),
                                        is_remote_machine,
                                        trust_guard.as_deref(),
                                        &cat_guard,
                                    );
                                    family_routed_profile = prov.profile_id.clone();
                                    resolved_model_for_rpc = prov.resolved_model_id.clone();
                                    resolved_effort_for_rpc = prov.resolved_effort.clone();
                                    resolved_provenance = Some(prov);
                                } else if let Some(pin) =
                                    bot_pin.filter(|m| !crate::model_families::is_regex_pattern(m))
                                {
                                    let eff_prof = cur_prof_hint
                                        .map(str::to_string)
                                        .or_else(|| cat_guard.pick_ready_profile(target_machine.as_deref()));
                                    let effs = eff_prof
                                        .as_deref()
                                        .and_then(|p| cat_guard.get(target_machine.as_deref(), p))
                                        .map(|e| e.available_efforts.as_slice())
                                        .unwrap_or(&[]);
                                    let clamped = crate::model_families::clamp_effort(
                                        user_effort_override.as_deref().or(bot_effort.as_deref()),
                                        effs,
                                    );
                                    resolved_model_for_rpc = Some(pin.clone());
                                    resolved_effort_for_rpc = clamped.clone();
                                    resolved_provenance = Some(
                                        crate::model_families::ResolvedModelProvenance {
                                            family_id: None,
                                            profile_id: eff_prof,
                                            resolved_model_id: Some(pin.clone()),
                                            resolved_model_name: Some(pin),
                                            resolved_effort: clamped,
                                            matched_rule: Some("bot-pin".to_string()),
                                            fell_back: false,
                                            available: true,
                                            error: None,
                                        },
                                    );
                                } else {
                                    let target_fid = bot_family.as_deref().unwrap_or("default");
                                    let trust_guard = trust.as_ref().map(|t| t.lock().unwrap());
                                    let prov = mf_store.lock().unwrap().resolve_family_target(
                                        target_fid,
                                        target_machine.as_deref(),
                                        cur_prof_hint,
                                        user_effort_override.as_deref().or(bot_effort.as_deref()),
                                        target_cwd.as_deref().map(Path::new),
                                        project_key.as_deref(),
                                        is_remote_machine,
                                        trust_guard.as_deref(),
                                        &cat_guard,
                                    );
                                    family_routed_profile = prov.profile_id.clone();
                                    resolved_model_for_rpc = prov.resolved_model_id.clone();
                                    resolved_effort_for_rpc = prov.resolved_effort.clone();
                                    resolved_provenance = Some(prov);
                                }
                            } else {
                                // 未启用 ModelFamilyStore 时的向后兼容路径（同时拦截正则原文）
                                resolved_model_for_rpc = model
                                    .clone()
                                    .or_else(|| conv.pinned_model.clone())
                                    .or_else(|| conv.model.clone())
                                    .filter(|m| !crate::model_families::is_regex_pattern(m));
                                resolved_effort_for_rpc = effort
                                    .clone()
                                    .or_else(|| conv.effort_override.clone())
                                    .or_else(|| conv.effort.clone());
                            }

                            // 1) 解析目标 profile_id（Steer 运行中会话锁定原 profile；否则 显式指定 > 家族路由 > 会话已绑定 > 自动扫描）
                            let steer_active_session =
                                delivery.is_some() && conv.backend_session_id.is_some();
                            let mut resolved_profile = if steer_active_session {
                                conv.profile_id
                                    .clone()
                                    .or(requested_profile)
                                    .or(family_routed_profile)
                            } else {
                                requested_profile
                                    .or(family_routed_profile)
                                    .or_else(|| conv.profile_id.clone())
                            };
                            let mut discovered_machine = target_machine.clone();
                            if resolved_profile.is_none() {
                                let mut prof_params = json!({});
                                if let Some(ref m) = discovered_machine {
                                    prof_params["machine"] = json!(m);
                                }
                                match br.rpc("agent.profile_list", prof_params).await {
                                    Ok(list_val) => {
                                        if let Some(ref cat_store) = model_catalog {
                                            cat_store.lock().unwrap().ingest_profile_list(
                                                discovered_machine.as_deref(),
                                                &list_val,
                                            );
                                        }
                                        if let Some((pid, mid)) = pick_ready_profile(&list_val) {
                                            resolved_profile = Some(pid);
                                            if discovered_machine.is_none() {
                                                discovered_machine = mid;
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        log::warn!("[agent] 查询 agent.profile_list 失败: {err}");
                                    }
                                }
                            }

                            let Some(profile_id) = resolved_profile else {
                                let guidance = "\
当前已连接本机 Sheepcote Worker，但未检测到已安装且可用的 ACP Agent。\n\n\
请在本机安装并登录以下任意 ACP 兼容 Agent 后重试：\n\
- `claude-code-acp`（Claude Code ACP）\n\
- `codex-acp`（Codex ACP）\n\
- `pi-acp`（Pi）\n\
- `gemini`（Gemini CLI）或 `opencode`";
                                let mut guard = manager.lock().unwrap();
                                guard.push_system_notice(
                                    &conversation_id,
                                    Some(&turn_id),
                                    SystemNoticeLevel::Warning,
                                    guidance,
                                );
                                guard.set_turn_state(&conversation_id, AgentTurnState::Completed);
                                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                conv = guard
                                    .get(&conversation_id)
                                    .unwrap_or_else(|| Conversation::new(&conversation_id));
                                drop(guard);
                                on_changed();
                                return Ok(json!({
                                    "turnId": turn_id,
                                    "conversation": conv,
                                }));
                            };

                            // 2) 解析当前 Bot 的禁用工具策略与所需的后端访问级别：
                            //    - 只读编排者（如 depth=0 `@ewe` / depth=1 `@coordinator`）解耦 session_access="workspace"
                            //      与 turn_access="read_only"：既满足 Sheepcote 子会话链校验（允许派发 workspace 执行者），
                            //      又在自身每次 turn_start / turn_steer 经 Worker Layer 1 沙箱硬禁写；
                            //    - 不可编排的普通只读 Bot 仍保持 session_access 与 turn_access 均为 "read_only"。
                            let (
                                current_access,
                                current_mcp_handle,
                                current_subagent_mcp,
                                desired_mcp_spec,
                                desired_mcp_handle,
                                dev_prompt_section,
                                conv_depth,
                            ) = {
                                let guard = manager.lock().unwrap();
                                let dev_ctx = guard.dev_session_context(&conversation_id);
                                (
                                    guard.session_access(&conversation_id).map(str::to_string),
                                    guard.session_mcp_handle(&conversation_id).cloned(),
                                    guard
                                        .session_subagent_mcp_entry(&conversation_id)
                                        .cloned(),
                                    dev_ctx.and_then(DevSessionPromptContext::mcp_server_spec),
                                    dev_ctx.and_then(|c| c.handle_path.clone()),
                                    dev_ctx.map(DevSessionPromptContext::format_prompt_section),
                                    guard.conversation_depth(&conversation_id),
                                )
                            };
                            let (
                                disallowed,
                                desired_turn_access,
                                desired_session_access,
                                bot_allows_spawn,
                            ) = compute_bot_access_policy(bot.as_ref(), conv_depth);
                            {
                                let mut guard = manager.lock().unwrap();
                                if let Some(ref b) = bot {
                                    guard.cache_bot_policy(b);
                                }
                                guard.set_disallowed_tools(&conversation_id, disallowed.clone());
                            }

                            // 向根会话（depth=0，排除显式禁写的非编排只读 Bot）或显式声明允许编排的协调者子会话
                            // （depth=1，如 `@coordinator`）注入受控子代理编排 MCP；叶子子会话绝不注入，防递归派发。
                            let readonly_non_orchestrator = bot.is_some()
                                && desired_turn_access == "read_only"
                                && !bot_allows_spawn;
                            let allow_subagent_mcp = (conv_depth == 0
                                && !readonly_non_orchestrator)
                                || (conv_depth < MAX_SUBAGENT_DEPTH && bot_allows_spawn);
                            let subagent_ctx_info = if allow_subagent_mcp {
                                let child_max_access = if conv_depth < MAX_SUBAGENT_DEPTH
                                    && desired_turn_access == "read_only"
                                    && bot_allows_spawn
                                {
                                    Some("workspace".to_string())
                                } else {
                                    None
                                };
                                let allowed_bots = if conv_depth == 0 {
                                    bots.lock()
                                        .unwrap()
                                        .list()
                                        .into_iter()
                                        .filter(|b| !b.tag.eq_ignore_ascii_case("ewe"))
                                        .map(|b| {
                                            let b_disallowed = bot_disallowed_tools(&b);
                                            let can_spawn = crate::bot::bot_can_spawn_subagents(&b)
                                                && conv_depth.saturating_add(1) < MAX_SUBAGENT_DEPTH;
                                            let allow_ws = !requires_read_only_access(&b_disallowed);
                                            let b_effort = b
                                                .metadata
                                                .get("effort")
                                                .and_then(Value::as_str)
                                                .map(str::trim)
                                                .filter(|s| !s.is_empty())
                                                .map(str::to_string);
                                            SubagentBotPreset {
                                                tag: b.tag,
                                                name: b.name,
                                                system_prompt: b.system_prompt,
                                                disallowed_tools: b_disallowed,
                                                can_spawn_subagents: can_spawn,
                                                allow_workspace_access: allow_ws,
                                                model_family: b.model_family,
                                                pinned_model: b.model,
                                                effort: b_effort,
                                            }
                                        })
                                        .collect()
                                } else {
                                    Vec::new()
                                };
                                br.local_runtime_dir().and_then(|runtime_dir| {
                                    let (resolved_families, families_snapshot_path) =
                                        if let (Some(mf_store), Some(cat_store)) =
                                            (model_families.as_ref(), model_catalog.as_ref())
                                        {
                                            let cat_guard = cat_store.lock().unwrap();
                                            let trust_guard =
                                                trust.as_ref().map(|t| t.lock().unwrap());
                                            let resolved = mf_store
                                                .lock()
                                                .unwrap()
                                                .resolve_all_for_subagent(
                                                    discovered_machine.as_deref(),
                                                    Some(profile_id.as_str()),
                                                    target_cwd.as_deref().map(Path::new),
                                                    project_key.as_deref(),
                                                    is_remote_machine,
                                                    trust_guard.as_deref(),
                                                    &cat_guard,
                                                );
                                            let mkey = cat_guard.normalize_machine_key(
                                                discovered_machine.as_deref(),
                                            );
                                            let snap_path =
                                                crate::model_families::subagent_families_snapshot_path(
                                                    &runtime_dir,
                                                    &mkey,
                                                    project_key.as_deref(),
                                                );
                                            let snap_opt = match crate::model_families::write_subagent_families_snapshot(
                                                &snap_path,
                                                &resolved,
                                            ) {
                                                Ok(()) => {
                                                    manager
                                                        .lock()
                                                        .unwrap()
                                                        .register_subagent_family_scope(
                                                            snap_path.clone(),
                                                            discovered_machine.clone(),
                                                            Some(profile_id.clone()),
                                                            target_cwd.as_deref().map(PathBuf::from),
                                                            project_key.clone(),
                                                            is_remote_machine,
                                                        );
                                                    Some(snap_path)
                                                }
                                                Err(err) => {
                                                    log::warn!(
                                                        "[model-families] 写入子代理共享家族快照失败: {err}"
                                                    );
                                                    None
                                                }
                                            };
                                            (resolved, snap_opt)
                                        } else {
                                            (BTreeMap::new(), None)
                                        };
                                    let ctx_path =
                                        subagent_mcp_context_path(&runtime_dir, &conversation_id);
                                    let ctx = SubagentMcpContext {
                                        runtime_dir,
                                        parent_conversation_id: conversation_id.clone(),
                                        parent_session_id: conv.backend_session_id.clone(),
                                        parent_turn_id: Some(turn_id.clone()),
                                        default_profile_id: Some(profile_id.clone()),
                                        default_cwd: target_cwd.clone(),
                                        access: Some(desired_turn_access.to_string()),
                                        depth: conv_depth,
                                        max_depth: MAX_SUBAGENT_DEPTH,
                                        child_max_access,
                                        allowed_bots,
                                        dev_mcp_spec: desired_mcp_spec.clone(),
                                        dev_prompt_section: dev_prompt_section.clone(),
                                        resolved_families,
                                        families_snapshot_path,
                                    };
                                    match write_subagent_mcp_context(&ctx_path, &ctx) {
                                        Ok(()) => {
                                            manager
                                                .lock()
                                                .unwrap()
                                                .subagent_mcp_ctx_paths
                                                .insert(conversation_id.clone(), ctx_path.clone());
                                            Some((ctx_path, ctx))
                                        }
                                        Err(err) => {
                                            log::warn!(
                                                "[agent] 写入子代理编排上下文失败，跳过 ewe-subagent MCP 注入: {err}"
                                            );
                                            None
                                        }
                                    }
                                })
                            } else {
                                None
                            };

                            let desired_subagent_mcp =
                                subagent_ctx_info.as_ref().map(|(p, _)| p.clone());

                            let is_hosted_child =
                                matches!(conv.subagent_origin, Some(SubagentOrigin::Hosted { .. }));
                            let subagent_mcp_changed = match current_subagent_mcp.as_ref() {
                                Some(bound) => bound != &desired_subagent_mcp,
                                // 托管编排者子会话（如 `@coordinator`）在 `subagent_mcp::handle_spawn` 建会话时
                                // 已注入 `ewe-subagent` MCP；由宿主续发且仍需该 MCP 时复用现有后端 session，
                                // 避免丢弃审批确认前的上下文。
                                None if is_hosted_child && desired_subagent_mcp.is_some() => false,
                                None => true,
                            };

                            // 若尚未绑定后端 session，或 profile / cwd / machine / access / DevTools MCP / subagent MCP 发生变化，调用 agent.session_open
                            // Steer 运行中回合时绝不触发重开会话
                            let need_open = !steer_active_session
                                && (conv.backend_session_id.is_none()
                                    || conv.profile_id.as_deref() != Some(profile_id.as_str())
                                    || (target_cwd.is_some() && conv.cwd != target_cwd)
                                    || (target_machine.is_some() && conv.machine_id != target_machine)
                                    || current_access.as_deref() != Some(desired_session_access)
                                    || current_mcp_handle != desired_mcp_handle
                                    || subagent_mcp_changed);
                            let backend_session_id = if need_open {
                                let mut open_params = json!({
                                    "profile_id": profile_id,
                                    "access": desired_session_access,
                                });
                                if let Some(ref m) = discovered_machine {
                                    open_params["machine"] = json!(m);
                                }
                                if let Some(ref cwd) = target_cwd {
                                    open_params["cwd"] = json!(cwd);
                                }
                                if let Some(ref m) = resolved_model_for_rpc {
                                    open_params["model"] = json!(m);
                                }
                                let mut mcp_specs = Vec::new();
                                if let Some(ref spec) = desired_mcp_spec {
                                    mcp_specs.push(spec.clone());
                                }
                                if let Some((ref ctx_path, _)) = subagent_ctx_info
                                    && let Some(spec) = subagent_mcp_server_spec(ctx_path)
                                {
                                    mcp_specs.push(spec);
                                }
                                let mut open_params_with_mcp = open_params.clone();
                                let attached_mcp = if !mcp_specs.is_empty() {
                                    open_params_with_mcp["mcp_servers"] = json!(mcp_specs);
                                    true
                                } else {
                                    false
                                };
                                let (open_res, mcp_fallback_err) = match br
                                    .rpc("agent.session_open", open_params_with_mcp)
                                    .await
                                {
                                    Ok(val) => (Ok(val), None),
                                    Err(err) if attached_mcp => {
                                        // 向后兼容尚未支持 session_open.mcp_servers 或未配置 R6 白名单的 Sheepcote Worker
                                        let reason = err.to_string();
                                        log::warn!(
                                            "[agent] agent.session_open 附带 mcp_servers 失败，降级为无 MCP 注入重试: {reason}"
                                        );
                                        (
                                            br.rpc("agent.session_open", open_params).await,
                                            Some(reason),
                                        )
                                    }
                                    Err(err) => (Err(err), None),
                                };
                                match open_res {
                                    Ok(sess_val) => {
                                        let Some(sid) = sess_val
                                            .get("session_id")
                                            .and_then(Value::as_str)
                                            .map(str::to_string)
                                        else {
                                            let mut guard = manager.lock().unwrap();
                                            guard.push_system_notice(
                                                &conversation_id,
                                                Some(&turn_id),
                                                SystemNoticeLevel::Error,
                                                "启动 Agent 会话失败：响应缺少 session_id",
                                            );
                                            guard.set_turn_state(
                                                &conversation_id,
                                                AgentTurnState::Failed,
                                            );
                                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                            drop(guard);
                                            on_changed();
                                            bail!("agent.session_open 返回缺少 session_id");
                                        };
                                        let mid = sess_val
                                            .get("machine_id")
                                            .and_then(Value::as_str)
                                            .map(str::to_string)
                                            .or(discovered_machine);
                                        let mut guard = manager.lock().unwrap();
                                        guard.set_backend_binding(
                                            &conversation_id,
                                            sid.clone(),
                                            mid,
                                            Some(profile_id.clone()),
                                            target_cwd.clone(),
                                        );
                                        guard.set_session_access(
                                            &conversation_id,
                                            desired_session_access,
                                        );
                                        guard.set_session_mcp_handle(
                                            &conversation_id,
                                            desired_mcp_handle.clone(),
                                        );
                                        guard.set_session_subagent_mcp(
                                            &conversation_id,
                                            desired_subagent_mcp.clone(),
                                        );
                                        if let Some(ref reason) = mcp_fallback_err {
                                            guard.push_system_notice(
                                                &conversation_id,
                                                Some(&turn_id),
                                                SystemNoticeLevel::Warning,
                                                &format!(
                                                    "会话动态 MCP（ewe-subagent / ewe-devtools）注入失败，已降级为无 MCP 会话（若刚升级 ewe，请重启嵌入式 Worker 或检查 worker.toml 的 allowed_session_mcp_names）: {reason}"
                                                ),
                                            );
                                        }
                                        guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                        conv = guard
                                            .get(&conversation_id)
                                            .unwrap_or_else(|| Conversation::new(&conversation_id));
                                        sid
                                    }
                                    Err(err) => {
                                        log::warn!("Bridge({}) agent.session_open 失败: {err}", br.name());
                                        let mut guard = manager.lock().unwrap();
                                        guard.push_system_notice(
                                            &conversation_id,
                                            Some(&turn_id),
                                            SystemNoticeLevel::Error,
                                            &format!("启动 Agent 会话失败（profile={profile_id}）: {err}"),
                                        );
                                        guard.set_turn_state(&conversation_id, AgentTurnState::Failed);
                                        guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                        conv = guard
                                            .get(&conversation_id)
                                            .unwrap_or_else(|| Conversation::new(&conversation_id));
                                        drop(guard);
                                        on_changed();
                                        return Ok(json!({
                                            "turnId": turn_id,
                                            "conversation": conv,
                                        }));
                                    }
                                }
                            } else {
                                conv.backend_session_id.clone().unwrap()
                            };

                            // 将最新解析到的 backend_session_id 写入子代理编排上下文，供首回合 MCP 工具立即可读
                            if let Some((ref ctx_path, ref ctx)) = subagent_ctx_info {
                                let mut updated = ctx.clone();
                                updated.parent_session_id = Some(backend_session_id.clone());
                                let _ = write_subagent_mcp_context(ctx_path, &updated);
                            }

                            // 3) 装配 Project 指令、项目级 Memory L1 索引、Bot 提示词、已授权开发会话索引并调用标准 agent.turn_start
                            let mut prompt_sections = Vec::new();
                            if let Some(ref p) = project {
                                if !p.instructions.trim().is_empty() {
                                    prompt_sections.push(format!(
                                        "[Project: {}]\n{}",
                                        p.name,
                                        p.instructions.trim()
                                    ));
                                }
                            }
                            let bound_project_id =
                                project_id.as_deref().or(conv.project_id.as_deref());
                            let is_ewe_scope = bot
                                .as_ref()
                                .is_some_and(|b| b.tag.eq_ignore_ascii_case("ewe"))
                                || manager.lock().unwrap().is_child_of_ewe(&conversation_id);
                            if let Some(mem) = memory.as_ref()
                                && let Some(index_block) =
                                    mem.format_prompt_index_for_scopes(bound_project_id, is_ewe_scope)
                            {
                                prompt_sections.push(index_block);
                            }
                            if let Some(ref b) = bot {
                                if !b.system_prompt.trim().is_empty() {
                                    prompt_sections.push(format!(
                                        "[Bot: @{}]\n{}",
                                        b.tag,
                                        b.system_prompt.trim()
                                    ));
                                }
                            }
                            if let Some(dev_ctx) = manager
                                .lock()
                                .unwrap()
                                .dev_session_context(&conversation_id)
                                .cloned()
                            {
                                prompt_sections.push(dev_ctx.format_prompt_section());
                            }
                            prompt_sections.push(text.clone());
                            let prompt_text = prompt_sections.join("\n\n");
                            // 附件走 LocalFile 块（harness 按能力转 ACP image block 或路径文本）。
                            let mut prompt_blocks: Vec<Value> = Vec::with_capacity(attachments.len() + 1);
                            for att in &attachments {
                                prompt_blocks.push(json!({
                                    "type": "local_file",
                                    "path": att.path,
                                    "mime_type": att.mime_type,
                                    "name": att.name,
                                }));
                            }
                            prompt_blocks.push(json!({ "type": "text", "text": prompt_text }));
                            let approval_mode = if conv.permission_mode == "auto" {
                                "policy"
                            } else {
                                "hybrid"
                            };
                            let mut start_params = json!({
                                "session_id": backend_session_id,
                                "prompt": prompt_blocks,
                                "access": desired_turn_access,
                                "approval_mode": approval_mode,
                            });
                            let can_apply_model_on_turn = !steer_active_session
                                || resolved_provenance
                                    .as_ref()
                                    .and_then(|p| p.profile_id.as_deref())
                                    .is_none_or(|p| p == profile_id.as_str());
                            if can_apply_model_on_turn {
                                if let Some(ref m) = resolved_model_for_rpc {
                                    start_params["model"] = json!(m);
                                }
                                if let Some(ref e) = resolved_effort_for_rpc {
                                    start_params["effort"] = json!(e);
                                }
                            }
                            if let Some(mut prov) = resolved_provenance.clone() {
                                if prov.profile_id.is_none() {
                                    prov.profile_id = Some(profile_id.clone());
                                }
                                let mut guard = manager.lock().unwrap();
                                guard.set_turn_provenance(&conversation_id, &turn_id, prov);
                                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            }
                            let rpc_method = if let Some(ref d) = delivery {
                                start_params["delivery"] = json!(d);
                                "agent.turn_steer"
                            } else {
                                "agent.turn_start"
                            };

                            match br.rpc(rpc_method, start_params).await {
                                Ok(start_val) => {
                                    let steer_mode = start_val
                                        .get("mode")
                                        .and_then(Value::as_str)
                                        .map(str::to_string);
                                    let interrupted_turn_id = start_val
                                        .get("interrupted_turn_id")
                                        .and_then(Value::as_str)
                                        .map(str::to_string);
                                    if steer_mode.as_deref() == Some("queued") {
                                        manager.lock().unwrap().save_to_disk();
                                        return Ok(json!({
                                            "turnId": Value::Null,
                                            "mode": "queued",
                                            "queuePosition": start_val.get("queue_position").cloned().unwrap_or(Value::Null),
                                            "conversation": conv,
                                        }));
                                    }
                                    if let Some(backend_tid) = start_val
                                        .get("turn_id")
                                        .and_then(Value::as_str)
                                        .map(str::to_string)
                                    {
                                        turn_id = backend_tid;
                                    }
                                    if let Some((ref ctx_path, ref ctx)) = subagent_ctx_info {
                                        let mut updated = ctx.clone();
                                        updated.parent_session_id = Some(backend_session_id.clone());
                                        updated.parent_turn_id = Some(turn_id.clone());
                                        let _ = write_subagent_mcp_context(ctx_path, &updated);
                                    }
                                    // 4) 立即原子挂载 agent.turn_attach 流消费增量文本/工具步骤/审批请求；
                                    // 若回合中出现子代理活动，则自动挂载持久化 `agent.session_attach` 流（保障 post-idle 不断流）。
                                    session_streams.reopen(&conversation_id);
                                    match br
                                        .open_stream(
                                            "agent.turn_attach",
                                            json!({
                                                "session_id": backend_session_id,
                                                "turn_id": turn_id,
                                            }),
                                        )
                                        .await
                                    {
                                        Ok(stream) => {
                                            spawn_turn_stream_consumer_with_session_streams(
                                                conversation_id.clone(),
                                                turn_id.clone(),
                                                stream,
                                                Some(Arc::clone(&br)),
                                                Arc::clone(&manager),
                                                Arc::clone(&snapshots),
                                                Arc::clone(&active_streams),
                                                Some(session_streams.clone()),
                                                Arc::clone(&on_changed),
                                            );
                                            conv = manager
                                                .lock()
                                                .unwrap()
                                                .get(&conversation_id)
                                                .unwrap_or_else(|| {
                                                    Conversation::new(&conversation_id)
                                                });
                                            if steer_mode.is_some() {
                                                return Ok(json!({
                                                    "turnId": turn_id,
                                                    "mode": steer_mode,
                                                    "interruptedTurnId": interrupted_turn_id,
                                                    "conversation": conv,
                                                }));
                                            }
                                        }
                                        Err(err) => {
                                            log::warn!(
                                                "Bridge({}) agent.turn_attach 失败: {err}",
                                                br.name()
                                            );
                                            let mut guard = manager.lock().unwrap();
                                            guard.push_system_notice(
                                                &conversation_id,
                                                Some(&turn_id),
                                                SystemNoticeLevel::Error,
                                                &format!("挂载 Agent 流式输出失败: {err}"),
                                            );
                                            guard.set_turn_state(&conversation_id, AgentTurnState::Failed);
                                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                            conv = guard
                                                .get(&conversation_id)
                                                .unwrap_or_else(|| {
                                                    Conversation::new(&conversation_id)
                                                });
                                            drop(guard);
                                            on_changed();
                                        }
                                    }
                                }
                                Err(err) => {
                                    log::warn!("Bridge({}) {rpc_method} 失败: {err}", br.name());
                                    let mut guard = manager.lock().unwrap();
                                    guard.push_system_notice(
                                        &conversation_id,
                                        Some(&turn_id),
                                        SystemNoticeLevel::Error,
                                        &format!("调用 Bridge `{}` 失败: {err}", br.name()),
                                    );
                                    if rpc_method != "agent.turn_steer"
                                        || guard
                                            .conversations
                                            .get(&conversation_id)
                                            .is_none_or(|c| c.active_channel.is_none())
                                    {
                                        guard.set_turn_state(&conversation_id, AgentTurnState::Failed);
                                    }
                                    guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                    conv = guard
                                        .get(&conversation_id)
                                        .unwrap_or_else(|| Conversation::new(&conversation_id));
                                    drop(guard);
                                    on_changed();
                                }
                            }
                        } else {
                            let mut ctx_notes = Vec::new();
                            if let Some(p) = &project {
                                ctx_notes.push(format!("Project: `{}`", p.name));
                            }
                            if let Some(b) = &bot {
                                ctx_notes.push(format!("Bot: `@{}`", b.tag));
                            } else if let Some(tag) = &bot_tag {
                                ctx_notes.push(format!("Bot: `@{tag}`"));
                            }
                            if let Some(m) = &model {
                                ctx_notes.push(format!("Model: `{m}`"));
                            }
                            let ctx_line = if ctx_notes.is_empty() {
                                String::new()
                            } else {
                                format!("{}\n\n", ctx_notes.join(" · "))
                            };
                            let reply = format!(
                                "{ctx_line}已收到你的消息：\n\n> {text}\n\n**当前为本地预览模式**（构建未启用 `bridge-sheepcote`）。请启用 `bridge-sheepcote` 重新编译运行：\n\n```bash\ncargo run -- web --addr 127.0.0.1:8080\n```"
                            );
                            let steps = vec![
                                ToolStep {
                                    id: None,
                                    kind: "command".to_string(),
                                    label: "Checked active bridge connection and workspace context"
                                        .to_string(),
                                    target: None,
                                    meta: None,
                                    command: Some(
                                        "ewe status --bridge --format='mode: %m | project: %p'"
                                            .to_string(),
                                    ),
                                    output: Some(format!(
                                        "mode: preview (bridge-sheepcote feature disabled)\nproject: {}\nbot: {}\nmodel: {}",
                                        project
                                            .as_ref()
                                            .map(|p| p.name.as_str())
                                            .unwrap_or("none"),
                                        bot.as_ref()
                                            .map(|b| b.tag.as_str())
                                            .or(bot_tag.as_deref())
                                            .unwrap_or("default"),
                                        model.as_deref().unwrap_or("default"),
                                    )),
                                    detail: String::new(),
                                    status: "done".to_string(),
                                    ..Default::default()
                                },
                                ToolStep {
                                    id: None,
                                    kind: "read".to_string(),
                                    label: "Read".to_string(),
                                    target: Some("settings.json".to_string()),
                                    meta: Some("(1–20)".to_string()),
                                    command: None,
                                    output: None,
                                    detail: "Loaded local shell theme and agent settings"
                                        .to_string(),
                                    status: "done".to_string(),
                                    ..Default::default()
                                },
                            ];
                            let mut guard = manager.lock().unwrap();
                            guard.append_assistant_delta_with_steps(
                                &conversation_id,
                                &turn_id,
                                &reply,
                                steps,
                            );
                            guard.set_turn_state(&conversation_id, AgentTurnState::Completed);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            conv = guard
                                .get(&conversation_id)
                                .unwrap_or_else(|| Conversation::new(&conversation_id));
                            on_changed();
                        }

                        Ok(json!({
                            "turnId": turn_id,
                            "conversation": conv,
                        }))
                    })
                }),
            );
        }

        // 6. v1.agent.approve
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let active_streams = Arc::clone(&self.active_streams);
            let session_streams = self.session_streams.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_APPROVE,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let active_streams = Arc::clone(&active_streams);
                    let session_streams = session_streams.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let request_id = payload["requestId"]
                            .as_str()
                            .context("缺少 payload.requestId")?
                            .to_string();
                        let allow = payload["allow"].as_bool().unwrap_or(false);
                        let option_id = payload["optionId"].as_str().map(str::to_string);
                        let remember = payload["remember"].as_bool();

                        {
                            let mut guard = manager.lock().unwrap();
                            // B 类内生子会话（含孙子嵌套）沿父链追溯到根会话，经由活跃的 turn_attach 或 post-idle session_attach 回传审批。
                            let embedded_direct_link = guard
                                .conversations
                                .get(&conversation_id)
                                .and_then(|c| match (&c.parent_conversation_id, &c.subagent_origin) {
                                    (
                                        Some(pid),
                                        Some(SubagentOrigin::EmbeddedReadOnly {
                                            parent_tool_call_id,
                                            ..
                                        }),
                                    ) => Some((pid.clone(), parent_tool_call_id.clone())),
                                    _ => None,
                                });
                            let stream_conv_id =
                                guard.embedded_root_conversation_id(&conversation_id);
                            let stream_meta = guard.conversations.get(&stream_conv_id).map(|c| {
                                (c.active_channel, c.active_turn_id.clone(), c.session_channel)
                            });
                            let perm_target = guard.conversations.get(&conversation_id).and_then(
                                |c| {
                                    let (active_ch, active_tid, session_ch) =
                                        stream_meta.as_ref()?;
                                    let perm = c
                                        .pending_permissions
                                        .iter()
                                        .find(|p| p.request_id == request_id)?;
                                    if *active_ch == Some(perm.channel)
                                        && active_tid.as_ref() == Some(&perm.turn_id)
                                    {
                                        Some(false) // turn_attach
                                    } else if *session_ch == Some(perm.channel) {
                                        Some(true) // session_attach (post-idle)
                                    } else {
                                        None
                                    }
                                },
                            );
                            let Some(use_session_stream) = perm_target else {
                                return Ok(json!({ "ok": false, "resolved": false }));
                            };
                            let decision = TurnControlDecision::PermissionResponse {
                                request_id: request_id.clone(),
                                allow,
                                option_id,
                                remember,
                            };
                            let tx = if use_session_stream {
                                session_streams.get_sender(&stream_conv_id)
                            } else {
                                active_streams
                                    .lock()
                                    .unwrap()
                                    .get(&stream_conv_id)
                                    .cloned()
                            };
                            tx.context("等待重新挂载 Agent 流")?
                                .send(BridgeStreamOutgoing::TurnDecision(decision))
                                .context("审批流已关闭")?;
                            guard.resolve_permission(&conversation_id, &request_id);
                            if let Some((pid, Some(ptc))) = embedded_direct_link {
                                let still_pending = guard
                                    .conversations
                                    .get(&conversation_id)
                                    .is_some_and(|c| !c.pending_permissions.is_empty());
                                if !still_pending {
                                    guard.set_latest_tool_step_status(&pid, &ptc, "running");
                                }
                            }
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                        }
                        on_changed();
                        Ok(json!({ "ok": true, "resolved": true }))
                    })
                }),
            );
        }

        // 7. v1.agent.cancel
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let active_streams = Arc::clone(&self.active_streams);
            let session_streams = self.session_streams.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_CANCEL,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let active_streams = Arc::clone(&active_streams);
                    let session_streams = session_streams.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let reason = payload["reason"].as_str().map(str::to_string);

                        // B 类内生子会话：仅在声明 `can_cancel == true` 且存在 `native_session_id` 时，
                        // 经父根会话活跃流（优先 `turn_attach`，已 idle 则走 `session_attach`）发送 `CancelSubagent`。
                        let embedded_cancel_info = {
                            let guard = manager.lock().unwrap();
                            guard.conversations.get(&conversation_id).and_then(|c| {
                                match &c.subagent_origin {
                                    Some(SubagentOrigin::EmbeddedReadOnly {
                                        native_session_id,
                                        can_cancel,
                                        ..
                                    }) => Some((
                                        guard.embedded_root_conversation_id(&conversation_id),
                                        native_session_id.clone(),
                                        *can_cancel,
                                    )),
                                    _ => None,
                                }
                            })
                        };
                        if let Some((root_conv_id, native_sid, can_cancel)) = embedded_cancel_info {
                            if !can_cancel {
                                return Ok(json!({
                                    "ok": false,
                                    "cancelled": false,
                                    "message": "该子代理当前不支持定向取消",
                                }));
                            }
                            let Some(child_native_sid) = native_sid else {
                                return Ok(json!({
                                    "ok": false,
                                    "cancelled": false,
                                    "message": "该子代理缺少后端子会话标识，无法定向取消",
                                }));
                            };
                            let decision = TurnControlDecision::CancelSubagent {
                                session_id: child_native_sid,
                                reason: reason.clone(),
                            };
                            let mut sent = false;
                            if let Some(tx) =
                                active_streams.lock().unwrap().get(&root_conv_id).cloned()
                            {
                                sent = tx
                                    .send(BridgeStreamOutgoing::TurnDecision(decision.clone()))
                                    .is_ok();
                            }
                            if !sent {
                                if let Some(tx) = session_streams.get_sender(&root_conv_id) {
                                    sent = tx
                                        .send(BridgeStreamOutgoing::TurnDecision(decision.clone()))
                                        .is_ok();
                                } else if let Some(br) = bridge.as_ref() {
                                    if ensure_session_stream(
                                        root_conv_id.clone(),
                                        Arc::clone(br),
                                        Arc::clone(&manager),
                                        Arc::clone(&snapshots),
                                        session_streams.clone(),
                                        Arc::clone(&on_changed),
                                    )
                                    .await
                                    {
                                        if let Some(tx) = session_streams.get_sender(&root_conv_id)
                                        {
                                            sent = tx
                                                .send(BridgeStreamOutgoing::TurnDecision(decision))
                                                .is_ok();
                                        }
                                    }
                                }
                            }
                            if !sent {
                                return Ok(json!({
                                    "ok": false,
                                    "cancelled": false,
                                    "message": "父会话流已断开，无法发送子代理取消指令",
                                }));
                            }
                            {
                                let mut guard = manager.lock().unwrap();
                                guard.set_turn_state(&conversation_id, AgentTurnState::Cancelled);
                                if let Some(c) = guard.conversations.get_mut(&conversation_id) {
                                    if let Some(SubagentOrigin::EmbeddedReadOnly {
                                        ref mut background,
                                        ref mut can_cancel,
                                        ..
                                    }) = c.subagent_origin
                                    {
                                        *background = false;
                                        *can_cancel = false;
                                    }
                                }
                                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            }
                            on_changed();
                            return Ok(json!({ "ok": true, "cancelled": true }));
                        }

                        let (channel, backend_sid, active_tid, hosted_children, resume_plan) = {
                            let mut guard = manager.lock().unwrap();
                            let children = guard.active_hosted_children(&conversation_id);
                            let info = guard.get(&conversation_id).map(|c| {
                                (c.active_channel, c.backend_session_id, c.active_turn_id)
                            });
                            let mut resume_plan = None;
                            if let Some((_, _, ref tid)) = info {
                                guard.mark_explicit_cancel(&conversation_id, tid.as_deref());
                                guard.disarm_awaiting_resume_descendants(&conversation_id);
                                guard.converge_embedded_descendants(
                                    &conversation_id,
                                    AgentTurnState::Cancelled,
                                );
                                guard.set_turn_state(&conversation_id, AgentTurnState::Cancelled);
                                if let Some((pid, ptc)) =
                                    guard.hosted_parent_link(&conversation_id)
                                {
                                    guard.set_latest_tool_step_status(
                                        &pid,
                                        &ptc,
                                        turn_state_to_step_status(AgentTurnState::Cancelled),
                                    );
                                }
                                for (child_cid, _, child_tid) in &children {
                                    guard.mark_explicit_cancel(child_cid, child_tid.as_deref());
                                    guard.set_turn_state(child_cid, AgentTurnState::Cancelled);
                                    if let Some((pid, ptc)) = guard.hosted_parent_link(child_cid) {
                                        guard.set_latest_tool_step_status(
                                            &pid,
                                            &ptc,
                                            turn_state_to_step_status(AgentTurnState::Cancelled),
                                        );
                                    }
                                }
                                // 若用户直接取消的是某个子会话，且其父会话正处于 Idle 等待所有子任务，
                                // 则在最后一个子任务终止后触发父会话自动唤醒汇总。
                                resume_plan =
                                    guard.claim_idle_parent_auto_resume(&conversation_id).0;
                                guard.save_to_disk();
                                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            }
                            let (ch, sid, tid) = info.unwrap_or((None, None, None));
                            (ch, sid, tid, children, resume_plan)
                        };
                        on_changed();

                        if let (Some(plan), Some(br)) = (resume_plan, bridge.as_ref()) {
                            let br = Arc::clone(br);
                            let mgr = Arc::clone(&manager);
                            let snaps = Arc::clone(&snapshots);
                            let streams = Arc::clone(&active_streams);
                            let notify = Arc::clone(&on_changed);
                            tokio::spawn(async move {
                                execute_idle_parent_auto_resume(
                                    plan, br, mgr, snaps, streams, notify,
                                )
                                .await;
                            });
                        }

                        if let Some(tx) = active_streams
                            .lock()
                            .unwrap()
                            .get(&conversation_id)
                            .cloned()
                        {
                            let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                                TurnControlDecision::Cancel {
                                    reason: reason.clone(),
                                },
                            ));
                        } else if let (Some(br), Some(ch)) = (bridge.as_ref(), channel) {
                            if ch == 0 {
                                bail!("无效流通道 0");
                            }
                            let _ = br
                                .send_turn_decision(
                                    ch,
                                    TurnControlDecision::Cancel {
                                        reason: reason.clone(),
                                    },
                                )
                                .await;
                        }
                        if let (Some(br), Some(sid), Some(tid)) =
                            (bridge.as_ref(), backend_sid, active_tid)
                        {
                            let _ = br
                                .rpc(
                                    "agent.turn_cancel",
                                    json!({
                                        "session_id": sid,
                                        "turn_id": tid,
                                        "reason": reason,
                                    }),
                                )
                                .await;
                        }
                        // 级联取消父会话下所有活跃的 A 类托管子会话。
                        for (child_cid, child_sid, child_tid) in hosted_children {
                            if let Some(tx) =
                                active_streams.lock().unwrap().get(&child_cid).cloned()
                            {
                                let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                                    TurnControlDecision::Cancel {
                                        reason: reason.clone(),
                                    },
                                ));
                            }
                            if let (Some(br), Some(sid), Some(tid)) =
                                (bridge.as_ref(), child_sid, child_tid)
                            {
                                let _ = br
                                    .rpc(
                                        "agent.turn_cancel",
                                        json!({
                                            "session_id": sid,
                                            "turn_id": tid,
                                            "reason": reason,
                                        }),
                                    )
                                    .await;
                            }
                        }
                        Ok(json!({ "ok": true }))
                    })
                }),
            );
        }
    }
}

/// 解析托管子代理的 `role_label`（如 `"@coordinator · 搜索筛选栏"` 或 `"Explorer"`），
/// 提取 `(bot_tag, role_badge, task_title)`，不依赖 Sheepcote 新增协议字段。
fn parse_hosted_role_and_bot(
    raw: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>) {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None, None);
    };
    if let Some(rest) = trimmed.strip_prefix('@') {
        let (tag_part, title_part) = if let Some((l, r)) = rest.split_once(" · ") {
            (l.trim(), Some(r.trim()))
        } else if let Some((l, r)) = rest.split_once(": ") {
            (l.trim(), Some(r.trim()))
        } else {
            (rest.trim(), None)
        };
        let tag = tag_part
            .trim_start_matches('@')
            .to_ascii_lowercase();
        if !tag.is_empty() {
            let mut chars = tag.chars();
            let role_badge = match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => tag.clone(),
            };
            let title = title_part.filter(|t| !t.is_empty()).map(str::to_string);
            return (Some(tag), Some(role_badge), title);
        }
    }
    (None, Some(trimmed.to_string()), None)
}

fn bot_disallowed_tools(bot: &crate::bot::Bot) -> Vec<String> {
    bot.metadata
        .get("disallowedTools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn requires_read_only_access(disallowed: &[String]) -> bool {
    disallowed.iter().any(|t| {
        let norm = t.trim();
        norm.eq_ignore_ascii_case("write") || norm.eq_ignore_ascii_case("edit")
    })
}

/// 根据已解析的禁用工具列表、是否允许编排子代理与会话嵌套深度统一计算：
/// `(disallowed_tools, desired_turn_access, desired_session_access, bot_allows_spawn)`。
/// 仅对允许编排子代理的只读 Bot（`depth < MAX_SUBAGENT_DEPTH`）将 `session_access` 解耦为 `"workspace"`，
/// 其自身回合 `turn_access` 仍严格为 `"read_only"`；非编排只读 Bot 的 session 与 turn 均为 `"read_only"`。
fn compute_bot_access_policy_from_parts(
    disallowed: Vec<String>,
    bot_allows_spawn: bool,
    conv_depth: u8,
) -> (Vec<String>, &'static str, &'static str, bool) {
    let desired_turn_access = if requires_read_only_access(&disallowed) {
        "read_only"
    } else {
        "workspace"
    };
    let desired_session_access = if desired_turn_access == "read_only"
        && bot_allows_spawn
        && conv_depth < MAX_SUBAGENT_DEPTH
    {
        "workspace"
    } else {
        desired_turn_access
    };
    (
        disallowed,
        desired_turn_access,
        desired_session_access,
        bot_allows_spawn,
    )
}

fn compute_bot_access_policy(
    bot: Option<&crate::bot::Bot>,
    conv_depth: u8,
) -> (Vec<String>, &'static str, &'static str, bool) {
    let disallowed = bot.map(bot_disallowed_tools).unwrap_or_default();
    let bot_allows_spawn = bot.is_some_and(crate::bot::bot_can_spawn_subagents);
    compute_bot_access_policy_from_parts(disallowed, bot_allows_spawn, conv_depth)
}

fn is_tool_disallowed(disallowed: &[String], kind: Option<&str>, title: &str) -> bool {
    if disallowed.is_empty() {
        return false;
    }
    let kind_norm = kind.map(|k| k.trim().to_ascii_lowercase());
    let title_norm = title.trim().to_ascii_lowercase();
    disallowed.iter().any(|rule| {
        let single = [rule.as_str()];
        let aliases: &[&str] = match rule.as_str() {
            "write" => &["write", "write_to_file", "create_file", "save_file"],
            "edit" => &[
                "edit",
                "edit_file",
                "replace_file_content",
                "patch",
                "delete",
            ],
            _ => &single,
        };
        if let Some(ref k) = kind_norm {
            if aliases.iter().any(|a| k == a || k.contains(a)) {
                return true;
            }
        }
        aliases.iter().any(|a| {
            title_norm == *a
                || title_norm.starts_with(&format!("{a} "))
                || title_norm.starts_with(&format!("{a}:"))
                || title_norm.contains(&format!("/{a}"))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attach_test_stream(
        manager: &Arc<Mutex<AgentManager>>,
        streams: &ActiveStreamMap,
        channel: u32,
    ) -> mpsc::UnboundedSender<BridgeStreamFrame> {
        let (input, rx) = mpsc::unbounded_channel();
        let (output, _) = mpsc::unbounded_channel();
        spawn_turn_stream_consumer(
            "c".into(),
            "t".into(),
            BridgeStream::new(channel, output, rx),
            manager.clone(),
            Arc::new(Mutex::new(LiveSnapshotStore::new())),
            streams.clone(),
            Arc::new(|| {}),
        );
        input
    }

    fn frame(value: Value) -> BridgeStreamFrame {
        BridgeStreamFrame::Data(serde_json::to_vec(&value).unwrap())
    }

    #[tokio::test]
    async fn resumes_persisted_turn_without_reapplying_deltas_or_losing_permission() {
        let path = std::env::temp_dir().join(format!(
            "ewe-turn-{}-{}.json",
            std::process::id(),
            next_update_seq()
        ));
        let manager = Arc::new(Mutex::new(AgentManager::load_or_new(&path)));
        let streams = Arc::new(Mutex::new(HashMap::new()));
        let first = attach_test_stream(&manager, &streams, 7);
        let delta = frame(json!({"seq": 1, "event": {"type": "text_delta", "text": "A"}}));
        let prompt =
            frame(json!({"seq": 2, "event": {"type": "permission_requested", "request_id": "p"}}));
        first.send(delta.clone()).unwrap();
        first.send(delta.clone()).unwrap();
        first.send(prompt.clone()).unwrap();
        first.send(BridgeStreamFrame::Closed).unwrap();
        first.closed().await;

        let restored = AgentManager::load_or_new(&path);
        assert_eq!(restored.after_seq("c", "t"), 2);
        assert_eq!(restored.after_seq("c", "another"), 0);
        let conv = restored.get("c").unwrap();
        assert_eq!(conv.messages[0].content, "A");
        assert_eq!(conv.turn_state, Some(AgentTurnState::WaitingPermission));
        let manager = Arc::new(Mutex::new(restored));
        let second = attach_test_stream(&manager, &streams, 8);
        second.send(delta).unwrap();
        second.send(prompt.clone()).unwrap();
        second.send(prompt).unwrap();
        second
            .send(frame(json!({"type": "text_delta", "text": "B"})))
            .unwrap();
        second.send(BridgeStreamFrame::Closed).unwrap();
        second.closed().await;

        let mut restored = AgentManager::load_or_new(&path);
        std::fs::remove_file(path).unwrap();
        let conv = restored.get("c").unwrap();
        assert_eq!(conv.messages[0].content, "AB");
        assert_eq!(conv.pending_permissions.len(), 1);
        assert_eq!(conv.pending_permissions[0].channel, 8);
        assert_eq!(restored.after_seq("c", "t"), 2);
        restored.set_active_turn_and_channel("c", Some("next".into()), Some(9));
        assert_eq!(restored.after_seq("c", "next"), 0);
    }

    #[tokio::test]
    async fn reports_truncated_replay_without_resetting_the_cursor() {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let streams = Arc::new(Mutex::new(HashMap::new()));
        let stream = attach_test_stream(&manager, &streams, 7);
        for event in [
            json!({"seq": 4, "event": {"type": "text_delta", "text": "A"}}),
            json!({"seq": 0, "event": {"type": "events_truncated", "dropped_before_seq": 9}}),
        ] {
            stream.send(frame(event)).unwrap();
        }
        stream.send(BridgeStreamFrame::Closed).unwrap();
        stream.closed().await;
        let guard = manager.lock().unwrap();
        assert_eq!(guard.after_seq("c", "t"), 4);
        let conv = guard.get("c").unwrap();
        assert_eq!(conv.messages[1].level, Some(SystemNoticeLevel::Warning));
    }

    #[tokio::test]
    async fn replaced_stream_cannot_project_or_clear_reattached_channel() {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let streams = Arc::new(Mutex::new(HashMap::new()));
        let stale = attach_test_stream(&manager, &streams, 7);
        let closed = attach_test_stream(&manager, &streams, 7);
        let current = attach_test_stream(&manager, &streams, 7);
        stale
            .send(frame(
                json!({"seq": 5, "event": {"type": "turn_completed"}}),
            ))
            .unwrap();
        closed.send(BridgeStreamFrame::Closed).unwrap();
        stale.closed().await;
        closed.closed().await;
        assert!(streams.lock().unwrap().contains_key("c"));
        assert_eq!(
            manager.lock().unwrap().get("c").unwrap().active_channel,
            Some(7)
        );
        current
            .send(frame(
                json!({"seq": 1, "event": {"type": "text_delta", "text": "new"}}),
            ))
            .unwrap();
        current.send(BridgeStreamFrame::Closed).unwrap();
        current.closed().await;
        let conv = manager.lock().unwrap().get("c").unwrap();
        assert_eq!(conv.messages[0].content, "new");
        assert_eq!(conv.turn_state, Some(AgentTurnState::Running));
        assert!(conv.active_channel.is_none());
    }

    #[test]
    fn coalesces_assistant_deltas_per_turn() {
        let mut mgr = AgentManager::new();
        let (turn_id, _) = mgr.record_user_turn("c1", None, Some("coder".into()), "hi".into());
        mgr.append_assistant_thinking("c1", &turn_id, "Let me ", Some(120));
        mgr.append_assistant_thinking("c1", &turn_id, "check.", Some(450));
        mgr.append_assistant_delta("c1", &turn_id, "Hello ");
        mgr.append_assistant_delta("c1", &turn_id, "world!");

        let conv = mgr.get("c1").unwrap();
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[1].thinking.as_deref(), Some("Let me check."));
        assert_eq!(conv.messages[1].thinking_duration_ms, Some(450));
        assert_eq!(conv.messages[1].content, "Hello world!");
        assert_eq!(conv.title, "hi");
    }

    #[test]
    fn splits_assistant_segments_when_process_resumes_after_text() {
        let mut mgr = AgentManager::new();
        let (turn_id, _) = mgr.record_user_turn("c1", None, None, "investigate".into());

        // Phase 1: thinking + tool -> narrative text
        mgr.append_assistant_thinking("c1", &turn_id, "First thought.", Some(200));
        mgr.upsert_tool_step(
            "c1",
            &turn_id,
            ToolStep {
                id: Some("call-1".into()),
                kind: "command".into(),
                label: "git log".into(),
                target: None,
                meta: None,
                command: Some("git log -n 5".into()),
                output: None,
                detail: String::new(),
                status: "running".into(),
                ..Default::default()
            },
        );
        mgr.upsert_tool_step(
            "c1",
            &turn_id,
            ToolStep {
                id: Some("call-1".into()),
                kind: "command".into(),
                label: "git log".into(),
                target: None,
                meta: None,
                command: Some("git log -n 5".into()),
                output: Some("abc123".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
        );
        mgr.append_assistant_delta("c1", &turn_id, "I will inspect commit abc123 next.");

        // Phase 2: new tool calls after narrative text start a new assistant segment
        mgr.upsert_tool_step(
            "c1",
            &turn_id,
            ToolStep {
                id: Some("call-2".into()),
                kind: "command".into(),
                label: "git show".into(),
                target: None,
                meta: None,
                command: Some("git show abc123".into()),
                output: Some("diff...".into()),
                detail: String::new(),
                status: "done".into(),
                ..Default::default()
            },
        );
        mgr.append_assistant_delta("c1", &turn_id, "Root cause found.");

        let conv = mgr.get("c1").unwrap();
        assert_eq!(conv.messages.len(), 3);
        assert_eq!(conv.messages[1].steps.len(), 1);
        assert_eq!(conv.messages[1].steps[0].status, "done");
        assert_eq!(
            conv.messages[1].content,
            "I will inspect commit abc123 next."
        );
        assert_eq!(conv.messages[2].steps.len(), 1);
        assert_eq!(conv.messages[2].steps[0].id.as_deref(), Some("call-2"));
        assert_eq!(conv.messages[2].content, "Root cause found.");
    }

    #[test]
    fn tracks_active_session_and_recents_order() {
        let mut mgr = AgentManager::new();
        assert!(mgr.sessions().is_empty());

        let (_, c1) = mgr.record_user_turn("s1", None, None, "First prompt".into());
        assert_eq!(mgr.active_conversation_id(), "s1");
        assert_eq!(c1.title, "First prompt");

        let new_draft = mgr.create_new_session(None);
        assert_ne!(new_draft.id, "s1");
        assert!(new_draft.messages.is_empty());
        assert_eq!(mgr.sessions().len(), 1);

        let new_id = new_draft.id.clone();
        mgr.record_user_turn(&new_id, None, None, "Second prompt".into());
        let recents = mgr.sessions();
        assert_eq!(recents.len(), 2);
        assert_eq!(recents[0].id, new_id);
        assert_eq!(recents[1].id, "s1");

        mgr.select_session(Some("s1"), None);
        assert_eq!(mgr.active_conversation_id(), "s1");

        assert!(mgr.delete_session("s1"));
        assert_ne!(mgr.active_conversation_id(), "s1");
        assert_eq!(mgr.sessions().len(), 1);
    }

    #[tokio::test]
    async fn agent_module_handles_send_switch_and_delete_via_registry() {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let mut reg = HostRegistry::new();
        reg.register_module(&AgentModule::new(
            Arc::clone(&manager),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            None,
            notify,
        ));

        let init = reg
            .call(host_methods::AGENT_ACTIVE_GET, json!({}))
            .await
            .unwrap();
        assert_eq!(init["sessions"].as_array().unwrap().len(), 0);
        let first_id = init["activeConversationId"].as_str().unwrap().to_string();

        let sent = reg
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": first_id, "text": "Hello agent" }),
            )
            .await
            .unwrap();
        assert_eq!(
            sent["conversation"]["messages"].as_array().unwrap().len(),
            2
        );
        assert_eq!(sent["conversation"]["turn_state"], "completed");
        assert!(sent["conversation"]["context_tokens"].as_u64().unwrap() > 0);
        assert_eq!(
            sent["conversation"]["messages"][1]["steps"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            sent["conversation"]["messages"][1]["steps"][0]["kind"],
            "command"
        );
        assert_eq!(
            sent["conversation"]["messages"][1]["steps"][1]["kind"],
            "read"
        );

        let updated = reg
            .call(
                host_methods::AGENT_UPDATE,
                json!({
                    "conversationId": first_id,
                    "title": "Merge conflict analysis",
                    "permissionMode": "auto",
                    "branch": "test"
                }),
            )
            .await
            .unwrap();
        assert_eq!(updated["conversation"]["title"], "Merge conflict analysis");
        assert_eq!(updated["conversation"]["permission_mode"], "auto");
        assert_eq!(updated["conversation"]["branch"], "test");

        let after_send = reg
            .call(host_methods::AGENT_ACTIVE_GET, json!({}))
            .await
            .unwrap();
        assert_eq!(after_send["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(
            after_send["sessions"][0]["title"],
            "Merge conflict analysis"
        );

        let created = reg
            .call(
                host_methods::AGENT_ACTIVE_SET,
                json!({ "conversationId": null }),
            )
            .await
            .unwrap();
        let second_id = created["activeConversationId"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(second_id, first_id);
        assert_eq!(
            created["conversation"]["messages"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        let deleted = reg
            .call(
                host_methods::AGENT_DELETE,
                json!({ "conversationId": first_id }),
            )
            .await
            .unwrap();
        assert_eq!(deleted["deleted"], true);
        assert_eq!(deleted["sessions"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn seeds_showcase_session_for_local_preview() {
        let mut mgr = AgentManager::new();
        let mut projects = ProjectStore::new();
        let mut bots = BotStore::new();

        mgr.seed_showcase_session(&mut projects, &mut bots);

        assert_eq!(mgr.sessions().len(), 1);
        let active = mgr.active_conversation();
        assert_eq!(active.title, "上次合并冲突原因");
        assert_eq!(active.branch.as_deref(), Some("test"));
        assert_eq!(active.diff_added, 11_543);
        assert_eq!(active.diff_removed, 408);
        assert_eq!(active.messages.len(), 4);
        assert_eq!(active.messages[1].steps.len(), 12);
        assert!(active.messages[3].steps.len() >= 10);
        assert_eq!(projects.list().len(), 1);
        assert_eq!(bots.list().len(), 2);
    }

    #[tokio::test]
    async fn agent_module_bridges_session_open_turn_start_stream_and_approval() {
        use crate::bridge::{
            BoxFuture, Bridge, BridgeStream, BridgeStreamFrame, BridgeStreamOutgoing, DomainEvent,
            TurnControlDecision,
        };
        use tokio::sync::{broadcast, mpsc};

        struct MockBridge {
            calls: Arc<Mutex<Vec<(String, Value)>>>,
            stream_in_tx: Arc<Mutex<Option<mpsc::UnboundedSender<BridgeStreamFrame>>>>,
            stream_out_rx: Arc<Mutex<Option<mpsc::UnboundedReceiver<BridgeStreamOutgoing>>>>,
            events_tx: broadcast::Sender<DomainEvent>,
        }

        impl Bridge for MockBridge {
            fn name(&self) -> &'static str {
                "mock"
            }
            fn endpoint(&self) -> String {
                "local://m_test".into()
            }
            fn rpc(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((method.to_string(), params));
                let m = method.to_string();
                Box::pin(async move {
                    match m.as_str() {
                        "agent.profile_list" => Ok(json!({
                            "machine_id": "m_test",
                            "items": [{
                                "profile_id": "claude",
                                "available": true,
                                "auth_status": "ready"
                            }]
                        })),
                        "agent.session_open" => Ok(json!({
                            "session_id": "as_123",
                            "machine_id": "m_test",
                            "profile_id": "claude"
                        })),
                        "agent.turn_start" => Ok(json!({
                            "turn_id": "at_456",
                            "session_id": "as_123",
                            "state": "running"
                        })),
                        _ => Ok(json!({})),
                    }
                })
            }
            fn open_stream(
                &self,
                method: &str,
                params: Value,
            ) -> BoxFuture<'_, anyhow::Result<BridgeStream>> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((method.to_string(), params));
                let (out_tx, out_rx) = mpsc::unbounded_channel();
                let (in_tx, in_rx) = mpsc::unbounded_channel();
                *self.stream_in_tx.lock().unwrap() = Some(in_tx);
                *self.stream_out_rx.lock().unwrap() = Some(out_rx);
                Box::pin(async move { Ok(BridgeStream::new(7, out_tx, in_rx)) })
            }
            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: TurnControlDecision,
            ) -> BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn attach_stream(&self, _channel: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                mpsc::unbounded_channel().1
            }
            fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
                self.events_tx.subscribe()
            }
            fn poll_events(&self) -> BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async { Ok(json!({})) })
            }
        }

        let (events_tx, _) = broadcast::channel(16);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let stream_in_tx = Arc::new(Mutex::new(None));
        let stream_out_rx = Arc::new(Mutex::new(None));
        let mock = Arc::new(MockBridge {
            calls: Arc::clone(&calls),
            stream_in_tx: Arc::clone(&stream_in_tx),
            stream_out_rx: Arc::clone(&stream_out_rx),
            events_tx,
        });

        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let mut reg = HostRegistry::new();
        reg.register_module(&AgentModule::new(
            Arc::clone(&manager),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            Some(mock as Arc<dyn Bridge>),
            notify,
        ));

        let sent = reg
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": "c_bridge", "text": "Run check", "effort": "high" }),
            )
            .await
            .unwrap();
        assert_eq!(sent["turnId"], "at_456");

        // Verify exact standard sheepcote RPC sequence
        {
            let recorded = calls.lock().unwrap();
            let methods: Vec<&str> = recorded.iter().map(|(m, _)| m.as_str()).collect();
            assert_eq!(
                methods,
                vec![
                    "agent.profile_list",
                    "agent.session_open",
                    "agent.turn_start",
                    "agent.turn_attach"
                ]
            );
            assert_eq!(recorded[2].1["session_id"], "as_123");
            assert_eq!(recorded[2].1["prompt"][0]["type"], "text");
            assert_eq!(recorded[2].1["effort"], "high");
        }

        // Push streaming frames (session_bound, thought_delta, text_delta, tool_call, permission_requested)
        let in_tx = stream_in_tx.lock().unwrap().clone().unwrap();
        for ev in [
            json!({
                "seq": 1,
                "timestamp_ms": 1,
                "event": {
                    "type": "session_bound",
                    "native_session_id": "ns_1",
                    "capabilities": {},
                    "models": {
                        "current_model_id": "claude-sonnet-4",
                        "available_models": [
                            { "model_id": "claude-sonnet-4", "name": "Claude Sonnet 4" },
                            { "model_id": "claude-opus-4", "name": "Claude Opus 4" }
                        ]
                    },
                    "config_options": [
                        {
                            "id": "thought_level",
                            "name": "Thought Level",
                            "category": "thought_level",
                            "current_value": "medium",
                            "options": [
                                { "value": "low", "name": "Low" },
                                { "value": "medium", "name": "Medium" },
                                { "value": "high", "name": "High" },
                                { "value": "max", "name": "Max" }
                            ]
                        }
                    ]
                }
            }),
            json!({ "seq": 2, "timestamp_ms": 2, "event": { "type": "thought_delta", "text": "Inspecting workspace..." } }),
            json!({ "seq": 3, "timestamp_ms": 3, "event": { "type": "text_delta", "text": "Hello " } }),
            json!({ "seq": 4, "timestamp_ms": 4, "event": { "type": "tool_call", "tool_call_id": "tc_1", "kind": "read", "title": "Read main.rs", "status": "completed" } }),
            json!({ "seq": 5, "timestamp_ms": 5, "event": { "type": "permission_requested", "request_id": "perm_1", "title": "Run cargo test", "options": [{ "option_id": "allow", "name": "Allow" }] } }),
        ] {
            in_tx
                .send(BridgeStreamFrame::Data(serde_json::to_vec(&ev).unwrap()))
                .unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        {
            let conv = manager.lock().unwrap().get("c_bridge").unwrap();
            assert_eq!(conv.turn_state, Some(AgentTurnState::WaitingPermission));
            assert_eq!(conv.pending_permissions.len(), 1);
            assert_eq!(conv.model.as_deref(), Some("claude-sonnet-4"));
            assert_eq!(conv.available_models.len(), 2);
            assert_eq!(conv.available_models[1].model_id, "claude-opus-4");
            assert_eq!(conv.available_efforts.len(), 4);
            assert_eq!(conv.available_efforts[3].value, "max");
            assert_eq!(conv.effort.as_deref(), Some("medium"));
            assert_eq!(
                conv.messages[1].thinking.as_deref(),
                Some("Inspecting workspace...")
            );
            assert!(conv.messages[1].thinking_duration_ms.is_some());
            assert_eq!(conv.messages[1].content, "Hello ");
            assert!(conv.messages[1].steps.is_empty());
            assert_eq!(conv.messages.len(), 3);
            assert_eq!(conv.messages[2].steps.len(), 1);
            assert_eq!(conv.messages[2].steps[0].kind, "read");
        }

        // Approve via v1.agent.approve and verify it flows over the session-bound BridgeStream
        reg.call(
            host_methods::AGENT_APPROVE,
            json!({ "conversationId": "c_bridge", "requestId": "perm_1", "allow": true }),
        )
        .await
        .unwrap();

        let mut out_rx = stream_out_rx.lock().unwrap().take().unwrap();
        match out_rx.recv().await {
            Some(BridgeStreamOutgoing::TurnDecision(TurnControlDecision::PermissionResponse {
                request_id,
                allow,
                ..
            })) => {
                assert_eq!(request_id, "perm_1");
                assert!(allow);
            }
            other => panic!("expected PermissionResponse over BridgeStream, got {other:?}"),
        }

        // Complete turn
        in_tx
            .send(BridgeStreamFrame::Data(
                serde_json::to_vec(&json!({
                    "seq": 6,
                    "timestamp_ms": 6,
                    "event": { "type": "turn_completed", "stop_reason": "end_turn", "final_text": "Hello world" }
                }))
                .unwrap(),
            ))
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        let final_conv = manager.lock().unwrap().get("c_bridge").unwrap();
        assert_eq!(final_conv.turn_state, Some(AgentTurnState::Completed));
        assert!(final_conv.pending_permissions.is_empty());
        assert!(final_conv.active_channel.is_none());
    }

    #[tokio::test]
    async fn agent_module_steers_running_turn_via_turn_steer() {
        use crate::bridge::{
            BoxFuture, Bridge, BridgeStream, BridgeStreamFrame, BridgeStreamOutgoing, DomainEvent,
            TurnControlDecision,
        };
        use tokio::sync::{broadcast, mpsc};

        struct SteerMockBridge {
            calls: Arc<Mutex<Vec<(String, Value)>>>,
            stream_txs: Arc<Mutex<Vec<mpsc::UnboundedSender<BridgeStreamFrame>>>>,
            events_tx: broadcast::Sender<DomainEvent>,
        }

        impl Bridge for SteerMockBridge {
            fn name(&self) -> &'static str {
                "sheepcote-steer-mock"
            }
            fn endpoint(&self) -> String {
                "local://m_local".into()
            }
            fn rpc(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
                let method = method.to_string();
                self.calls.lock().unwrap().push((method.clone(), params));
                Box::pin(async move {
                    match method.as_str() {
                        "agent.profile_list" => Ok(json!({
                            "machine_id": "m_local",
                            "items": [{ "profile_id": "claude-code", "available": true, "auth_status": "authenticated" }]
                        })),
                        "agent.session_open" => Ok(
                            json!({ "session_id": "as_steer", "machine_id": "m_local", "profile_id": "claude-code" }),
                        ),
                        "agent.turn_start" => Ok(
                            json!({ "turn_id": "at_1", "session_id": "as_steer", "state": "running" }),
                        ),
                        "agent.turn_steer" => Ok(json!({
                            "turn_id": "at_2",
                            "session_id": "as_steer",
                            "interrupted_turn_id": "at_1",
                            "mode": "restarted"
                        })),
                        other => anyhow::bail!("unexpected rpc: {other}"),
                    }
                })
            }
            fn open_stream(
                &self,
                method: &str,
                params: Value,
            ) -> BoxFuture<'_, anyhow::Result<BridgeStream>> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((method.to_string(), params));
                let (in_tx, in_rx) = mpsc::unbounded_channel();
                let (out_tx, _out_rx) = mpsc::unbounded_channel::<BridgeStreamOutgoing>();
                let ch = {
                    let mut list = self.stream_txs.lock().unwrap();
                    list.push(in_tx);
                    list.len() as u32
                };
                Box::pin(async move { Ok(BridgeStream::new(ch, out_tx, in_rx)) })
            }
            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: TurnControlDecision,
            ) -> BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn attach_stream(&self, _channel: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                let (_tx, rx) = mpsc::unbounded_channel();
                rx
            }
            fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
                self.events_tx.subscribe()
            }
            fn poll_events(&self) -> BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async { Ok(json!([])) })
            }
        }

        let calls = Arc::new(Mutex::new(Vec::new()));
        let stream_txs = Arc::new(Mutex::new(Vec::new()));
        let (events_tx, _) = broadcast::channel(8);
        let bridge: Arc<dyn Bridge> = Arc::new(SteerMockBridge {
            calls: Arc::clone(&calls),
            stream_txs: Arc::clone(&stream_txs),
            events_tx,
        });

        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let mut reg = HostRegistry::new();
        reg.register_module(&AgentModule::new(
            Arc::clone(&manager),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            Some(bridge),
            notify,
        ));

        // 1) Start initial turn at_1
        reg.call(
            host_methods::AGENT_SEND,
            json!({ "conversationId": "c_steer", "text": "first prompt" }),
        )
        .await
        .unwrap();

        // 2) Steer while at_1 is still running -> calls agent.turn_steer and attaches at_2
        let steered = reg
            .call(
                host_methods::AGENT_STEER,
                json!({ "conversationId": "c_steer", "text": "actually do B" }),
            )
            .await
            .unwrap();
        assert_eq!(steered["turnId"], "at_2");
        assert_eq!(steered["mode"], "restarted");
        assert_eq!(steered["interruptedTurnId"], "at_1");

        {
            let recorded = calls.lock().unwrap();
            let steer_call = recorded
                .iter()
                .find(|(m, _)| m == "agent.turn_steer")
                .unwrap();
            assert_eq!(steer_call.1["delivery"], "steer");
            assert_eq!(steer_call.1["session_id"], "as_steer");
        }

        // 3) Old turn at_1 settles with stop_reason = "steered" and closes: must NOT clobber at_2!
        let (tx1, tx2) = {
            let list = stream_txs.lock().unwrap();
            (list[0].clone(), list[1].clone())
        };
        tx1.send(BridgeStreamFrame::Data(
            serde_json::to_vec(&json!({
                "seq": 1,
                "timestamp_ms": 1,
                "event": { "type": "turn_completed", "stop_reason": "steered", "final_text": "" }
            }))
            .unwrap(),
        ))
        .unwrap();
        drop(tx1);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        {
            let conv = manager.lock().unwrap().get("c_steer").unwrap();
            assert_eq!(conv.active_turn_id.as_deref(), Some("at_2"));
            assert_eq!(conv.turn_state, Some(AgentTurnState::Running));
        }

        // 4) New turn at_2 streams text and completes cleanly
        tx2.send(BridgeStreamFrame::Data(
            serde_json::to_vec(&json!({
                "seq": 1,
                "timestamp_ms": 2,
                "event": { "type": "text_delta", "text": "Done B" }
            }))
            .unwrap(),
        ))
        .unwrap();
        tx2.send(BridgeStreamFrame::Data(
            serde_json::to_vec(&json!({
                "seq": 2,
                "timestamp_ms": 3,
                "event": { "type": "turn_completed", "stop_reason": "end_turn", "final_text": "Done B" }
            }))
            .unwrap(),
        ))
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        let final_conv = manager.lock().unwrap().get("c_steer").unwrap();
        assert_eq!(final_conv.turn_state, Some(AgentTurnState::Completed));
        assert_eq!(final_conv.messages.last().unwrap().content, "Done B");
    }

    #[test]
    fn next_update_seq_is_monotonic_epoch_ms() {
        let a = next_update_seq();
        let b = next_update_seq();
        assert!(a >= 1_700_000_000_000, "expected epoch ms, got {a}");
        assert!(b > a, "expected strictly monotonic timestamps: {a} -> {b}");
    }

    #[test]
    fn push_system_notice_sets_role_and_level() {
        let mut mgr = AgentManager::new();
        mgr.push_system_notice("c_sys", None, SystemNoticeLevel::Info, "Switched model");
        mgr.push_system_notice(
            "c_sys",
            Some("t1"),
            SystemNoticeLevel::Warning,
            "Rate limited",
        );
        mgr.push_system_notice(
            "c_sys",
            Some("t1"),
            SystemNoticeLevel::Error,
            "Session failed",
        );

        let conv = mgr.get("c_sys").unwrap();
        assert_eq!(conv.messages.len(), 3);
        assert_eq!(conv.messages[0].role, MessageRole::System);
        assert_eq!(conv.messages[0].level, Some(SystemNoticeLevel::Info));
        assert_eq!(conv.messages[1].level, Some(SystemNoticeLevel::Warning));
        assert_eq!(conv.messages[2].level, Some(SystemNoticeLevel::Error));

        let serialized = serde_json::to_value(&conv.messages[1]).unwrap();
        assert_eq!(serialized["role"], "system");
        assert_eq!(serialized["level"], "warning");
    }

    #[tokio::test]
    async fn stream_consumer_maps_extension_ui_notify_and_notice_events() {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<BridgeStreamFrame>();
        let (client_tx, _client_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::bridge::BridgeStreamOutgoing>();
        let stream = BridgeStream::new(7, client_tx, rx);

        spawn_turn_stream_consumer(
            "c_notify".into(),
            "t_notify".into(),
            stream,
            Arc::clone(&manager),
            Arc::clone(&snapshots),
            Arc::clone(&active_streams),
            Arc::new(|| {}),
        );

        for payload in [
            json!({
                "type": "extension_ui_request",
                "method": "notify",
                "message": "You switched to model gpt-5.3-codex.",
                "notifyType": "info"
            }),
            json!({
                "seq": 2,
                "event": {
                    "type": "extension_ui_request",
                    "method": "notify",
                    "message": "Context nearly full",
                    "notifyType": "warning"
                }
            }),
            json!({
                "seq": 3,
                "event": {
                    "type": "notice",
                    "severity": "error",
                    "title": "Upstream disconnected"
                }
            }),
            json!({
                "seq": 4,
                "event": { "type": "turn_completed", "stop_reason": "end_turn", "final_text": "" }
            }),
        ] {
            tx.send(BridgeStreamFrame::Data(
                serde_json::to_vec(&payload).unwrap(),
            ))
            .unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        let conv = manager.lock().unwrap().get("c_notify").unwrap();
        assert_eq!(conv.messages.len(), 3);
        assert_eq!(conv.messages[0].role, MessageRole::System);
        assert_eq!(conv.messages[0].level, Some(SystemNoticeLevel::Info));
        assert_eq!(
            conv.messages[0].content,
            "You switched to model gpt-5.3-codex."
        );
        assert_eq!(conv.messages[1].level, Some(SystemNoticeLevel::Warning));
        assert_eq!(conv.messages[1].content, "Context nearly full");
        assert_eq!(conv.messages[2].level, Some(SystemNoticeLevel::Error));
        assert_eq!(conv.messages[2].content, "Upstream disconnected");
    }

    #[tokio::test]
    async fn dev_session_prompt_is_injected_only_for_authorized_conversations() {
        use crate::bridge::{BoxFuture, DomainEvent};
        use tokio::sync::broadcast;

        struct DevPromptBridge {
            calls: Arc<Mutex<Vec<(String, Value)>>>,
            events_tx: broadcast::Sender<DomainEvent>,
        }
        impl Bridge for DevPromptBridge {
            fn name(&self) -> &'static str {
                "dev-prompt-mock"
            }
            fn endpoint(&self) -> String {
                "local://m_local".into()
            }
            fn rpc(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
                let method = method.to_string();
                self.calls.lock().unwrap().push((method.clone(), params));
                Box::pin(async move {
                    match method.as_str() {
                        "agent.profile_list" => Ok(json!({
                            "machine_id": "m_local",
                            "items": [{ "profile_id": "claude-code", "available": true, "auth_status": "authenticated" }]
                        })),
                        "agent.session_open" => Ok(
                            json!({ "session_id": "as_dev", "machine_id": "m_local", "profile_id": "claude-code" }),
                        ),
                        "agent.turn_start" => Ok(
                            json!({ "turn_id": "at_dev", "session_id": "as_dev", "state": "running" }),
                        ),
                        other => anyhow::bail!("unexpected rpc: {other}"),
                    }
                })
            }
            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> BoxFuture<'_, anyhow::Result<BridgeStream>> {
                let (_in_tx, in_rx) = mpsc::unbounded_channel();
                let (out_tx, _out_rx) = mpsc::unbounded_channel::<BridgeStreamOutgoing>();
                Box::pin(async move { Ok(BridgeStream::new(1, out_tx, in_rx)) })
            }
            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: TurnControlDecision,
            ) -> BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn attach_stream(&self, _channel: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                let (_tx, rx) = mpsc::unbounded_channel();
                rx
            }
            fn poll_events(&self) -> BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async { Ok(json!({ "events": [] })) })
            }
            fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
                self.events_tx.subscribe()
            }
        }

        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let (events_tx, _) = broadcast::channel(8);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let bridge: Arc<dyn Bridge> = Arc::new(DevPromptBridge {
            calls: Arc::clone(&calls),
            events_tx,
        });
        let module = AgentModule::new(
            Arc::clone(&manager),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            Some(bridge),
            Arc::new(|| {}),
        );
        let mut registry = HostRegistry::new();
        registry.register_module(&module);

        // 1) 未授权普通会话不注入 DevTools 提示
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": "c_normal", "text": "hello normal" }),
            )
            .await
            .unwrap();

        // 2) 仅对已授权会话注入 Skill/SDK 路径与目标提示
        manager.lock().unwrap().set_dev_session_context(
            "c_dev",
            DevSessionPromptContext {
                instance_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
                view_id: "01ARZ3NDEKTSV4RRFFQ69G5FAW".into(),
                block_id: "toolbox".into(),
                scope: "inspect,draft,preview".into(),
                sdk_path: PathBuf::from("/tmp/ewe/ewe.d.ts"),
                skill_path: PathBuf::from("/tmp/ewe/skills/mod-evolution/SKILL.md"),
                handle_path: Some(PathBuf::from("/tmp/ewe/run/secret-handle-1.json")),
            },
        );
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": "c_dev", "text": "build stats mod" }),
            )
            .await
            .unwrap();

        // 3) 撤销授权后立即停止注入
        manager.lock().unwrap().clear_dev_session_context("c_dev");
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": "c_dev", "text": "after revoke" }),
            )
            .await
            .unwrap();

        let calls = calls.lock().unwrap();
        let turn_prompts: Vec<String> = calls
            .iter()
            .filter(|(method, _)| method == "agent.turn_start")
            .map(|(_, params)| params["prompt"][0]["text"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(turn_prompts.len(), 3);
        assert!(!turn_prompts[0].contains("[DevTools Session]"));
        assert!(turn_prompts[1].contains("[DevTools Session]"));
        assert!(turn_prompts[1].contains("instanceId=01ARZ3NDEKTSV4RRFFQ69G5FAV"));
        assert!(turn_prompts[1].contains("viewId=01ARZ3NDEKTSV4RRFFQ69G5FAW"));
        assert!(turn_prompts[1].contains("/tmp/ewe/ewe.d.ts"));
        assert!(turn_prompts[1].contains("/tmp/ewe/skills/mod-evolution/SKILL.md"));
        assert!(turn_prompts[1].contains("mod-authoring, ui-spec, ui-inspect"));
        assert!(turn_prompts[1].ends_with("build stats mod"));
        assert!(!turn_prompts[2].contains("[DevTools Session]"));
    }

    #[test]
    fn reload_advances_session_seq_persists_delete_and_backs_up_corrupt_file() {
        let base = std::env::temp_dir().join(format!(
            "ewe-agent-persist-test-{}-{}",
            std::process::id(),
            next_update_seq()
        ));
        let path = base.join("conversations.json");

        {
            let mut mgr = AgentManager::load_or_new(&path);
            let _ = mgr.record_user_turn("session-42", None, None, "hello".into());
            mgr.save_to_disk();
        }
        {
            let mut reloaded = AgentManager::load_or_new(&path);
            let created = reloaded.create_new_session(None);
            let num: u64 = created
                .id
                .strip_prefix("session-")
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                num > 42,
                "new session id should advance past 42: {}",
                created.id
            );
            assert!(reloaded.delete_session("session-42"));
        }
        {
            let after_delete = AgentManager::load_or_new(&path);
            assert!(
                after_delete.get("session-42").is_none(),
                "deleted session must stay deleted after reload"
            );
        }

        // 损坏 JSON 时自动备份而非静默覆盖
        std::fs::write(&path, "not-valid-json").unwrap();
        let reloaded = AgentManager::load_or_new(&path);
        assert!(reloaded.sessions().is_empty());
        let has_backup = std::fs::read_dir(&base)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains(".corrupt."));
        assert!(has_backup, "expected corrupt conversations backup");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn agent_send_uses_target_conversation_even_if_active_tab_switches_mid_flight() {
        struct SwitchingBridge {
            manager: Arc<Mutex<AgentManager>>,
            calls: Arc<Mutex<Vec<(String, Value)>>>,
        }
        impl Bridge for SwitchingBridge {
            fn name(&self) -> &'static str {
                "switching"
            }
            fn endpoint(&self) -> String {
                "mock".into()
            }
            fn rpc(
                &self,
                method: &str,
                params: Value,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                let manager = Arc::clone(&self.manager);
                let calls = Arc::clone(&self.calls);
                let m = method.to_string();
                Box::pin(async move {
                    calls.lock().unwrap().push((m.clone(), params));
                    match m.as_str() {
                        "agent.profile_list" => Ok(json!({
                            "items": [{"profile_id": "pi-acp", "available": true, "auth_status": "ready"}]
                        })),
                        "agent.session_open" => {
                            // 模拟用户在 session_open 期间切换到另一个 auto 模式会话
                            manager.lock().unwrap().select_session(Some("conv-b"), None);
                            Ok(json!({ "session_id": "s-a" }))
                        }
                        "agent.turn_start" => Ok(json!({ "turn_id": "t-a" })),
                        _ => Ok(json!({})),
                    }
                })
            }
            fn open_stream(
                &self,
                _: &str,
                _: Value,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<BridgeStream>> {
                Box::pin(async move {
                    let (tx, _rx_out) = mpsc::unbounded_channel();
                    let (_tx_in, rx) = mpsc::unbounded_channel();
                    Ok(BridgeStream::new(1, tx, rx))
                })
            }
            fn send_turn_decision(
                &self,
                _: u32,
                _: TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async move { Ok(()) })
            }
            fn attach_stream(&self, _: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                let (_tx, rx) = mpsc::unbounded_channel();
                rx
            }
            fn subscribe_events(
                &self,
            ) -> tokio::sync::broadcast::Receiver<crate::bridge::DomainEvent> {
                let (tx, rx) = tokio::sync::broadcast::channel(4);
                drop(tx);
                rx
            }
            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async move { Ok(json!({})) })
            }
        }

        let manager = Arc::new(Mutex::new(AgentManager::new()));
        {
            let mut g = manager.lock().unwrap();
            g.update_metadata(
                "conv-a",
                None,
                Some("manual".into()),
                None,
                None,
                Some(Some("model-a".into())),
                None,
                None,
                None,
                None,
                None,
            );
            g.update_metadata(
                "conv-b",
                None,
                Some("auto".into()),
                None,
                None,
                Some(Some("model-b".into())),
                None,
                None,
                None,
                None,
                None,
            );
            g.select_session(Some("conv-a"), None);
        }
        let calls = Arc::new(Mutex::new(Vec::new()));
        let bridge: Arc<dyn Bridge> = Arc::new(SwitchingBridge {
            manager: Arc::clone(&manager),
            calls: Arc::clone(&calls),
        });
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let module = AgentModule::new(
            Arc::clone(&manager),
            Arc::new(Mutex::new(ProjectStore::new())),
            Arc::new(Mutex::new(BotStore::new())),
            Arc::clone(&snapshots),
            Some(bridge),
            Arc::new(|| {}),
        );
        let mut registry = HostRegistry::new();
        registry.register_module(&module);

        let res = registry
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": "conv-a", "text": "hi a" }),
            )
            .await
            .unwrap();
        assert_eq!(res["conversation"]["id"], "conv-a");
        let start = calls
            .lock()
            .unwrap()
            .iter()
            .find(|(m, _)| m == "agent.turn_start")
            .unwrap()
            .1
            .clone();
        assert_eq!(start["approval_mode"], "hybrid");
        assert_eq!(start["model"], "model-a");
    }

    #[tokio::test]
    async fn agent_update_sets_and_clears_active_bot_tag() {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let module = AgentModule::new(
            Arc::clone(&manager),
            Arc::new(Mutex::new(ProjectStore::new())),
            Arc::new(Mutex::new(BotStore::new())),
            Arc::clone(&snapshots),
            None,
            Arc::new(|| {}),
        );
        let mut registry = HostRegistry::new();
        registry.register_module(&module);

        let set_res = registry
            .call(
                host_methods::AGENT_UPDATE,
                json!({ "conversationId": "conv-bot", "botTag": "@ewe" }),
            )
            .await
            .unwrap();
        assert_eq!(set_res["conversation"]["active_bot_tag"], "ewe");

        let clear_res = registry
            .call(
                host_methods::AGENT_UPDATE,
                json!({ "conversationId": "conv-bot", "botTag": null }),
            )
            .await
            .unwrap();
        assert_eq!(clear_res["conversation"]["active_bot_tag"], Value::Null);
    }

    #[tokio::test]
    async fn readonly_bot_enforces_read_only_access_and_denies_write_permission() {
        struct PolicyBridge {
            runtime_dir: PathBuf,
            calls: Arc<Mutex<Vec<(String, Value)>>>,
            decisions: Arc<Mutex<Vec<TurnControlDecision>>>,
        }
        impl Bridge for PolicyBridge {
            fn name(&self) -> &'static str {
                "policy-bridge"
            }
            fn mode(&self) -> crate::bridge::BridgeMode {
                crate::bridge::BridgeMode::LocalOnly
            }
            fn endpoint(&self) -> String {
                "local".into()
            }
            fn local_runtime_dir(&self) -> Option<PathBuf> {
                Some(self.runtime_dir.clone())
            }
            fn rpc(
                &self,
                method: &str,
                params: Value,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                let m = method.to_string();
                self.calls.lock().unwrap().push((m.clone(), params));
                Box::pin(async move {
                    match m.as_str() {
                        "agent.profile_list" => Ok(json!({
                            "items": [{ "profile_id": "pi", "available": true, "auth_status": "ready" }]
                        })),
                        "agent.session_open" => Ok(json!({ "session_id": "sess-ro" })),
                        "agent.turn_start" => Ok(json!({ "turn_id": "turn-ro" })),
                        _ => Ok(json!({})),
                    }
                })
            }
            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<BridgeStream>> {
                let decisions = Arc::clone(&self.decisions);
                Box::pin(async move {
                    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
                    let (in_tx, in_rx) = mpsc::unbounded_channel();
                    tokio::spawn(async move {
                        while let Some(msg) = out_rx.recv().await {
                            if let BridgeStreamOutgoing::TurnDecision(d) = msg {
                                decisions.lock().unwrap().push(d);
                            }
                        }
                    });
                    let perm_ev = serde_json::to_vec(&json!({
                        "seq": 1,
                        "event": {
                            "type": "permission_requested",
                            "request_id": "req-edit-1",
                            "kind": "edit",
                            "title": "edit: src/main.rs"
                        }
                    }))
                    .unwrap();
                    let _ = in_tx.send(BridgeStreamFrame::Data(perm_ev));
                    let done_ev = serde_json::to_vec(&json!({
                        "seq": 2,
                        "event": { "type": "turn_completed" }
                    }))
                    .unwrap();
                    let _ = in_tx.send(BridgeStreamFrame::Data(done_ev));
                    let _ = in_tx.send(BridgeStreamFrame::Closed);
                    Ok(BridgeStream::new(9, out_tx, in_rx))
                })
            }
            fn send_turn_decision(
                &self,
                _: u32,
                _: TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async move { Ok(()) })
            }
            fn attach_stream(&self, _: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                let (_tx, rx) = mpsc::unbounded_channel();
                rx
            }
            fn subscribe_events(
                &self,
            ) -> tokio::sync::broadcast::Receiver<crate::bridge::DomainEvent> {
                let (tx, rx) = tokio::sync::broadcast::channel(4);
                drop(tx);
                rx
            }
            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async move { Ok(json!({})) })
            }
        }

        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        bots.lock().unwrap().load_builtin_ewe().unwrap();
        bots.lock().unwrap().upsert(crate::bot::Bot {
            id: "bot-auditor".into(),
            tag: "auditor".into(),
            name: "Auditor".into(),
            description: "Non-orchestrating read-only bot".into(),
            system_prompt: "Audit only".into(),
            model: None,
            model_family: None,
            tools: vec![],
            metadata: json!({
                "disallowedTools": ["write", "edit"],
                "canSpawnSubagents": false,
            }),
        });
        let tmp_dir = std::env::temp_dir().join(format!(
            "ewe-policy-bridge-{}-{}",
            std::process::id(),
            next_update_seq()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let decisions = Arc::new(Mutex::new(Vec::new()));
        let bridge: Arc<dyn Bridge> = Arc::new(PolicyBridge {
            runtime_dir: tmp_dir.clone(),
            calls: Arc::clone(&calls),
            decisions: Arc::clone(&decisions),
        });
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let module = AgentModule::new(
            Arc::clone(&manager),
            Arc::new(Mutex::new(ProjectStore::new())),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            Some(bridge),
            Arc::new(|| {}),
        );
        let mut registry = HostRegistry::new();
        registry.register_module(&module);

        // 1) Read-only orchestrator (@ewe at depth=0): session_open uses "workspace" so it can
        //    spawn workspace children without Sheepcote -32003, while turn_start strictly enforces
        //    "read_only" AND disallowed_tools still auto-denies edit permissions.
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": "conv-ewe", "botTag": "ewe", "text": "plan" }),
            )
            .await
            .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let calls_guard = calls.lock().unwrap();
        let open = calls_guard
            .iter()
            .find(|(m, _)| m == "agent.session_open")
            .unwrap()
            .1
            .clone();
        let start = calls_guard
            .iter()
            .find(|(m, _)| m == "agent.turn_start")
            .unwrap()
            .1
            .clone();
        assert_eq!(open["access"], "workspace");
        assert_eq!(start["access"], "read_only");
        assert!(
            open["mcp_servers"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|s| s["name"] == "ewe-subagent")),
            "read-only orchestrator @ewe should receive ewe-subagent MCP"
        );
        drop(calls_guard);

        let decs = decisions.lock().unwrap();
        assert!(matches!(
            decs.first(),
            Some(TurnControlDecision::PermissionResponse {
                request_id,
                allow: false,
                ..
            }) if request_id == "req-edit-1"
        ));
        drop(decs);
        let conv = manager.lock().unwrap().get("conv-ewe").unwrap();
        assert!(conv.pending_permissions.is_empty());
        assert!(conv.messages.iter().any(|m| {
            m.role == MessageRole::System && m.content.contains("自动拒绝权限请求")
        }));

        // 2) Non-orchestrating read-only bot (@auditor, canSpawnSubagents=false) keeps BOTH
        //    session_open and turn_start at "read_only".
        calls.lock().unwrap().clear();
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": "conv-auditor", "botTag": "auditor", "text": "inspect" }),
            )
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let calls_guard = calls.lock().unwrap();
        let audit_open = calls_guard
            .iter()
            .find(|(m, _)| m == "agent.session_open")
            .unwrap()
            .1
            .clone();
        let audit_start = calls_guard
            .iter()
            .find(|(m, _)| m == "agent.turn_start")
            .unwrap()
            .1
            .clone();
        assert_eq!(audit_open["access"], "read_only");
        assert_eq!(audit_start["access"], "read_only");
        assert!(
            audit_open.get("mcp_servers").is_none(),
            "non-orchestrating read-only bot @auditor must not receive ewe-subagent MCP"
        );
        drop(calls_guard);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn sync_bot_policies_restores_readonly_after_restart_and_mcp_spec_hides_handle_from_prompt() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-agent-policy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("conversations.json");
        let mut mgr = AgentManager::load_or_new(&path);
        mgr.record_user_turn("c-ro", None, Some("ewe".into()), "evaluate".into());
        mgr.mark_history_incomplete("c-ro", true);
        mgr.ensure_hosted_subagent_conversation(
            "c-ro",
            "c-coord",
            Some("turn-coord"),
            None,
            Some("@coordinator · Task"),
            None,
            None,
        );
        mgr.ensure_hosted_subagent_conversation(
            "c-coord",
            "c-exp",
            Some("turn-exp"),
            None,
            Some("Explorer"),
            None,
            None,
        );
        mgr.record_user_turn("c-audit", None, Some("auditor".into()), "audit".into());
        mgr.save_to_disk();

        let mut restored = AgentManager::load_or_new(&path);
        assert!(restored.get("c-ro").unwrap().history_incomplete);
        assert!(restored.disallowed_tools("c-ro").is_empty());
        assert!(restored.disallowed_tools("c-coord").is_empty());
        assert!(restored.disallowed_tools("c-audit").is_empty());

        let mut bots = BotStore::new();
        bots.load_builtin_ewe().unwrap();
        bots.load_builtin_coordinator().unwrap();
        bots.upsert(crate::bot::Bot {
            id: "bot-auditor".into(),
            tag: "auditor".into(),
            name: "Auditor".into(),
            description: "Non-orchestrating read-only bot".into(),
            system_prompt: "Audit only".into(),
            model: None,
            model_family: None,
            tools: vec![],
            metadata: json!({
                "disallowedTools": ["write", "edit"],
                "canSpawnSubagents": false,
            }),
        });
        restored.sync_bot_policies(&bots);
        assert_eq!(restored.disallowed_tools("c-ro"), &["write", "edit"]);
        assert_eq!(restored.session_access("c-ro"), Some("workspace"));
        assert_eq!(restored.disallowed_tools("c-coord"), &["write", "edit"]);
        assert_eq!(restored.session_access("c-coord"), Some("workspace"));
        assert_eq!(restored.disallowed_tools("c-audit"), &["write", "edit"]);
        assert_eq!(restored.session_access("c-audit"), Some("read_only"));
        assert!(
            restored.session_access("c-exp").is_none(),
            "untagged hosted leaf subagent must not have session_access overwritten to workspace"
        );

        let ctx = DevSessionPromptContext {
            instance_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
            view_id: "01ARZ3NDEKTSV4RRFFQ69G5FAW".into(),
            block_id: "toolbox".into(),
            scope: "inspect,draft,preview".into(),
            sdk_path: PathBuf::from("/tmp/ewe.d.ts"),
            skill_path: PathBuf::from("/tmp/SKILL.md"),
            handle_path: Some(PathBuf::from("/run/user/1000/ewe/agent-secret-42.handle")),
        };
        assert!(!ctx.format_prompt_section().contains("agent-secret-42"));
        let spec = ctx.mcp_server_spec().unwrap();
        assert_eq!(spec["transport"], "stdio");
        assert_eq!(spec["name"], "ewe-devtools");
        assert_eq!(
            spec["env"]["EWE_DEV_AGENT_HANDLE"],
            "/run/user/1000/ewe/agent-secret-42.handle"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn memory_index_injects_layered_scopes_for_plain_project_and_ewe_sessions() {
        struct CaptureBridge {
            prompts: Arc<Mutex<Vec<String>>>,
        }
        impl Bridge for CaptureBridge {
            fn name(&self) -> &'static str {
                "capture"
            }
            fn mode(&self) -> crate::bridge::BridgeMode {
                crate::bridge::BridgeMode::LocalOnly
            }
            fn endpoint(&self) -> String {
                "local".into()
            }
            fn rpc(
                &self,
                method: &str,
                params: Value,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                let m = method.to_string();
                let prompts = Arc::clone(&self.prompts);
                Box::pin(async move {
                    match m.as_str() {
                        "agent.profile_list" => Ok(json!({
                            "items": [{ "profile_id": "pi", "available": true, "auth_status": "ready" }]
                        })),
                        "agent.session_open" => Ok(json!({ "session_id": "s1" })),
                        "agent.turn_start" => {
                            if let Some(txt) = params["prompt"][0]["text"].as_str() {
                                prompts.lock().unwrap().push(txt.to_string());
                            }
                            Ok(json!({ "turn_id": "t1" }))
                        }
                        _ => Ok(json!({})),
                    }
                })
            }
            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<BridgeStream>> {
                Box::pin(async move {
                    let (out_tx, _out_rx) = mpsc::unbounded_channel();
                    let (in_tx, in_rx) = mpsc::unbounded_channel();
                    let _ = in_tx.send(BridgeStreamFrame::Closed);
                    Ok(BridgeStream::new(1, out_tx, in_rx))
                })
            }
            fn send_turn_decision(
                &self,
                _: u32,
                _: TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async move { Ok(()) })
            }
            fn attach_stream(&self, _: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                let (_tx, rx) = mpsc::unbounded_channel();
                rx
            }
            fn subscribe_events(
                &self,
            ) -> tokio::sync::broadcast::Receiver<crate::bridge::DomainEvent> {
                let (tx, rx) = tokio::sync::broadcast::channel(4);
                drop(tx);
                rx
            }
            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async move { Ok(json!({})) })
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "ewe-agent-mem-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let memory = Arc::new(crate::memory::MemoryStore::new(&dir));
        memory
            .apply_batch(
                crate::memory::MEMORY_SCOPE_GLOBAL,
                vec![crate::memory::MemoryOp::Add {
                    slug: "reply-concise-zh".into(),
                    kind: crate::memory::MemoryKind::Fact,
                    line: "Prefer concise Chinese replies".into(),
                    body: "Details".into(),
                    source: None,
                }],
            )
            .unwrap();
        memory
            .apply_batch(
                crate::memory::MEMORY_SCOPE_EWE,
                vec![crate::memory::MemoryOp::Add {
                    slug: "studio-right-stack".into(),
                    kind: crate::memory::MemoryKind::Decision,
                    line: "Keep Studio right stack at 380px".into(),
                    body: "Details".into(),
                    source: None,
                }],
            )
            .unwrap();
        memory
            .apply_batch(
                "proj-alpha",
                vec![crate::memory::MemoryOp::Add {
                    slug: "prefer-small-diffs".into(),
                    kind: crate::memory::MemoryKind::Decision,
                    line: "Keep diffs minimal".into(),
                    body: "Details".into(),
                    source: None,
                }],
            )
            .unwrap();

        let prompts = Arc::new(Mutex::new(Vec::new()));
        let bridge: Arc<dyn Bridge> = Arc::new(CaptureBridge {
            prompts: Arc::clone(&prompts),
        });
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        bots.lock().unwrap().load_builtin_ewe().unwrap();
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let module = AgentModule::new(
            Arc::clone(&manager),
            Arc::new(Mutex::new(ProjectStore::new())),
            bots,
            Arc::clone(&snapshots),
            Some(bridge),
            Arc::new(|| {}),
        )
        .with_memory(memory);
        let mut registry = HostRegistry::new();
        registry.register_module(&module);

        // 1) 普通对话：仅注入 global
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": "c-plain", "text": "hello" }),
            )
            .await
            .unwrap();
        // 2) 项目对话：注入 global + proj-alpha
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": "c-proj", "projectId": "proj-alpha", "text": "hello" }),
            )
            .await
            .unwrap();
        // 3) @ewe 对话：注入 global + ewe
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": "c-ewe", "botTag": "@ewe", "text": "hello" }),
            )
            .await
            .unwrap();
        // 4) @ewe + projectId="ewe"：去重，ewe 只注入一次
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": "c-ewe-dedup", "botTag": "@ewe", "projectId": "ewe", "text": "hello" }),
            )
            .await
            .unwrap();

        let captured = prompts.lock().unwrap().clone();
        assert_eq!(captured.len(), 4);

        assert!(captured[0].contains("[Global Memory Index (1/150)"));
        assert!(!captured[0].contains("[ewe Studio Memory Index"));
        assert!(!captured[0].contains("[Project Memory Index"));

        assert!(captured[1].contains("[Global Memory Index (1/150)"));
        assert!(!captured[1].contains("[ewe Studio Memory Index"));
        assert!(captured[1].contains("[Project Memory Index: proj-alpha (1/150)"));
        assert!(captured[1].contains("prefer-small-diffs [decision] — Keep diffs minimal"));

        assert!(captured[2].contains("[Global Memory Index (1/150)"));
        assert!(captured[2].contains("[ewe Studio Memory Index (1/150)"));
        assert!(captured[2].contains("studio-right-stack [decision] — Keep Studio right stack at 380px"));
        assert!(!captured[2].contains("proj-alpha"));

        assert_eq!(captured[3].matches("[ewe Studio Memory Index").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn activity_list_and_studio_fields_and_step_duration() {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let module = AgentModule::new(
            Arc::clone(&manager),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            None,
            Arc::new(|| {}),
        );
        let mut registry = HostRegistry::new();
        registry.register_module(&module);

        // 1. Update Studio tree/concluded fields via v1.agent.update
        let upd = registry
            .call(
                host_methods::AGENT_UPDATE,
                json!({
                    "conversationId": "child-1",
                    "title": "Subagent Review",
                    "parentConversationId": "session-1",
                    "roleLabel": "reviewer",
                    "concluded": true
                }),
            )
            .await
            .unwrap();
        assert_eq!(upd["conversation"]["parent_conversation_id"], "session-1");
        assert_eq!(upd["conversation"]["role_label"], "reviewer");
        assert_eq!(upd["conversation"]["concluded"], true);

        // 2. Auto duration_ms when step transitions from running -> done
        {
            let mut guard = manager.lock().unwrap();
            let turn = "turn-1".to_string();
            guard.upsert_tool_step(
                "session-1",
                &turn,
                ToolStep {
                    id: Some("step-1".into()),
                    kind: "command".into(),
                    label: "Run check".into(),
                    command: Some("cargo check".into()),
                    status: "running".into(),
                    ..Default::default()
                },
            );
            guard.upsert_tool_step(
                "session-1",
                &turn,
                ToolStep {
                    id: Some("step-1".into()),
                    kind: "command".into(),
                    label: "Run check".into(),
                    command: Some("cargo check".into()),
                    output: Some("ok".into()),
                    status: "done".into(),
                    ..Default::default()
                },
            );
            let conv = guard.get_or_create("session-1");
            let st = conv
                .messages
                .iter()
                .flat_map(|m| m.steps.iter())
                .find(|s| s.id.as_deref() == Some("step-1"))
                .unwrap();
            assert!(st.started_at.is_some());
            assert!(st.duration_ms.is_some());
            conv.turn_state = Some(AgentTurnState::Completed);
            conv.diff_added = 42;
            conv.diff_removed = 8;
        }

        // 3. v1.activity.list returns categorized items & respects filter
        let all = registry
            .call(host_methods::ACTIVITY_LIST, json!({ "limit": 50 }))
            .await
            .unwrap();
        let items = all["items"].as_array().unwrap();
        assert!(items.iter().any(|i| i["kind"] == "landed" && i["conversationId"] == "session-1"));
        assert!(items.iter().any(|i| i["kind"] == "branches" && i["conversationId"] == "child-1"));

        let only_landed = registry
            .call(
                host_methods::ACTIVITY_LIST,
                json!({ "filter": "landed", "limit": 50 }),
            )
            .await
            .unwrap();
        assert!(
            only_landed["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|i| i["kind"] == "landed")
        );
    }

    #[tokio::test]
    async fn embedded_subagent_auto_creates_child_conversation_routes_scoped_events_permissions_and_converges()
    {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let on_changed: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let mut registry = HostRegistry::new();
        AgentModule::new_with_streams(
            Arc::clone(&manager),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            None,
            Arc::clone(&active_streams),
            Arc::clone(&on_changed),
        )
        .register(&mut registry);

        let (turn_id, _) = manager.lock().unwrap().record_user_turn(
            "parent-1",
            Some("proj-1".into()),
            Some("ewe".into()),
            "Delegate audit".into(),
        );
        // Simulate @ewe parent read-only policy; child subagent permissions must NOT be auto-denied by parent's policy.
        manager
            .lock()
            .unwrap()
            .set_disallowed_tools("parent-1", vec!["write".into(), "edit".into()]);

        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let stream = BridgeStream::new(9, out_tx, in_rx);
        spawn_turn_stream_consumer(
            "parent-1".into(),
            turn_id.clone(),
            stream,
            Arc::clone(&manager),
            Arc::clone(&snapshots),
            Arc::clone(&active_streams),
            Arc::clone(&on_changed),
        );

        let send_env = |v: Value| {
            in_tx
                .send(BridgeStreamFrame::Data(serde_json::to_vec(&v).unwrap()))
                .unwrap();
        };

        // 1. Parent invokes subagent tool_call with JSON input_summary
        send_env(json!({
            "seq": 1,
            "timestamp_ms": 1000,
            "event": {
                "type": "tool_call",
                "tool_call_id": "tc_sub_1",
                "kind": "task",
                "title": "Run subagent",
                "status": "in_progress",
                "input_summary": "{\"subagent_type\":\"Explorer\",\"description\":\"Audit auth\",\"prompt\":\"Inspect auth.rs\"}"
            }
        }));
        // 2. Scoped child text_delta + nested tool_call + scoped permission_requested
        send_env(json!({
            "seq": 2,
            "timestamp_ms": 1001,
            "scope_tool_call_id": "tc_sub_1",
            "event": { "type": "text_delta", "text": "Checking auth..." }
        }));
        send_env(json!({
            "seq": 3,
            "timestamp_ms": 1002,
            "scope_tool_call_id": "tc_sub_1",
            "event": {
                "type": "tool_call",
                "tool_call_id": "tc_child_read",
                "kind": "read",
                "title": "Read auth.rs",
                "status": "completed"
            }
        }));
        send_env(json!({
            "seq": 4,
            "timestamp_ms": 1003,
            "scope_tool_call_id": "tc_sub_1",
            "event": {
                "type": "permission_requested",
                "request_id": "perm_child_1",
                "tool_call_id": "tc_child_edit",
                "title": "Edit auth.rs",
                "kind": "edit",
                "options": [{ "option_id": "allow_once", "name": "Allow once", "kind": "allow_once" }]
            }
        }));
        // 3. Second subagent without scoped deltas: streams via tool_call_content_chunk
        send_env(json!({
            "seq": 5,
            "timestamp_ms": 1004,
            "event": {
                "type": "tool_call",
                "tool_call_id": "tc_sub_2",
                "kind": "subagent",
                "title": "Summarize diff",
                "status": "in_progress"
            }
        }));
        send_env(json!({
            "seq": 6,
            "timestamp_ms": 1005,
            "event": {
                "type": "tool_call_content_chunk",
                "tool_call_id": "tc_sub_2",
                "text": "Summary part 1",
                "diff": false
            }
        }));

        let child1_id = "sub:parent-1:tc_sub_1";
        let child2_id = "sub:parent-1:tc_sub_2";
        // Wait for async consumer to process through seq 6
        for _ in 0..50 {
            let ready = manager
                .lock()
                .unwrap()
                .get("parent-1")
                .is_some_and(|c| c.projected_seq >= 6);
            if ready {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        {
            let guard = manager.lock().unwrap();
            let parent = guard.get("parent-1").unwrap();
            // Parent text must not be polluted by scoped child text
            assert!(parent.messages.iter().all(|m| !m.content.contains("Checking auth")));
            let step1 = parent
                .messages
                .iter()
                .flat_map(|m| &m.steps)
                .find(|s| s.id.as_deref() == Some("tc_sub_1"))
                .expect("parent subagent step");
            assert_eq!(step1.child_conversation_id.as_deref(), Some(child1_id));
            assert_eq!(step1.status, "blocked");

            let child1 = guard.get(child1_id).expect("child1 auto-created");
            assert_eq!(child1.parent_conversation_id.as_deref(), Some("parent-1"));
            assert_eq!(child1.title, "Audit auth");
            assert_eq!(child1.role_label.as_deref(), Some("Explorer"));
            assert_eq!(child1.messages[0].role, MessageRole::User);
            assert_eq!(child1.messages[0].content, "Inspect auth.rs");
            assert!(
                child1
                    .messages
                    .iter()
                    .any(|m| m.role == MessageRole::Assistant && m.content == "Checking auth...")
            );
            assert!(
                child1
                    .messages
                    .iter()
                    .flat_map(|m| &m.steps)
                    .any(|s| s.id.as_deref() == Some("tc_child_read"))
            );
            assert_eq!(child1.pending_permissions.len(), 1);
            assert_eq!(child1.pending_permissions[0].request_id, "perm_child_1");

            let child2 = guard.get(child2_id).expect("child2 auto-created");
            assert!(
                child2
                    .messages
                    .iter()
                    .any(|m| m.role == MessageRole::Assistant && m.content == "Summary part 1")
            );
        }

        // 4. Sending a message into EmbeddedReadOnly child must be rejected
        let send_err = registry
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": child1_id, "text": "hello" }),
            )
            .await;
        assert!(send_err.is_err());

        // 5. Approving child1's permission routes PermissionResponse over parent's BridgeStream
        let reply = registry
            .call(
                host_methods::AGENT_APPROVE,
                json!({ "conversationId": child1_id, "requestId": "perm_child_1", "allow": true }),
            )
            .await
            .unwrap();
        assert_eq!(reply["ok"], true);
        match out_rx.try_recv().ok() {
            Some(BridgeStreamOutgoing::TurnDecision(
                TurnControlDecision::PermissionResponse {
                    request_id, allow, ..
                },
            )) => {
                assert_eq!(request_id, "perm_child_1");
                assert!(allow);
            }
            other => panic!("expected PermissionResponse over parent stream, got {other:?}"),
        }
        {
            let guard = manager.lock().unwrap();
            let parent = guard.get("parent-1").unwrap();
            let step1 = parent
                .messages
                .iter()
                .flat_map(|m| &m.steps)
                .find(|s| s.id.as_deref() == Some("tc_sub_1"))
                .unwrap();
            assert_eq!(step1.status, "running");
        }

        // 6. Parent turn_completed converges still-running embedded child conversations
        send_env(json!({
            "seq": 7,
            "timestamp_ms": 1006,
            "event": {
                "type": "turn_completed",
                "stop_reason": "end_turn",
                "final_text": "All done",
                "duration_ms": 50
            }
        }));
        for _ in 0..50 {
            if manager.lock().unwrap().get("parent-1").unwrap().turn_state
                == Some(AgentTurnState::Completed)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        {
            let mut guard = manager.lock().unwrap();
            assert_eq!(
                guard.get(child1_id).unwrap().turn_state,
                Some(AgentTurnState::Completed)
            );
            assert_eq!(
                guard.get(child2_id).unwrap().turn_state,
                Some(AgentTurnState::Completed)
            );
            // 7. Deleting parent cascades to embedded children
            assert!(guard.delete_session("parent-1"));
            assert!(guard.get(child1_id).is_none());
            assert!(guard.get(child2_id).is_none());
        }
    }

    #[tokio::test]
    async fn hosted_subagent_lazy_attach_permission_wakeup_serial_catchup_evicted_backfill_and_cascade_cancel()
    {
        struct HostedMockBridge {
            rpc_calls: Arc<Mutex<Vec<(String, Value)>>>,
            attach_calls: Arc<Mutex<Vec<Value>>>,
            evicted_turns: Arc<Mutex<std::collections::HashSet<String>>>,
            attach_payloads: Arc<Mutex<HashMap<String, Vec<Value>>>>,
            events_tx: tokio::sync::broadcast::Sender<crate::bridge::DomainEvent>,
        }
        impl Bridge for HostedMockBridge {
            fn name(&self) -> &'static str {
                "hosted-mock"
            }
            fn mode(&self) -> crate::bridge::BridgeMode {
                crate::bridge::BridgeMode::LocalOnly
            }
            fn endpoint(&self) -> String {
                "local".into()
            }
            fn rpc(&self, method: &str, params: Value) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                let m = method.to_string();
                self.rpc_calls.lock().unwrap().push((m.clone(), params.clone()));
                let evicted = Arc::clone(&self.evicted_turns);
                Box::pin(async move {
                    match m.as_str() {
                        "agent.turn_get" => {
                            let tid = params["turn_id"].as_str().unwrap_or_default();
                            let is_evicted = evicted.lock().unwrap().contains(tid);
                            Ok(json!({ "evicted": is_evicted }))
                        }
                        "agent.turn_cancel" => Ok(json!({ "cancelled": true })),
                        _ => Ok(json!({})),
                    }
                })
            }
            fn open_stream(
                &self,
                _method: &str,
                params: Value,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<BridgeStream>> {
                self.attach_calls.lock().unwrap().push(params.clone());
                let tid = params["turn_id"].as_str().unwrap_or_default().to_string();
                let frames = self
                    .attach_payloads
                    .lock()
                    .unwrap()
                    .remove(&tid)
                    .unwrap_or_default();
                Box::pin(async move {
                    let (out_tx, _out_rx) = mpsc::unbounded_channel();
                    let (in_tx, in_rx) = mpsc::unbounded_channel();
                    for f in frames {
                        let _ = in_tx.send(BridgeStreamFrame::Data(serde_json::to_vec(&f).unwrap()));
                    }
                    let _ = in_tx.send(BridgeStreamFrame::Closed);
                    Ok(BridgeStream::new(42, out_tx, in_rx))
                })
            }
            fn send_turn_decision(
                &self,
                _: u32,
                _: TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn attach_stream(&self, _: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                let (_tx, rx) = mpsc::unbounded_channel();
                rx
            }
            fn subscribe_events(
                &self,
            ) -> tokio::sync::broadcast::Receiver<crate::bridge::DomainEvent> {
                self.events_tx.subscribe()
            }
            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async { Ok(json!([])) })
            }
        }

        let rpc_calls = Arc::new(Mutex::new(Vec::new()));
        let attach_calls = Arc::new(Mutex::new(Vec::new()));
        let evicted_turns = Arc::new(Mutex::new(std::collections::HashSet::new()));
        let attach_payloads = Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, _) = tokio::sync::broadcast::channel(16);
        let bridge: Arc<dyn Bridge> = Arc::new(HostedMockBridge {
            rpc_calls: Arc::clone(&rpc_calls),
            attach_calls: Arc::clone(&attach_calls),
            evicted_turns: Arc::clone(&evicted_turns),
            attach_payloads: Arc::clone(&attach_payloads),
            events_tx,
        });

        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let on_changed: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let mut registry = HostRegistry::new();
        AgentModule::new_with_streams(
            Arc::clone(&manager),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            Some(Arc::clone(&bridge)),
            Arc::clone(&active_streams),
            Arc::clone(&on_changed),
        )
        .register(&mut registry);

        let catchup = TerminalCatchupQueue::spawn(
            Arc::clone(&bridge),
            Arc::clone(&manager),
            Arc::clone(&snapshots),
            Arc::clone(&active_streams),
            Arc::clone(&on_changed),
        );

        // Setup parent conversation bound to backend session `sess_parent`
        {
            let mut guard = manager.lock().unwrap();
            let (ptid, _) = guard.record_user_turn("conv-parent", None, None, "Run tasks".into());
            guard.set_backend_binding("conv-parent", "sess_parent".into(), None, None, None);
            guard.upsert_tool_step(
                "conv-parent",
                &ptid,
                ToolStep {
                    id: Some("tc_hosted_1".into()),
                    kind: "subagent".into(),
                    label: "Spawn Explorer".into(),
                    output: Some("Fallback summary from parent".into()),
                    status: "running".into(),
                    ..Default::default()
                },
            );
            guard.upsert_tool_step(
                "conv-parent",
                &ptid,
                ToolStep {
                    id: Some("tc_hosted_evicted".into()),
                    kind: "subagent".into(),
                    label: "Spawn Evicted".into(),
                    output: Some("Evicted fallback output".into()),
                    status: "running".into(),
                    ..Default::default()
                },
            );
        }

        // 1) AgentSessionChanged creates Hosted child without eagerly attaching
        let handled = handle_hosted_domain_event(
            &crate::bridge::DomainEvent::AgentSessionChanged {
                machine_id: "m1".into(),
                session_id: "sess_child_1".into(),
                profile_id: "pi".into(),
                parent_session_id: Some("sess_parent".into()),
                parent_tool_call_id: Some("tc_hosted_1".into()),
                role_label: Some("Explorer".into()),
                state: "active".into(),
            },
            Some(Arc::clone(&bridge)),
            &manager,
            &snapshots,
            &active_streams,
            Some(&catchup),
            &on_changed,
        );
        assert!(handled);
        assert!(
            attach_calls.lock().unwrap().is_empty(),
            "session creation must NOT eagerly attach"
        );
        {
            let guard = manager.lock().unwrap();
            let child = guard.get("sess_child_1").expect("hosted child created");
            assert_eq!(child.parent_conversation_id.as_deref(), Some("conv-parent"));
            assert_eq!(child.role_label.as_deref(), Some("Explorer"));
            assert_eq!(child.backend_session_id.as_deref(), Some("sess_child_1"));
        }

        // 2) WaitingPermission wakes lazy attach & blocks parent ToolStep
        attach_payloads.lock().unwrap().insert(
            "t_child_1".into(),
            vec![json!({
                "seq": 1,
                "timestamp_ms": 100,
                "event": {
                    "type": "permission_requested",
                    "request_id": "perm_hosted_1",
                    "title": "Run cargo test",
                    "kind": "execute",
                    "options": [{ "option_id": "allow_once", "name": "Allow", "kind": "allow_once" }]
                }
            })],
        );
        handle_hosted_domain_event(
            &crate::bridge::DomainEvent::AgentTurnUpdated {
                conversation_id: "sess_child_1".into(),
                turn_id: "t_child_1".into(),
                state: AgentTurnState::WaitingPermission,
                parent_session_id: Some("sess_parent".into()),
                delta: None,
            },
            Some(Arc::clone(&bridge)),
            &manager,
            &snapshots,
            &active_streams,
            Some(&catchup),
            &on_changed,
        );
        for _ in 0..50 {
            if !attach_calls.lock().unwrap().is_empty()
                && manager
                    .lock()
                    .unwrap()
                    .get("sess_child_1")
                    .is_some_and(|c| !c.pending_permissions.is_empty())
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(attach_calls.lock().unwrap().len(), 1);
        assert_eq!(
            manager
                .lock()
                .unwrap()
                .get("sess_child_1")
                .unwrap()
                .pending_permissions[0]
                .request_id,
            "perm_hosted_1"
        );

        // 3) Terminal catch-up for evicted child falls back to parent ToolStep.output & sets history_incomplete
        evicted_turns.lock().unwrap().insert("t_child_evicted".into());
        handle_hosted_domain_event(
            &crate::bridge::DomainEvent::AgentSessionChanged {
                machine_id: "m1".into(),
                session_id: "sess_child_evicted".into(),
                profile_id: "pi".into(),
                parent_session_id: Some("sess_parent".into()),
                parent_tool_call_id: Some("tc_hosted_evicted".into()),
                role_label: Some("Reviewer".into()),
                state: "active".into(),
            },
            Some(Arc::clone(&bridge)),
            &manager,
            &snapshots,
            &active_streams,
            Some(&catchup),
            &on_changed,
        );
        handle_hosted_domain_event(
            &crate::bridge::DomainEvent::AgentTurnUpdated {
                conversation_id: "sess_child_evicted".into(),
                turn_id: "t_child_evicted".into(),
                state: AgentTurnState::Completed,
                parent_session_id: Some("sess_parent".into()),
                delta: None,
            },
            Some(Arc::clone(&bridge)),
            &manager,
            &snapshots,
            &active_streams,
            Some(&catchup),
            &on_changed,
        );
        for _ in 0..50 {
            if manager
                .lock()
                .unwrap()
                .get("sess_child_evicted")
                .is_some_and(|c| c.history_incomplete)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        {
            let guard = manager.lock().unwrap();
            let evicted_conv = guard.get("sess_child_evicted").unwrap();
            assert!(evicted_conv.history_incomplete);
            assert!(evicted_conv
                .messages
                .iter()
                .any(|m| m.role == MessageRole::Assistant && m.content == "Evicted fallback output"));
        }

        // 4) Clicking an unattached running hosted child via v1.agent.active.set triggers lazy attach
        {
            let mut guard = manager.lock().unwrap();
            guard.ensure_hosted_subagent_conversation(
                "conv-parent",
                "sess_child_click",
                Some("t_child_click"),
                None,
                Some("Planner"),
                None,
                None,
            );
        }
        attach_payloads.lock().unwrap().insert(
            "t_child_click".into(),
            vec![
                json!({
                    "seq": 1,
                    "timestamp_ms": 200,
                    "event": { "type": "text_delta", "text": "Plan ready" }
                }),
                json!({
                    "seq": 2,
                    "timestamp_ms": 201,
                    "event": { "type": "turn_completed", "stop_reason": "end_turn", "final_text": "Plan ready", "duration_ms": 10 }
                }),
            ],
        );
        registry
            .call(
                host_methods::AGENT_ACTIVE_SET,
                json!({ "conversationId": "sess_child_click" }),
            )
            .await
            .unwrap();
        for _ in 0..50 {
            if manager
                .lock()
                .unwrap()
                .get("sess_child_click")
                .is_some_and(|c| c.turn_state == Some(AgentTurnState::Completed))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(manager
            .lock()
            .unwrap()
            .get("sess_child_click")
            .unwrap()
            .messages
            .iter()
            .any(|m| m.content == "Plan ready"));

        // 5) Cancelling parent via v1.agent.cancel cascades to active hosted children
        {
            let mut guard = manager.lock().unwrap();
            guard.ensure_hosted_subagent_conversation(
                "conv-parent",
                "sess_child_running",
                Some("t_child_running"),
                None,
                Some("Worker"),
                None,
                None,
            );
        }
        registry
            .call(
                host_methods::AGENT_CANCEL,
                json!({ "conversationId": "conv-parent", "reason": "stop" }),
            )
            .await
            .unwrap();
        assert_eq!(
            manager
                .lock()
                .unwrap()
                .get("sess_child_running")
                .unwrap()
                .turn_state,
            Some(AgentTurnState::Cancelled)
        );
        assert!(rpc_calls.lock().unwrap().iter().any(|(m, p)| {
            m == "agent.turn_cancel"
                && p["session_id"] == "sess_child_running"
                && p["turn_id"] == "t_child_running"
        }));
    }

    #[tokio::test]
    async fn subagent_mcp_injected_for_root_sessions_only_and_syncs_context_file() {
        struct LocalDirBridge {
            runtime_dir: PathBuf,
            open_calls: Arc<Mutex<Vec<Value>>>,
            start_calls: Arc<Mutex<Vec<Value>>>,
            events_tx: tokio::sync::broadcast::Sender<crate::bridge::DomainEvent>,
        }
        impl Bridge for LocalDirBridge {
            fn name(&self) -> &'static str {
                "local-dir-mock"
            }
            fn endpoint(&self) -> String {
                "local".into()
            }
            fn local_runtime_dir(&self) -> Option<PathBuf> {
                Some(self.runtime_dir.clone())
            }
            fn rpc(
                &self,
                method: &str,
                params: Value,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                let m = method.to_string();
                if m == "agent.session_open" {
                    self.open_calls.lock().unwrap().push(params);
                } else if m == "agent.turn_start" {
                    self.start_calls.lock().unwrap().push(params);
                }
                Box::pin(async move {
                    match m.as_str() {
                        "agent.profile_list" => Ok(json!({
                            "machine_id": "m_test",
                            "items": [{
                                "profile_id": "pi",
                                "available": true,
                                "auth_status": "ready"
                            }]
                        })),
                        "agent.session_open" => Ok(json!({ "session_id": "sess_root_42" })),
                        "agent.turn_start" => Ok(json!({ "turn_id": "turn_root_99" })),
                        _ => Ok(json!({})),
                    }
                })
            }
            fn open_stream(
                &self,
                _: &str,
                _: Value,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<BridgeStream>> {
                Box::pin(async {
                    let (out_tx, _out_rx) = mpsc::unbounded_channel();
                    let (in_tx, in_rx) = mpsc::unbounded_channel();
                    let _ = in_tx.send(BridgeStreamFrame::Closed);
                    Ok(BridgeStream::new(7, out_tx, in_rx))
                })
            }
            fn send_turn_decision(
                &self,
                _: u32,
                _: TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn attach_stream(&self, _: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                let (_tx, rx) = mpsc::unbounded_channel();
                rx
            }
            fn subscribe_events(
                &self,
            ) -> tokio::sync::broadcast::Receiver<crate::bridge::DomainEvent> {
                self.events_tx.subscribe()
            }
            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async { Ok(json!([])) })
            }
        }

        let tmp_dir = std::env::temp_dir().join(format!(
            "ewe-subagent-mcp-test-{}",
            next_update_seq()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let open_calls = Arc::new(Mutex::new(Vec::new()));
        let start_calls = Arc::new(Mutex::new(Vec::new()));
        let (events_tx, _) = tokio::sync::broadcast::channel(8);
        let bridge: Arc<dyn Bridge> = Arc::new(LocalDirBridge {
            runtime_dir: tmp_dir.clone(),
            open_calls: Arc::clone(&open_calls),
            start_calls: Arc::clone(&start_calls),
            events_tx,
        });

        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        bots.lock().unwrap().load_builtin_ewe().unwrap();
        bots.lock().unwrap().load_builtin_coordinator().unwrap();
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let on_changed: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let mut registry = HostRegistry::new();
        AgentModule::new_with_streams(
            Arc::clone(&manager),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            Some(Arc::clone(&bridge)),
            Arc::clone(&active_streams),
            Arc::clone(&on_changed),
        )
        .register(&mut registry);

        // 1) Root @ewe session receives ewe-subagent MCP and updates context file with session_id + turn_id
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "conv-root-ewe",
                    "botTag": "@ewe",
                    "text": "Audit project"
                }),
            )
            .await
            .unwrap();

        let calls = open_calls.lock().unwrap().clone();
        let starts = start_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(starts.len(), 1);
        assert_eq!(calls[0]["access"], "workspace");
        assert_eq!(starts[0]["access"], "read_only");
        let mcp_servers = calls[0]["mcp_servers"].as_array().expect("mcp_servers injected");
        let subagent_spec = mcp_servers
            .iter()
            .find(|s| s["name"] == "ewe-subagent")
            .expect("ewe-subagent spec present");
        assert_eq!(subagent_spec["args"], json!(["subagent", "mcp"]));
        let ctx_path = PathBuf::from(
            subagent_spec["env"]["EWE_SUBAGENT_CONTEXT"]
                .as_str()
                .unwrap(),
        );
        assert!(ctx_path.exists());
        let saved: SubagentMcpContext =
            serde_json::from_str(&std::fs::read_to_string(&ctx_path).unwrap()).unwrap();
        assert_eq!(saved.parent_session_id.as_deref(), Some("sess_root_42"));
        assert_eq!(saved.parent_turn_id.as_deref(), Some("turn_root_99"));
        assert_eq!(saved.access.as_deref(), Some("read_only"));
        assert_eq!(saved.depth, 0);
        assert_eq!(saved.max_depth, MAX_SUBAGENT_DEPTH);
        assert_eq!(saved.child_max_access.as_deref(), Some("workspace"));
        let coord_preset = saved
            .allowed_bots
            .iter()
            .find(|b| b.tag == "coordinator")
            .expect("coordinator preset exposed to @ewe");
        assert!(coord_preset.can_spawn_subagents);
        assert!(!coord_preset.allow_workspace_access);
        assert_eq!(coord_preset.disallowed_tools, vec!["write", "edit"]);
        assert!(
            !saved.allowed_bots.iter().any(|b| b.tag == "ewe"),
            "@ewe must never be self-spawnable"
        );

        // 2) Non-coordinator child hosted session (Explorer) must NOT receive ewe-subagent MCP
        {
            let mut guard = manager.lock().unwrap();
            guard.ensure_hosted_subagent_conversation(
                "conv-root-ewe",
                "sess_hosted_child",
                None,
                None,
                Some("Explorer"),
                None,
                None,
            );
            // Force session_open on child by clearing backend_session_id temporarily
            if let Some(c) = guard.conversations.get_mut("sess_hosted_child") {
                c.backend_session_id = None;
            }
        }
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "sess_hosted_child",
                    "text": "follow up"
                }),
            )
            .await
            .unwrap();
        let calls = open_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert!(
            calls[1].get("mcp_servers").is_none(),
            "non-coordinator child session must never get orchestration MCP"
        );

        // 3) Coordinator child (depth=1) spawned by @ewe parses bot tag/title, appears in sessions(),
        //    opens session at workspace while executing its own turn in read_only, and receives
        //    ewe-subagent MCP at depth=1 (access=read_only, child_max_access=workspace, empty allowed_bots);
        //    its leaf child (depth=2) does NOT receive ewe-subagent MCP.
        {
            let mut guard = manager.lock().unwrap();
            let coord_id = guard.ensure_hosted_subagent_conversation(
                "conv-root-ewe",
                "sess_coord_1",
                Some("turn_coord_1"),
                None,
                Some("@coordinator · Search filter"),
                None,
                None,
            );
            assert_eq!(coord_id, "sess_coord_1");
            let coord_conv = guard.get("sess_coord_1").unwrap();
            assert_eq!(coord_conv.active_bot_tag.as_deref(), Some("coordinator"));
            assert_eq!(coord_conv.role_label.as_deref(), Some("Coordinator"));
            assert_eq!(coord_conv.title, "Search filter");
            assert_eq!(guard.conversation_depth("sess_coord_1"), 1);
            assert!(guard.is_child_of_ewe("sess_coord_1"));
            assert!(
                guard.sessions().iter().any(|s| s.id == "sess_coord_1"),
                "newly spawned hosted coordinator must appear in sessions() before first delta"
            );
            // Force session_open on follow-up user turn in coordinator
            if let Some(c) = guard.conversations.get_mut("sess_coord_1") {
                c.backend_session_id = None;
            }
        }
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "sess_coord_1",
                    "text": "Proceed with option A"
                }),
            )
            .await
            .unwrap();
        let calls = open_calls.lock().unwrap().clone();
        let starts = start_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 3);
        assert_eq!(starts.len(), 3);
        assert_eq!(calls[2]["access"], "workspace");
        assert_eq!(starts[2]["access"], "read_only");
        let coord_mcp = calls[2]["mcp_servers"]
            .as_array()
            .expect("coordinator child gets ewe-subagent MCP");
        let coord_sub = coord_mcp
            .iter()
            .find(|s| s["name"] == "ewe-subagent")
            .expect("ewe-subagent spec present on coordinator");
        let coord_ctx_path = PathBuf::from(
            coord_sub["env"]["EWE_SUBAGENT_CONTEXT"]
                .as_str()
                .unwrap(),
        );
        let coord_saved: SubagentMcpContext =
            serde_json::from_str(&std::fs::read_to_string(&coord_ctx_path).unwrap()).unwrap();
        assert_eq!(coord_saved.depth, 1);
        assert_eq!(coord_saved.access.as_deref(), Some("read_only"));
        assert_eq!(coord_saved.child_max_access.as_deref(), Some("workspace"));
        assert!(coord_saved.allowed_bots.is_empty());

        // Leaf grandchild (depth=2) under coordinator must NEVER receive ewe-subagent MCP
        {
            let mut guard = manager.lock().unwrap();
            guard.ensure_hosted_subagent_conversation(
                "sess_coord_1",
                "sess_leaf_dev",
                Some("turn_leaf_1"),
                None,
                Some("Developer"),
                None,
                None,
            );
            assert_eq!(guard.conversation_depth("sess_leaf_dev"), 2);
            // Recursive active_hosted_children includes grandchild too
            let active = guard.active_hosted_children("conv-root-ewe");
            assert!(active.iter().any(|(id, _, _)| id == "sess_leaf_dev"));
            if let Some(c) = guard.conversations.get_mut("sess_leaf_dev") {
                c.backend_session_id = None;
            }
        }
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "sess_leaf_dev",
                    "text": "follow up on leaf"
                }),
            )
            .await
            .unwrap();
        let calls = open_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 4);
        assert!(
            calls[3].get("mcp_servers").is_none(),
            "depth=2 leaf subagent must never get orchestration MCP"
        );

        // 4) Deleting root conversation cascades to all descendants and cleans up context files
        assert!(manager.lock().unwrap().delete_session("conv-root-ewe"));
        assert!(!ctx_path.exists());
        assert!(!coord_ctx_path.exists());
        assert!(manager.lock().unwrap().get("sess_coord_1").is_none());
        assert!(manager.lock().unwrap().get("sess_leaf_dev").is_none());
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn need_open_reopens_when_subagent_mcp_changes_and_warns_on_fallback() {
        struct ToggleMcpBridge {
            runtime_dir: PathBuf,
            reject_mcp: Arc<std::sync::atomic::AtomicBool>,
            open_calls: Arc<Mutex<Vec<Value>>>,
            events_tx: tokio::sync::broadcast::Sender<crate::bridge::DomainEvent>,
        }

        impl Bridge for ToggleMcpBridge {
            fn name(&self) -> &'static str {
                "toggle-mcp"
            }
            fn endpoint(&self) -> String {
                "local".into()
            }
            fn local_runtime_dir(&self) -> Option<PathBuf> {
                Some(self.runtime_dir.clone())
            }
            fn rpc(
                &self,
                method: &str,
                params: Value,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                let m = method.to_string();
                let has_mcp = params.get("mcp_servers").is_some();
                if m == "agent.session_open" {
                    self.open_calls.lock().unwrap().push(params);
                }
                let call_idx = self.open_calls.lock().unwrap().len();
                let reject = self.reject_mcp.load(std::sync::atomic::Ordering::Relaxed);
                Box::pin(async move {
                    match m.as_str() {
                        "agent.profile_list" => Ok(json!({
                            "machine_id": "m_local",
                            "items": [{ "profile_id": "pi", "available": true, "auth_status": "ready" }]
                        })),
                        "agent.session_open" => {
                            if has_mcp && reject {
                                bail!("Forbidden: session-scoped MCP `ewe-subagent` is not declared in worker profile `pi` allowed_session_mcp_names");
                            }
                            Ok(json!({
                                "session_id": format!("as_{call_idx}"),
                                "machine_id": "m_local"
                            }))
                        }
                        "agent.turn_start" => Ok(json!({ "turn_id": "turn_1" })),
                        _ => Ok(json!({})),
                    }
                })
            }
            fn open_stream(
                &self,
                _: &str,
                _: Value,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<BridgeStream>> {
                Box::pin(async {
                    let (out_tx, _out_rx) = mpsc::unbounded_channel();
                    let (in_tx, in_rx) = mpsc::unbounded_channel();
                    let _ = in_tx.send(BridgeStreamFrame::Closed);
                    Ok(BridgeStream::new(1, out_tx, in_rx))
                })
            }
            fn send_turn_decision(
                &self,
                _: u32,
                _: TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn attach_stream(&self, _: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                let (_tx, rx) = mpsc::unbounded_channel();
                rx
            }
            fn subscribe_events(
                &self,
            ) -> tokio::sync::broadcast::Receiver<crate::bridge::DomainEvent> {
                self.events_tx.subscribe()
            }
            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async { Ok(json!([])) })
            }
        }

        let tmp_dir = std::env::temp_dir().join(format!(
            "ewe-subagent-reopen-test-{}",
            next_update_seq()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let reject_mcp = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let open_calls = Arc::new(Mutex::new(Vec::new()));
        let (events_tx, _) = tokio::sync::broadcast::channel(8);
        let bridge: Arc<dyn Bridge> = Arc::new(ToggleMcpBridge {
            runtime_dir: tmp_dir.clone(),
            reject_mcp: Arc::clone(&reject_mcp),
            open_calls: Arc::clone(&open_calls),
            events_tx,
        });

        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        bots.lock().unwrap().load_builtin_ewe().unwrap();
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let on_changed: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let mut registry = HostRegistry::new();
        AgentModule::new_with_streams(
            Arc::clone(&manager),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            Some(Arc::clone(&bridge)),
            Arc::clone(&active_streams),
            Arc::clone(&on_changed),
        )
        .register(&mut registry);

        // 1) Pre-bound session that was previously opened WITHOUT subagent MCP (`Some(None)`)
        //    must trigger `need_open = true` once `ewe-subagent` MCP is desired.
        {
            let mut guard = manager.lock().unwrap();
            guard.set_backend_binding(
                "conv-prebound",
                "as_old".into(),
                Some("m_local".into()),
                Some("pi".into()),
                None,
            );
            guard.set_session_access("conv-prebound", "workspace");
            guard.set_session_mcp_handle("conv-prebound", None);
            guard.set_session_subagent_mcp("conv-prebound", None);
        }
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "conv-prebound",
                    "botTag": "@ewe",
                    "text": "Check subagent MCP reopen"
                }),
            )
            .await
            .unwrap();
        {
            let calls = open_calls.lock().unwrap();
            assert_eq!(
                calls.len(),
                1,
                "changing subagent MCP from None -> Some must trigger agent.session_open"
            );
            assert!(calls[0].get("mcp_servers").is_some());
        }

        // 2) When worker rejects mcp_servers, fallback succeeds AND records a visible Warning notice
        reject_mcp.store(true, std::sync::atomic::Ordering::Relaxed);
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "conv-fallback",
                    "botTag": "@ewe",
                    "text": "Test fallback warning"
                }),
            )
            .await
            .unwrap();
        {
            let calls = open_calls.lock().unwrap();
            // 1 from conv-prebound + 2 from conv-fallback (with MCP rejected, then fallback without MCP)
            assert_eq!(calls.len(), 3);
            assert!(calls[1].get("mcp_servers").is_some());
            assert!(calls[2].get("mcp_servers").is_none());
        }
        let conv = manager.lock().unwrap().get("conv-fallback").unwrap();
        assert!(
            conv.messages.iter().any(|m| {
                m.role == MessageRole::System
                    && m.level == Some(SystemNoticeLevel::Warning)
                    && m.content.contains("allowed_session_mcp_names")
            }),
            "MCP fallback must emit a visible warning notice instead of degrading silently"
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn background_embedded_subagent_stays_running_and_syncs_from_list_agents() {
        let mut mgr = AgentManager::new();
        let (ptid, _) = mgr.record_user_turn("session-2", None, Some("ewe".into()), "fix bug".into());

        // 1) Launch a background Pi Agent tool call that returns immediately with "running in the background"
        let bg_output = "Agent \"coordinator\" (e9b0719b) is running in the background. Its result arrives as a message when it finishes; do not poll or guess it, and do not launch a replacement for it. Address it as \"e9b0719b\" in SendMessage or TaskStop.";
        assert!(is_background_subagent_output(Some(bg_output)));
        assert_eq!(
            extract_background_agent_id(Some(bg_output)).as_deref(),
            Some("e9b0719b")
        );

        let bg_child_id = mgr.ensure_embedded_subagent_conversation(
            "session-2",
            &ptid,
            "tc_bg_1",
            "Agent",
            Some(r#"{"description":"排查 IN FLIGHT 状态","subagent_type":"coordinator","prompt":"check"}"#),
            Some("running"),
        );
        mgr.mark_embedded_subagent_background(&bg_child_id, Some("e9b0719b".into()));
        mgr.replace_assistant_text(&bg_child_id, &format!("{ptid}:tc_bg_1"), bg_output);
        mgr.upsert_tool_step(
            "session-2",
            &ptid,
            ToolStep {
                id: Some("tc_bg_1".into()),
                kind: "subagent".into(),
                label: "Agent".into(),
                status: "running".into(),
                child_conversation_id: Some(bg_child_id.clone()),
                ..Default::default()
            },
        );

        // Also create a synchronous embedded subagent in the same turn (no messages yet)
        let sync_child_id = mgr.ensure_embedded_subagent_conversation(
            "session-2",
            &ptid,
            "tc_sync_1",
            "Agent",
            None,
            Some("running"),
        );
        // Even with empty messages, EmbeddedReadOnly child must appear in sessions()
        assert!(
            mgr.sessions().iter().any(|s| s.id == sync_child_id),
            "newly spawned embedded subagent with empty messages must appear in sessions()"
        );

        // 2) Parent turn ends: synchronous child converges to Completed, background child stays Running
        mgr.converge_embedded_subagents("session-2", &ptid, AgentTurnState::Completed);
        assert_eq!(
            mgr.get(&sync_child_id).unwrap().turn_state,
            Some(AgentTurnState::Completed)
        );
        assert_eq!(
            mgr.get(&bg_child_id).unwrap().turn_state,
            Some(AgentTurnState::Running),
            "background embedded subagent must NOT be prematurely marked Completed on parent turn end"
        );

        // 3) ListAgents reports `e9b0719b` still running -> remains Running
        let changed = mgr.sync_embedded_background_subagents_from_tool(
            "session-2",
            "ListAgents",
            Some("{}"),
            Some("coordinator (e9b0719b) · coordinator · running · 排查 IN FLIGHT 状态"),
        );
        assert!(!changed);
        assert_eq!(
            mgr.get(&bg_child_id).unwrap().turn_state,
            Some(AgentTurnState::Running)
        );

        // 4) ListAgents later reports `e9b0719b` stopped -> transitions to Completed and updates parent step
        let changed = mgr.sync_embedded_background_subagents_from_tool(
            "session-2",
            "ListAgents",
            Some("{}"),
            Some("coordinator (e9b0719b) · coordinator · stopped · 排查 IN FLIGHT 状态"),
        );
        assert!(changed);
        assert_eq!(
            mgr.get(&bg_child_id).unwrap().turn_state,
            Some(AgentTurnState::Completed)
        );
        let parent = mgr.get("session-2").unwrap();
        let bg_step = parent
            .messages
            .iter()
            .flat_map(|m| &m.steps)
            .find(|s| s.id.as_deref() == Some("tc_bg_1"))
            .unwrap();
        assert_eq!(bg_step.status, "done");

        // 5) TaskStop marks a running background subagent as Cancelled
        let bg2_id = mgr.ensure_embedded_subagent_conversation(
            "session-2",
            &ptid,
            "tc_bg_2",
            "Agent",
            None,
            Some("running"),
        );
        mgr.mark_embedded_subagent_background(&bg2_id, Some("deadbeef".into()));
        let stopped = mgr.sync_embedded_background_subagents_from_tool(
            "session-2",
            "TaskStop",
            Some(r#"{"agent_id":"deadbeef"}"#),
            Some("Stopped"),
        );
        assert!(stopped);
        assert_eq!(
            mgr.get(&bg2_id).unwrap().turn_state,
            Some(AgentTurnState::Cancelled)
        );
    }

    #[test]
    fn hosted_subagent_mcp_tools_do_not_trigger_embedded_subagent_classification() {
        assert!(!is_subagent_tool_call("other", "subagent_spawn", None));
        assert!(!is_subagent_tool_call("subagent", "subagent_spawn", None));
        assert!(!is_subagent_tool_call("other", "subagent_wait", None));
        assert!(!is_subagent_tool_call("other", "subagent_message", None));
        assert!(!is_subagent_tool_call("other", "subagent_cancel", None));
        assert!(!is_subagent_tool_call(
            "other",
            "mcp__ewe_subagent__subagent_spawn",
            None
        ));
        assert!(!is_subagent_tool_call(
            "other",
            "ewe-subagent:subagent_spawn",
            None
        ));

        // Legitimate embedded subagent calls remain recognized
        assert!(is_subagent_tool_call("subagent", "Run task", None));
        assert!(is_subagent_tool_call(
            "other",
            "Agent",
            Some(r#"{"subagent_type":"coordinator","prompt":"hi"}"#)
        ));
        assert!(is_subagent_tool_call("other", "Agent", Some(r#"{"description":"explore","prompt":"hi"}"#)));
    }

    #[test]
    fn base64_decode_handles_standard_padded_and_whitespace_input() {
        assert_eq!(base64_decode("aGVsbG8="), Some(b"hello".to_vec()));
        assert_eq!(base64_decode("aGVs bG8=\n"), Some(b"hello".to_vec()));
        // Missing padding tolerated
        assert_eq!(base64_decode("aGVsbG8"), Some(b"hello".to_vec()));
        // data URL form
        assert_eq!(
            decode_attachment_data("data:image/png;base64,aGVsbG8="),
            Some(b"hello".to_vec())
        );
        assert_eq!(base64_decode("!!!!"), None);
        assert_eq!(base64_decode("a"), None);
    }

    #[test]
    fn sanitize_attachment_name_blocks_traversal_and_weird_chars() {
        let out = sanitize_attachment_name("../../etc/passwd");
        assert!(!out.contains(".."), "不得包含 .. 路径逃逸: {out}");
        assert!(!out.contains('/'), "不得包含路径分隔符: {out}");
        assert_eq!(sanitize_attachment_name("  .. "), "attachment");
        assert_eq!(sanitize_attachment_name("屏幕截图 2025.png"), "屏幕截图 2025.png");
    }

    #[test]
    fn write_attachments_persists_files_and_returns_metadata() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-att-test-{}",
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let incoming = vec![IncomingAttachment {
            name: "shot.png".into(),
            mime: "image/png".into(),
            data: b"pngbytes".to_vec(),
            size: 8,
        }];
        let meta = write_attachments(&dir, &incoming).unwrap();
        assert_eq!(meta.len(), 1);
        assert!(meta[0].path.ends_with("shot.png"));
        assert_eq!(meta[0].mime_type.as_deref(), Some("image/png"));
        let bytes = std::fs::read(&meta[0].path).unwrap();
        assert_eq!(bytes, b"pngbytes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn agent_send_records_attachments_and_builds_local_file_prompt_blocks() {
        use crate::bridge::{
            BoxFuture, Bridge, BridgeStream, BridgeStreamOutgoing, DomainEvent, TurnControlDecision,
        };
        use tokio::sync::{broadcast, mpsc};

        struct CaptureBridge {
            calls: Arc<Mutex<Vec<(String, Value)>>>,
            events_tx: broadcast::Sender<DomainEvent>,
        }

        impl Bridge for CaptureBridge {
            fn name(&self) -> &'static str {
                "capture"
            }
            fn endpoint(&self) -> String {
                "local://m_cap".into()
            }
            fn rpc(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
                self.calls.lock().unwrap().push((method.to_string(), params));
                let m = method.to_string();
                Box::pin(async move {
                    match m.as_str() {
                        "agent.profile_list" => Ok(json!({
                            "machine_id": "m_cap",
                            "items": [{
                                "profile_id": "claude",
                                "available": true,
                                "auth_status": "ready"
                            }]
                        })),
                        "agent.session_open" => Ok(json!({
                            "session_id": "as_cap",
                            "machine_id": "m_cap",
                            "profile_id": "claude"
                        })),
                        "agent.turn_start" => Ok(json!({
                            "turn_id": "at_cap",
                            "session_id": "as_cap",
                            "state": "running"
                        })),
                        _ => Ok(json!({})),
                    }
                })
            }
            fn open_stream(
                &self,
                method: &str,
                params: Value,
            ) -> BoxFuture<'_, anyhow::Result<BridgeStream>> {
                self.calls.lock().unwrap().push((method.to_string(), params));
                let (out_tx2, _out_rx2) = mpsc::unbounded_channel();
                let (_in_tx, in_rx) = mpsc::unbounded_channel();
                let _ = in_rx;
                Box::pin(async move { Ok(BridgeStream::new(9, out_tx2, in_rx)) })
            }
            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: TurnControlDecision,
            ) -> BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn attach_stream(&self, _channel: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                mpsc::unbounded_channel().1
            }
            fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
                self.events_tx.subscribe()
            }
            fn poll_events(&self) -> BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async { Ok(json!({})) })
            }
        }

        let (events_tx, _) = broadcast::channel(16);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mock = Arc::new(CaptureBridge {
            calls: Arc::clone(&calls),
            events_tx,
        });

        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let att_dir = std::env::temp_dir().join(format!(
            "ewe-att-conv-{}",
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));

        let mut reg = HostRegistry::new();
        reg.register_module(
            &AgentModule::new(
                Arc::clone(&manager),
                Arc::clone(&projects),
                Arc::clone(&bots),
                Arc::clone(&snapshots),
                Some(mock as Arc<dyn Bridge>),
                notify,
            )
            .with_attachments_root(att_dir.clone()),
        );

        let png = base64_decode("aGVsbG8=").unwrap();
        let b64: String = {
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for chunk in png.chunks(3) {
                let b = [
                    chunk[0],
                    chunk.get(1).copied().unwrap_or(0),
                    chunk.get(2).copied().unwrap_or(0),
                ];
                let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
                out.push(TABLE[(n >> 18) as usize & 63] as char);
                out.push(TABLE[(n >> 12) as usize & 63] as char);
                out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
                out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
            }
            out
        };

        let sent = reg
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "c_att",
                    "text": "看这张图",
                    "attachments": [{
                        "name": "shot.png",
                        "mimeType": "image/png",
                        "data": b64,
                    }]
                }),
            )
            .await
            .unwrap();
        assert_eq!(sent["turnId"], "at_cap");

        // 消息投影携带附件元数据
        let conv = manager.lock().unwrap().get("c_att").unwrap();
        let user_msg = conv
            .messages
            .iter()
            .find(|m| m.role == MessageRole::User)
            .unwrap();
        assert_eq!(user_msg.attachments.len(), 1);
        assert_eq!(user_msg.attachments[0].mime_type.as_deref(), Some("image/png"));
        assert!(Path::new(&user_msg.attachments[0].path)
            .starts_with(att_dir.join("c_att")));
        // 附件确实写盘
        assert!(Path::new(&user_msg.attachments[0].path).exists());

        // turn_start prompt 首块是 local_file，末块是 text
        let recorded = calls.lock().unwrap();
        let start = recorded
            .iter()
            .find(|(m, _)| m == "agent.turn_start")
            .unwrap();
        let blocks = start.1["prompt"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "local_file");
        assert_eq!(blocks[0]["mime_type"], "image/png");
        assert_eq!(blocks.last().unwrap()["type"], "text");
        assert_eq!(blocks.last().unwrap()["text"], "看这张图");

        let _ = std::fs::remove_dir_all(&att_dir);
    }

    #[tokio::test]
    async fn agent_send_rejects_attachment_only_when_no_text_and_no_files() {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let mut reg = HostRegistry::new();
        reg.register_module(&AgentModule::new(
            Arc::clone(&manager),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            None,
            notify,
        ));
        let err = reg
            .call(host_methods::AGENT_SEND, json!({ "conversationId": "c_x", "text": "  " }))
            .await;
        assert!(err.is_err(), "空文本且无附件应拒绝");
    }

    #[tokio::test]
    async fn hosted_coordinator_immediately_applies_disallowed_tools_and_auto_denies_edit() {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        {
            let mut guard = manager.lock().unwrap();
            guard.record_user_turn("conv-ewe-root", None, Some("ewe".into()), "coordinate".into());
            let coord_id = guard.ensure_hosted_subagent_conversation(
                "conv-ewe-root",
                "sess_coord_fresh",
                Some("turn_coord_fresh"),
                None,
                Some("@coordinator · Audit task"),
                None,
                Some("pi"),
            );
            assert_eq!(coord_id, "sess_coord_fresh");
            assert_eq!(guard.disallowed_tools("sess_coord_fresh"), &["write", "edit"]);
            assert_eq!(guard.session_access("sess_coord_fresh"), Some("workspace"));
        }

        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        spawn_turn_stream_consumer(
            "sess_coord_fresh".into(),
            "turn_coord_fresh".into(),
            BridgeStream::new(11, out_tx, in_rx),
            Arc::clone(&manager),
            Arc::clone(&snapshots),
            Arc::clone(&streams),
            Arc::new(|| {}),
        );

        let decisions = Arc::new(Mutex::new(Vec::new()));
        let decisions_bg = Arc::clone(&decisions);
        let collector = tokio::spawn(async move {
            while let Some(msg) = out_rx.recv().await {
                if let BridgeStreamOutgoing::TurnDecision(d) = msg {
                    decisions_bg.lock().unwrap().push(d);
                }
            }
        });

        in_tx
            .send(frame(json!({
                "seq": 1,
                "event": {
                    "type": "permission_requested",
                    "request_id": "req-coord-edit-1",
                    "kind": "edit",
                    "title": "edit: crates/ewe-core/src/agent.rs"
                }
            })))
            .unwrap();
        in_tx
            .send(frame(json!({
                "seq": 2,
                "event": { "type": "turn_completed" }
            })))
            .unwrap();
        in_tx.send(BridgeStreamFrame::Closed).unwrap();
        in_tx.closed().await;
        let _ = tokio::time::timeout(std::time::Duration::from_millis(200), collector).await;

        let decs = decisions.lock().unwrap();
        assert!(matches!(
            decs.first(),
            Some(TurnControlDecision::PermissionResponse {
                request_id,
                allow: false,
                ..
            }) if request_id == "req-coord-edit-1"
        ));
        let conv = manager.lock().unwrap().get("sess_coord_fresh").unwrap();
        assert!(conv.pending_permissions.is_empty());
        assert!(conv.messages.iter().any(|m| {
            m.role == MessageRole::System && m.content.contains("自动拒绝权限请求")
        }));
    }

    #[tokio::test]
    async fn hosted_coordinator_followup_reuses_backend_session_with_dev_ctx_and_readonly_turn() {
        struct ReuseBridge {
            runtime_dir: PathBuf,
            open_calls: Arc<Mutex<Vec<Value>>>,
            start_calls: Arc<Mutex<Vec<Value>>>,
            events_tx: tokio::sync::broadcast::Sender<crate::bridge::DomainEvent>,
        }
        impl Bridge for ReuseBridge {
            fn name(&self) -> &'static str {
                "reuse-bridge"
            }
            fn mode(&self) -> crate::bridge::BridgeMode {
                crate::bridge::BridgeMode::LocalOnly
            }
            fn endpoint(&self) -> String {
                "local".into()
            }
            fn local_runtime_dir(&self) -> Option<PathBuf> {
                Some(self.runtime_dir.clone())
            }
            fn rpc(
                &self,
                method: &str,
                params: Value,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                let m = method.to_string();
                if m == "agent.session_open" {
                    self.open_calls.lock().unwrap().push(params);
                } else if m == "agent.turn_start" {
                    self.start_calls.lock().unwrap().push(params);
                }
                Box::pin(async move {
                    match m.as_str() {
                        "agent.session_open" => Ok(json!({ "session_id": "sess_unexpected_reopen" })),
                        "agent.turn_start" => Ok(json!({ "turn_id": "turn_confirm_2" })),
                        _ => Ok(json!({})),
                    }
                })
            }
            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<BridgeStream>> {
                Box::pin(async move {
                    let (out_tx, _out_rx) = mpsc::unbounded_channel();
                    let (in_tx, in_rx) = mpsc::unbounded_channel();
                    let _ = in_tx.send(BridgeStreamFrame::Closed);
                    Ok(BridgeStream::new(12, out_tx, in_rx))
                })
            }
            fn send_turn_decision(
                &self,
                _: u32,
                _: TurnControlDecision,
            ) -> crate::bridge::BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async move { Ok(()) })
            }
            fn attach_stream(&self, _: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                let (_tx, rx) = mpsc::unbounded_channel();
                rx
            }
            fn subscribe_events(
                &self,
            ) -> tokio::sync::broadcast::Receiver<crate::bridge::DomainEvent> {
                self.events_tx.subscribe()
            }
            fn poll_events(&self) -> crate::bridge::BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async move { Ok(json!({})) })
            }
        }

        let tmp_dir = std::env::temp_dir().join(format!(
            "ewe-coord-reuse-{}-{}",
            std::process::id(),
            next_update_seq()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let handle_path = tmp_dir.join("dev-session.handle");
        let open_calls = Arc::new(Mutex::new(Vec::new()));
        let start_calls = Arc::new(Mutex::new(Vec::new()));
        let (events_tx, _) = tokio::sync::broadcast::channel(8);
        let bridge: Arc<dyn Bridge> = Arc::new(ReuseBridge {
            runtime_dir: tmp_dir.clone(),
            open_calls: Arc::clone(&open_calls),
            start_calls: Arc::clone(&start_calls),
            events_tx,
        });

        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        bots.lock().unwrap().load_builtin_ewe().unwrap();
        bots.lock().unwrap().load_builtin_coordinator().unwrap();
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));

        {
            let mut guard = manager.lock().unwrap();
            guard.record_user_turn("conv-ewe-dev", None, Some("ewe".into()), "start".into());
            guard.set_backend_binding(
                "conv-ewe-dev",
                "sess_ewe_dev".into(),
                None,
                Some("pi".into()),
                Some(tmp_dir.to_string_lossy().into_owned()),
            );
            guard.set_dev_session_context(
                "conv-ewe-dev",
                DevSessionPromptContext {
                    instance_id: "inst-1".into(),
                    view_id: "view-1".into(),
                    block_id: "chat".into(),
                    scope: "inspect,preview".into(),
                    sdk_path: tmp_dir.join("ewe.d.ts"),
                    skill_path: tmp_dir.join("SKILL.md"),
                    handle_path: Some(handle_path.clone()),
                },
            );
            guard.ensure_hosted_subagent_conversation(
                "conv-ewe-dev",
                "sess_coord_existing",
                Some("turn_coord_1"),
                None,
                Some("@coordinator · Confirm plan"),
                None,
                Some("pi"),
            );
            assert_eq!(
                guard.session_mcp_handle("sess_coord_existing"),
                Some(&handle_path)
            );
            assert_eq!(guard.session_access("sess_coord_existing"), Some("workspace"));
            assert_eq!(
                guard.disallowed_tools("sess_coord_existing"),
                &["write", "edit"]
            );
        }

        let module = AgentModule::new(
            Arc::clone(&manager),
            Arc::new(Mutex::new(ProjectStore::new())),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            Some(bridge),
            Arc::new(|| {}),
        );
        let mut registry = HostRegistry::new();
        registry.register_module(&module);

        registry
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "sess_coord_existing",
                    "text": "Approved: proceed with option A"
                }),
            )
            .await
            .unwrap();

        let opens = open_calls.lock().unwrap().clone();
        let starts = start_calls.lock().unwrap().clone();
        assert!(
            opens.is_empty(),
            "follow-up confirmation in hosted @coordinator must reuse existing backend_session_id without calling agent.session_open, got: {opens:?}"
        );
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0]["session_id"], "sess_coord_existing");
        assert_eq!(starts[0]["access"], "read_only");
        assert_eq!(
            manager
                .lock()
                .unwrap()
                .get("sess_coord_existing")
                .unwrap()
                .backend_session_id
                .as_deref(),
            Some("sess_coord_existing")
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn session_scope_parse_and_serde_roundtrip() {
        assert_eq!(SessionScope::parse("chat"), Some(SessionScope::Chat));
        assert_eq!(SessionScope::parse(" Studio "), Some(SessionScope::Studio));
        assert_eq!(SessionScope::parse("@STUDIO"), Some(SessionScope::Studio));
        assert_eq!(SessionScope::parse("other"), None);
        for scope in [SessionScope::Chat, SessionScope::Studio] {
            let mut conv = Conversation::new("scope-roundtrip");
            conv.scope = Some(scope);
            let raw = serde_json::to_value(&conv).unwrap();
            assert_eq!(raw["scope"], if scope == SessionScope::Chat { "chat" } else { "studio" });
            let back: Conversation = serde_json::from_value(raw).unwrap();
            assert_eq!(back.scope, Some(scope));
        }
        let legacy: Conversation = serde_json::from_value(json!({ "id": "old" })).unwrap();
        assert_eq!(legacy.scope, None);
        assert!(serde_json::to_value(&legacy).unwrap().get("scope").is_none());
    }

    #[test]
    fn effective_scope_legacy_markers_and_explicit_override() {
        let mut mgr = AgentManager::new();
        let plain = Conversation::new("plain");
        assert_eq!(mgr.effective_scope(&plain), SessionScope::Chat);
        for tag in ["ewe", "@EWE", "coordinator", "@Coordinator"] {
            let mut conv = Conversation::new(tag);
            conv.active_bot_tag = Some(tag.into());
            assert_eq!(mgr.effective_scope(&conv), SessionScope::Studio);
            conv.scope = Some(SessionScope::Chat);
            assert_eq!(mgr.effective_scope(&conv), SessionScope::Chat);
        }
        for parent_id in ["", "  ", "\t\n"] {
            let mut blank_parent = Conversation::new("blank-parent");
            blank_parent.parent_conversation_id = Some(parent_id.into());
            assert!(!blank_parent.has_legacy_studio_marker());
            assert_eq!(mgr.effective_scope(&blank_parent), SessionScope::Chat);
            blank_parent.active_bot_tag = Some("ewe".into());
            assert_eq!(mgr.effective_scope(&blank_parent), SessionScope::Studio);
            blank_parent.scope = Some(SessionScope::Chat);
            assert_eq!(mgr.effective_scope(&blank_parent), SessionScope::Chat);
        }
        let mut child = Conversation::new("child");
        child.parent_conversation_id = Some("missing".into());
        assert_eq!(mgr.effective_scope(&child), SessionScope::Studio);
        let mut role = Conversation::new("role");
        role.role_label = Some(" Developer ".into());
        assert_eq!(mgr.effective_scope(&role), SessionScope::Studio);
        role.role_label = Some("  ".into());
        assert_eq!(mgr.effective_scope(&role), SessionScope::Chat);
        role.subagent_origin = Some(SubagentOrigin::Hosted { parent_tool_call_id: None });
        assert_eq!(mgr.effective_scope(&role), SessionScope::Studio);
        let mut studio = Conversation::new("explicit");
        studio.scope = Some(SessionScope::Studio);
        assert_eq!(mgr.effective_scope(&studio), SessionScope::Studio);
        mgr.conversations.insert(child.id.clone(), child);
        assert!(mgr.is_studio_session("child"));
        assert!(!mgr.is_studio_session("missing"));
    }

    #[test]
    fn is_child_of_ewe_recognizes_grandchildren_and_bounds_cycles() {
        let mut mgr = AgentManager::new();
        mgr.get_or_create("root").active_bot_tag = Some("@EwE".into());
        mgr.get_or_create("coordinator").parent_conversation_id = Some("root".into());
        mgr.get_or_create("coordinator").active_bot_tag = Some("coordinator".into());
        mgr.get_or_create("developer").parent_conversation_id = Some("coordinator".into());
        assert!(mgr.is_child_of_ewe("developer"));
        assert!(mgr.is_child_of_ewe("coordinator"));
        assert_eq!(mgr.effective_scope(&mgr.get("developer").unwrap()), SessionScope::Studio);
        mgr.get_or_create("a").parent_conversation_id = Some("b".into());
        mgr.get_or_create("b").parent_conversation_id = Some("a".into());
        assert!(!mgr.is_child_of_ewe("a"));
        assert!(!mgr.is_child_of_ewe("absent"));
        assert!(!mgr.is_child_of_ewe("root"));
    }

    #[test]
    fn scoped_draft_retains_metadata_without_polluting_sessions_or_disk() {
        let dir = std::env::temp_dir().join(format!("ewe-scoped-draft-{}-{}", std::process::id(), next_update_seq()));
        let path = dir.join("conversations.json");
        let mut mgr = AgentManager::load_or_new(&path);
        let draft = mgr.create_new_session_with_scope(Some("project-a".into()), Some(SessionScope::Studio));
        assert_eq!(mgr.active_conversation().scope, Some(SessionScope::Studio));
        assert_eq!(mgr.active_conversation().project_id.as_deref(), Some("project-a"));
        assert_eq!(mgr.active_state_json()["conversation"]["scope"], "studio");
        assert!(mgr.sessions().is_empty());
        assert!(mgr.prepare_disk_snapshot().unwrap().1.is_empty());
        mgr.record_user_turn(&draft.id, None, None, "hello".into());
        mgr.save_to_disk();
        let chat = mgr.create_new_session_with_scope(None, Some(SessionScope::Chat));
        mgr.record_user_turn(&chat.id, None, None, "chat persisted".into());
        mgr.save_to_disk();
        let reloaded = AgentManager::load_or_new(&path);
        assert_eq!(reloaded.get(&chat.id).unwrap().scope, Some(SessionScope::Chat));
        assert_eq!(reloaded.get(&draft.id).unwrap().scope, Some(SessionScope::Studio));
        assert_eq!(reloaded.get(&draft.id).unwrap().project_id.as_deref(), Some("project-a"));
        mgr.select_session_with_scope(Some(&draft.id), None, Some(SessionScope::Chat));
        assert_eq!(mgr.active_conversation().scope, Some(SessionScope::Studio));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn subagents_inherit_explicit_parent_scope_and_missing_parent_defaults_studio() {
        let mut mgr = AgentManager::new();
        for scope in [SessionScope::Chat, SessionScope::Studio] {
            let parent = format!("parent-{scope:?}");
            mgr.get_or_create(&parent).scope = Some(scope);
            let embedded = mgr.ensure_embedded_subagent_conversation(&parent, "turn", "tool", "task", None, None);
            assert_eq!(mgr.get(&embedded).unwrap().scope, Some(scope));
            let hosted_id = format!("hosted-{scope:?}");
            let hosted = mgr.ensure_hosted_subagent_conversation(&parent, &hosted_id, None, None, None, None, None);
            assert_eq!(mgr.get(&hosted).unwrap().scope, Some(scope));
            let updated = mgr.update_studio_fields(&format!("update-{scope:?}"), Some(Some(parent)), None, None);
            assert_eq!(updated.scope, Some(scope));
        }
        let orphan = mgr.ensure_hosted_subagent_conversation("missing", "orphan", None, None, None, None, None);
        assert_eq!(mgr.get(&orphan).unwrap().scope, Some(SessionScope::Studio));
    }

    #[tokio::test]
    async fn scoped_active_set_and_activity_list_rpc() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-scope-rpc-{}-{}", std::process::id(), next_update_seq()
        ));
        let path = dir.join("conversations.json");
        let manager = Arc::new(Mutex::new(AgentManager::load_or_new(&path)));
        let module = AgentModule::new(
            Arc::clone(&manager),
            Arc::new(Mutex::new(ProjectStore::new())),
            Arc::new(Mutex::new(BotStore::new())),
            Arc::new(Mutex::new(LiveSnapshotStore::new())),
            None,
            Arc::new(|| {}),
        );
        let mut registry = HostRegistry::new();
        registry.register_module(&module);
        let draft = registry.call(host_methods::AGENT_ACTIVE_SET,
            json!({ "conversationId": null, "projectId": "p", "scope": "studio" })).await.unwrap();
        assert_eq!(draft["conversation"]["scope"], "studio");
        assert_eq!(draft["conversation"]["project_id"], "p");
        assert!(draft["sessions"].as_array().unwrap().is_empty());
        assert!(manager.lock().unwrap().prepare_disk_snapshot().unwrap().1.is_empty());
        let legacy = registry.call(host_methods::AGENT_UPDATE,
            json!({ "conversationId": "legacy", "botTag": "ewe" })).await.unwrap();
        assert!(legacy["conversation"].get("scope").is_none());
        let legacy_switch = registry.call(host_methods::AGENT_ACTIVE_SET,
            json!({ "conversationId": "legacy", "scope": "chat" })).await.unwrap();
        assert!(legacy_switch["conversation"].get("scope").is_none());
        manager.lock().unwrap().delete_session("legacy");
        let id = draft["activeConversationId"].as_str().unwrap().to_string();
        let sent = registry.call(host_methods::AGENT_SEND,
            json!({ "conversationId": id, "text": "studio task", "scope": "chat" })).await.unwrap();
        assert_eq!(sent["conversation"]["scope"], "studio");
        assert_eq!(AgentManager::load_or_new(&path).get(&id).unwrap().scope, Some(SessionScope::Studio));
        let switched = registry.call(host_methods::AGENT_ACTIVE_SET,
            json!({ "conversationId": id, "scope": "chat" })).await.unwrap();
        assert_eq!(switched["conversation"]["scope"], "studio");
        {
            let mut mgr = manager.lock().unwrap();
            mgr.get_or_create("chat").scope = Some(SessionScope::Chat);
            mgr.record_user_turn("chat", None, None, "normal chat".into());
        }
        for (scope, expected) in [("chat", "chat"), ("studio", id.as_str())] {
            let feed = registry.call(host_methods::ACTIVITY_LIST, json!({ "scope": scope })).await.unwrap();
            let items = feed["items"].as_array().unwrap();
            assert!(!items.is_empty());
            assert!(items.iter().all(|i| i["conversationId"] == expected));
        }
        let all = registry.call(host_methods::ACTIVITY_LIST, json!({})).await.unwrap();
        assert_eq!(all["items"].as_array().unwrap().len(), 2);

        // 首次发送无需预先 active.set；传入 scope 优先于 Bot 标签。
        for (cid, payload, expected) in [
            ("send-studio", json!({"scope":"studio"}), "studio"),
            ("send-chat", json!({}), "chat"),
            ("send-ewe", json!({"botTag":"@EWE"}), "studio"),
            ("send-coordinator", json!({"botTag":"Coordinator"}), "studio"),
            ("send-explicit", json!({"scope":"chat", "botTag":"ewe"}), "chat"),
        ] {
            let mut payload = payload;
            payload["conversationId"] = json!(cid);
            payload["text"] = json!("hello");
            let sent = registry.call(host_methods::AGENT_SEND, payload).await.unwrap();
            assert_eq!(sent["conversation"]["scope"], expected);
        }
        let updated = registry.call(host_methods::AGENT_UPDATE,
            json!({"conversationId":"send-chat", "scope":"studio"})).await.unwrap();
        assert_eq!(updated["conversation"]["scope"], "studio");
        let cleared = registry.call(host_methods::AGENT_UPDATE,
            json!({"conversationId":"send-chat", "scope":null})).await.unwrap();
        assert!(cleared["conversation"].get("scope").is_none());
        let steered = registry.call(host_methods::AGENT_STEER,
            json!({"conversationId":"send-chat", "scope":"studio", "text":"continue"})).await.unwrap();
        assert_eq!(steered["conversation"]["scope"], "studio");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn model_family_resolution_bidirectional_update_steer_guard_and_subagent_snapshot() {
        use crate::bridge::{BoxFuture, DomainEvent, TurnControlDecision};
        use crate::model_families::{
            ModelCatalogStore, ModelFamilyStore, new_settings_file_lock,
            read_subagent_families_snapshot,
        };
        use crate::trust::ProjectTrustStore;
        use tokio::sync::mpsc;

        struct FamilyCaptureBridge {
            runtime_dir: PathBuf,
            calls: Arc<Mutex<Vec<(String, Value)>>>,
        }
        impl Bridge for FamilyCaptureBridge {
            fn name(&self) -> &'static str {
                "family-capture"
            }
            fn endpoint(&self) -> String {
                "ipc://family-test".into()
            }
            fn local_runtime_dir(&self) -> Option<PathBuf> {
                Some(self.runtime_dir.clone())
            }
            fn rpc(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
                let method = method.to_string();
                let calls = Arc::clone(&self.calls);
                Box::pin(async move {
                    calls.lock().unwrap().push((method.clone(), params.clone()));
                    match method.as_str() {
                        "agent.session_open" => Ok(json!({
                            "session_id": format!("sess-{}", params["profile_id"].as_str().unwrap_or("x")),
                        })),
                        "agent.turn_start" | "agent.turn_steer" => Ok(json!({
                            "turn_id": "turn-mf-1",
                        })),
                        _ => Ok(json!({})),
                    }
                })
            }
            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> BoxFuture<'_, anyhow::Result<BridgeStream>> {
                let (tx, _rx) = mpsc::unbounded_channel();
                let (_ftx, frx) = mpsc::unbounded_channel();
                Box::pin(async move { Ok(BridgeStream::new(1, tx, frx)) })
            }
            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: TurnControlDecision,
            ) -> BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn attach_stream(&self, _channel: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                mpsc::unbounded_channel().1
            }
            fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<DomainEvent> {
                let (_tx, rx) = tokio::sync::broadcast::channel(4);
                rx
            }
            fn poll_events(&self) -> BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async { Ok(json!({})) })
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "ewe-mf-agent-test-{}-{}",
            std::process::id(),
            next_update_seq()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let settings_path = dir.join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{
                "modelFamilies": {
                    "coding": {
                        "profile": "codex-acp",
                        "model": "/codex/i",
                        "effort": "high"
                    },
                    "fast": {
                        "model": "/haiku|mini/i",
                        "effort": "low"
                    }
                }
            }"#,
        )
        .unwrap();

        let mf_store = Arc::new(Mutex::new(ModelFamilyStore::new(
            settings_path.clone(),
            None,
            new_settings_file_lock(),
            false,
        )));
        let catalog = Arc::new(Mutex::new(ModelCatalogStore::new()));
        catalog.lock().unwrap().seed_mock_catalog();
        let trust = Arc::new(Mutex::new(ProjectTrustStore::new()));

        let manager = Arc::new(Mutex::new(AgentManager::new()));
        manager
            .lock()
            .unwrap()
            .set_model_catalog(Arc::clone(&catalog));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        bots.lock().unwrap().load_builtin_ewe().unwrap();
        bots.lock().unwrap().load_builtin_coordinator().unwrap();
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let bridge: Arc<dyn Bridge> = Arc::new(FamilyCaptureBridge {
            runtime_dir: dir.clone(),
            calls: Arc::clone(&calls),
        });

        let module = AgentModule::new(
            Arc::clone(&manager),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            Some(bridge),
            Arc::new(|| {}),
        )
        .with_model_families(
            Arc::clone(&mf_store),
            Arc::clone(&catalog),
            Arc::clone(&trust),
        );
        let mut registry = HostRegistry::new();
        registry.register_module(&module);

        // 1) 选择 coding 家族 -> 双向联动 profile_id = codex-acp
        let u1 = registry
            .call(
                host_methods::AGENT_UPDATE,
                json!({ "conversationId": "conv-mf", "modelFamily": "coding" }),
            )
            .await
            .unwrap();
        assert_eq!(u1["conversation"]["model_family"], "coding");
        assert_eq!(u1["conversation"]["profile_id"], "codex-acp");

        // 2) 手动切换 profile 到 claude-code-acp -> 自动解除冲突的 coding 家族
        let u2 = registry
            .call(
                host_methods::AGENT_UPDATE,
                json!({ "conversationId": "conv-mf", "profileId": "claude-code-acp" }),
            )
            .await
            .unwrap();
        assert!(u2["conversation"].get("model_family").is_none());
        assert_eq!(u2["conversation"]["profile_id"], "claude-code-acp");

        // 3) 切回 coding 家族并发送消息 -> 路由到 codex-acp + gpt-5.3-codex + high，且绝不透传 `/codex/i`
        registry
            .call(
                host_methods::AGENT_UPDATE,
                json!({ "conversationId": "conv-mf", "modelFamily": "coding" }),
            )
            .await
            .unwrap();
        registry
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": "conv-mf", "text": "implement feature" }),
            )
            .await
            .unwrap();

        {
            let recorded = calls.lock().unwrap();
            let open = recorded
                .iter()
                .find(|(m, _)| m == "agent.session_open")
                .unwrap()
                .1
                .clone();
            let start = recorded
                .iter()
                .find(|(m, _)| m == "agent.turn_start")
                .unwrap()
                .1
                .clone();
            assert_eq!(open["profile_id"], "codex-acp");
            assert_eq!(open["model"], "gpt-5.3-codex");
            assert_eq!(start["model"], "gpt-5.3-codex");
            assert_eq!(start["effort"], "high");
        }
        let conv = manager.lock().unwrap().get("conv-mf").unwrap();
        assert_eq!(
            conv.last_model_provenance
                .as_ref()
                .and_then(|p| p.family_id.as_deref()),
            Some("coding")
        );

        // 4) 验证共享子代理家族快照已落盘，且热更新 settings.json 后调用 refresh_subagent_family_snapshots 即刻更新
        let ctx_path = subagent_mcp_context_path(&dir, "conv-mf");
        let sub_ctx: SubagentMcpContext =
            serde_json::from_str(&std::fs::read_to_string(&ctx_path).unwrap()).unwrap();
        let snap_path = sub_ctx.families_snapshot_path.unwrap();
        let snap1 = read_subagent_families_snapshot(&snap_path).unwrap();
        assert_eq!(
            snap1["fast"].resolved_model_id.as_deref(),
            Some("gpt-5-mini")
        );

        std::fs::write(
            &settings_path,
            r#"{
                "modelFamilies": {
                    "fast": { "profile": "claude-code-acp", "model": "/haiku/i", "effort": "low" }
                }
            }"#,
        )
        .unwrap();
        mf_store.lock().unwrap().force_reload();
        manager
            .lock()
            .unwrap()
            .refresh_subagent_family_snapshots(
                &mut mf_store.lock().unwrap(),
                &catalog.lock().unwrap(),
                Some(&trust.lock().unwrap()),
            );
        let snap2 = read_subagent_families_snapshot(&snap_path).unwrap();
        assert_eq!(
            snap2["fast"].resolved_model_id.as_deref(),
            Some("claude-haiku-4-5")
        );

        // 5) Steer 运行中回合绝不触发 session_open 重开
        calls.lock().unwrap().clear();
        registry
            .call(
                host_methods::AGENT_STEER,
                json!({ "conversationId": "conv-mf", "text": "adjust plan" }),
            )
            .await
            .unwrap();
        let steer_calls = calls.lock().unwrap();
        assert!(
            !steer_calls.iter().any(|(m, _)| m == "agent.session_open"),
            "steer on active session must not reopen session"
        );
        assert!(steer_calls.iter().any(|(m, _)| m == "agent.turn_steer"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn acp_v2_subagent_updated_scope_session_id_nested_session_refs_messages_and_background() {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        {
            let mut guard = manager.lock().unwrap();
            guard.get_or_create("root-v2").title = "Root V2".into();
            guard.set_backend_binding(
                "root-v2",
                "as_root_v2".into(),
                Some("m1".into()),
                Some("pi".into()),
                None,
            );
        }
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let session_streams = SessionStreamMap::new();
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let (out_tx, _out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        spawn_turn_stream_consumer_with_session_streams(
            "root-v2".into(),
            "turn-v2-1".into(),
            BridgeStream::new(11, out_tx, in_rx),
            None,
            Arc::clone(&manager),
            Arc::clone(&snapshots),
            Arc::clone(&active_streams),
            Some(session_streams.clone()),
            Arc::clone(&notify),
        );

        for ev in [
            // 1) Subagent announcements (root -> child -> grandchild)
            json!({
                "seq": 1,
                "timestamp_ms": 1,
                "event": {
                    "type": "subagent_updated",
                    "session_id": "sub_s1",
                    "parent_session_id": "as_root_v2",
                    "title": "Explorer",
                    "description": "Search codebase",
                    "cwd": "/repo/worktrees/exp",
                    "can_cancel": true,
                    "state": "running"
                }
            }),
            json!({
                "seq": 2,
                "timestamp_ms": 2,
                "event": {
                    "type": "subagent_updated",
                    "session_id": "sub_s2",
                    "parent_session_id": "sub_s1",
                    "title": "GrepWorker",
                    "description": "Scan rust files",
                    "can_cancel": false,
                    "state": "running"
                }
            }),
            // 2) Tool calls using session_refs (works even with non-subagent tool names & nested depth)
            json!({
                "seq": 3,
                "timestamp_ms": 3,
                "event": {
                    "type": "tool_call",
                    "tool_call_id": "tc_root_dispatch",
                    "kind": "other",
                    "title": "custom_dispatch",
                    "status": "running",
                    "session_refs": ["sub_s1"]
                }
            }),
            json!({
                "seq": 4,
                "timestamp_ms": 4,
                "scope_session_id": "sub_s1",
                "event": {
                    "type": "tool_call",
                    "tool_call_id": "tc_child_dispatch",
                    "kind": "other",
                    "title": "spawn_leaf",
                    "status": "running",
                    "session_refs": ["sub_s2"]
                }
            }),
            // 3) Inbound user_message + session_message + text routed purely by scope_session_id
            json!({
                "seq": 5,
                "timestamp_ms": 5,
                "scope_session_id": "sub_s1",
                "event": {
                    "type": "user_message",
                    "message_id": "u1",
                    "text": "Inspect crates/ewe-core"
                }
            }),
            json!({
                "seq": 6,
                "timestamp_ms": 6,
                "scope_session_id": "sub_s1",
                "event": {
                    "type": "text_delta",
                    "text": "Found 3 modules."
                }
            }),
            json!({
                "seq": 7,
                "timestamp_ms": 7,
                "scope_session_id": "sub_s1",
                "event": {
                    "type": "session_message",
                    "message_id": "sm_out_1",
                    "sender_session_id": "sub_s1",
                    "recipient_session_id": "as_root_v2",
                    "text": "Summary: "
                }
            }),
            json!({
                "seq": 8,
                "timestamp_ms": 8,
                "scope_session_id": "sub_s1",
                "event": {
                    "type": "session_message_chunk",
                    "message_id": "sm_out_1",
                    "text": "all green"
                }
            }),
            // 4) Root marks sub_s1 as background before root turn completes
            json!({
                "seq": 9,
                "timestamp_ms": 9,
                "event": {
                    "type": "state_updated",
                    "state": "idle",
                    "background": [{ "type": "subagent", "session_id": "sub_s1" }]
                }
            }),
            json!({
                "seq": 10,
                "timestamp_ms": 10,
                "event": {
                    "type": "turn_completed",
                    "stop_reason": "end_turn",
                    "final_text": "Dispatched explorer in background.",
                    "duration_ms": 100
                }
            }),
        ] {
            in_tx
                .send(BridgeStreamFrame::Data(serde_json::to_vec(&ev).unwrap()))
                .unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let (child_id, grandchild_id) = {
            let guard = manager.lock().unwrap();
            let root = guard.get("root-v2").unwrap();
            assert_eq!(root.turn_state, Some(AgentTurnState::Completed));
            // Root text must NOT be polluted by child text_delta!
            assert!(
                root.messages
                    .iter()
                    .all(|m| !m.content.contains("Found 3 modules.")),
                "child text leaked into root conversation"
            );

            let child_id = guard
                .find_embedded_subagent_by_native_session_id("root-v2", "sub_s1")
                .expect("child conversation created by subagent_updated");
            let grandchild_id = guard
                .find_embedded_subagent_by_native_session_id("root-v2", "sub_s2")
                .expect("grandchild conversation created by subagent_updated");

            let child = guard.get(&child_id).unwrap();
            assert_eq!(child.parent_conversation_id.as_deref(), Some("root-v2"));
            assert_eq!(child.title, "Explorer");
            assert_eq!(child.cwd.as_deref(), Some("/repo/worktrees/exp"));
            // Background child stays Running even after root turn_completed!
            assert_eq!(child.turn_state, Some(AgentTurnState::Running));
            match &child.subagent_origin {
                Some(SubagentOrigin::EmbeddedReadOnly {
                    native_session_id,
                    parent_tool_call_id,
                    description,
                    can_cancel,
                    background,
                    ..
                }) => {
                    assert_eq!(native_session_id.as_deref(), Some("sub_s1"));
                    assert_eq!(parent_tool_call_id.as_deref(), Some("tc_root_dispatch"));
                    assert_eq!(description.as_deref(), Some("Search codebase"));
                    assert!(*can_cancel);
                    assert!(*background);
                }
                other => panic!("unexpected origin: {other:?}"),
            }
            // User message, assistant delta, and outgoing session_message all projected
            assert!(child.messages.iter().any(|m| m.role == MessageRole::User && m.content == "Inspect crates/ewe-core"));
            assert!(child.messages.iter().any(|m| m.role == MessageRole::Assistant && m.content == "Found 3 modules."));
            assert!(child.messages.iter().any(|m| m.id == "sm-sm_out_1" && m.content == "Summary: all green"));

            // Root tool_call linked to child via session_refs
            let root_step = root
                .messages
                .iter()
                .flat_map(|m| m.steps.iter())
                .find(|s| s.id.as_deref() == Some("tc_root_dispatch"))
                .expect("root tool step");
            assert_eq!(root_step.kind, "subagent");
            assert_eq!(root_step.child_conversation_id.as_deref(), Some(child_id.as_str()));

            // Grandchild parent points to child, and child tool_call linked to grandchild
            let grandchild = guard.get(&grandchild_id).unwrap();
            assert_eq!(
                grandchild.parent_conversation_id.as_deref(),
                Some(child_id.as_str())
            );
            let child_step = child
                .messages
                .iter()
                .flat_map(|m| m.steps.iter())
                .find(|s| s.id.as_deref() == Some("tc_child_dispatch"))
                .expect("child tool step");
            assert_eq!(
                child_step.child_conversation_id.as_deref(),
                Some(grandchild_id.as_str())
            );
            (child_id, grandchild_id)
        };

        assert_ne!(child_id, grandchild_id);
    }

    #[test]
    fn main_session_ignores_echoed_user_message_and_chunk_with_injected_prefix() {
        let mut mgr = AgentManager::new();
        mgr.set_backend_binding(
            "main",
            "as_main".into(),
            Some("m1".into()),
            Some("pi".into()),
            None,
        );
        // 宿主写入干净用户气泡（主会话 + @ewe 托管 + Project 绑定）。
        let (turn_id, _) = mgr.record_user_turn(
            "main",
            Some("proj-1".into()),
            Some("ewe".into()),
            "Inspect auth".into(),
        );

        let (tx, _rx) = mpsc::unbounded_channel::<BridgeStreamOutgoing>();
        let mut state = StreamProjectState::new();

        // 后端回显的完整 prompt_text（含 [Bot: @ewe] / [Project: ...] 注入前缀）必须被忽略。
        let env = json!({
            "seq": 1,
            "event": {
                "type": "user_message",
                "message_id": "u1",
                "text": "[Bot: @ewe]\nRead-only orchestrator.\n\n[Project: proj]\nAudit rules.\n\nInspect auth"
            }
        });
        let outcome = project_stream_envelope(
            &mut mgr, "main", &turn_id, 1, &tx, &env, false, None, &mut state,
        );
        assert!(
            !outcome.changed,
            "echoed user_message must be ignored in main/hosted session"
        );

        let chunk_env = json!({
            "seq": 2,
            "event": {
                "type": "user_message_chunk",
                "message_id": "u1",
                "text": " (continued)"
            }
        });
        let outcome = project_stream_envelope(
            &mut mgr, "main", &turn_id, 1, &tx, &chunk_env, false, None, &mut state,
        );
        assert!(
            !outcome.changed,
            "echoed user_message_chunk must be ignored in main/hosted session"
        );

        // `session_attach` 携带与根会话相同的 `scope_session_id` 时同样视为非子会话并忽略。
        let self_scoped_env = json!({
            "seq": 3,
            "scope_session_id": "as_main",
            "event": {
                "type": "user_message",
                "message_id": "u2",
                "text": "[Bot: @ewe]\nRead-only orchestrator.\n\nInspect auth"
            }
        });
        let outcome = project_stream_envelope(
            &mut mgr,
            "main",
            &turn_id,
            1,
            &tx,
            &self_scoped_env,
            true,
            None,
            &mut state,
        );
        assert!(
            !outcome.changed,
            "root-scoped session_attach user_message must be ignored"
        );

        let self_scoped_chunk_env = json!({
            "seq": 4,
            "scope_session_id": "as_main",
            "event": {
                "type": "user_message_chunk",
                "message_id": "u2",
                "text": " (chunk)"
            }
        });
        let outcome = project_stream_envelope(
            &mut mgr,
            "main",
            &turn_id,
            1,
            &tx,
            &self_scoped_chunk_env,
            true,
            None,
            &mut state,
        );
        assert!(
            !outcome.changed,
            "root-scoped session_attach user_message_chunk must be ignored"
        );

        let conv = mgr.get("main").unwrap();
        let user_msgs: Vec<_> = conv
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::User)
            .collect();
        assert_eq!(user_msgs.len(), 1, "only the clean host-written bubble remains");
        assert_eq!(user_msgs[0].id, "msg-u-1");
        assert_eq!(user_msgs[0].content, "Inspect auth");
        assert!(
            !conv.messages.iter().any(|m| m.id.starts_with("um-")),
            "no um-* message may be appended"
        );
    }

    #[test]
    fn scoped_embedded_subagent_projects_user_message_replacement_and_chunk_append() {
        let mut mgr = AgentManager::new();
        mgr.set_backend_binding(
            "root",
            "as_root".into(),
            Some("m1".into()),
            Some("pi".into()),
            None,
        );
        let (turn_id, _) = mgr.record_user_turn("root", None, None, "Dispatch explorer".into());

        // 父工具入参硬拆出的合成首条 `msg-u-*` 占位。
        let child_id = mgr.ensure_embedded_subagent_conversation(
            "root",
            &turn_id,
            "tc_sub",
            "Run subagent",
            Some(r#"{"subagent_type":"Explorer","description":"Audit","prompt":"placeholder"}"#),
            Some("in_progress"),
        );
        let child_conv = mgr.get(&child_id).unwrap();
        assert!(
            child_conv
                .messages
                .iter()
                .any(|m| m.id == "msg-u-tc_sub" && m.role == MessageRole::User),
            "synthetic msg-u-* placeholder expected"
        );

        let (tx, _rx) = mpsc::unbounded_channel::<BridgeStreamOutgoing>();
        let mut state = StreamProjectState::new();

        // 内生子代理的入站 user_message：原地替换合成占位为 `um-*`，而非追加重复气泡。
        let env = json!({
            "scope_tool_call_id": "tc_sub",
            "event": {
                "type": "user_message",
                "message_id": "u1",
                "text": "Inspect auth.rs"
            }
        });
        let outcome = project_stream_envelope(
            &mut mgr, "root", &turn_id, 1, &tx, &env, false, None, &mut state,
        );
        assert!(outcome.changed, "scoped user_message must project");

        // 内生子代理的入站 user_message_chunk：增量拼接到同一条 `um-*`。
        let chunk_env = json!({
            "scope_tool_call_id": "tc_sub",
            "event": {
                "type": "user_message_chunk",
                "message_id": "u1",
                "text": " deeply"
            }
        });
        let outcome = project_stream_envelope(
            &mut mgr, "root", &turn_id, 1, &tx, &chunk_env, false, None, &mut state,
        );
        assert!(outcome.changed, "scoped user_message_chunk must project");

        let child = mgr.get(&child_id).unwrap();
        let user_msgs: Vec<_> = child
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::User)
            .collect();
        assert_eq!(
            user_msgs.len(),
            1,
            "synthetic placeholder replaced, no duplicate bubble"
        );
        assert_eq!(user_msgs[0].id, "um-u1");
        assert_eq!(user_msgs[0].content, "Inspect auth.rs deeply");
    }

    #[test]
    fn scoped_embedded_subagent_by_scope_session_id_projects_user_message_and_chunk() {
        let mut mgr = AgentManager::new();
        mgr.set_backend_binding(
            "root2",
            "as_root2".into(),
            Some("m1".into()),
            Some("pi".into()),
            None,
        );
        let (turn_id, _) = mgr.record_user_turn("root2", None, None, "Delegate".into());
        let child_id = mgr.ensure_embedded_subagent_by_session(
            "root2",
            "root2",
            &turn_id,
            "child_sid",
            None,
            Some("Explorer"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let (tx, _rx) = mpsc::unbounded_channel::<BridgeStreamOutgoing>();
        let mut state = StreamProjectState::new();

        // 无合成占位时，scope_session_id 路由的入站 user_message 直接创建 `um-*`。
        let env = json!({
            "scope_session_id": "child_sid",
            "event": { "type": "user_message", "message_id": "u1", "text": "Task one" }
        });
        let outcome = project_stream_envelope(
            &mut mgr, "root2", &turn_id, 1, &tx, &env, false, None, &mut state,
        );
        assert!(outcome.changed, "scoped user_message via scope_session_id must project");

        let chunk_env = json!({
            "scope_session_id": "child_sid",
            "event": { "type": "user_message_chunk", "message_id": "u1", "text": " done" }
        });
        let outcome = project_stream_envelope(
            &mut mgr, "root2", &turn_id, 1, &tx, &chunk_env, false, None, &mut state,
        );
        assert!(outcome.changed, "scoped user_message_chunk via scope_session_id must project");

        let child = mgr.get(&child_id).unwrap();
        let user_msgs: Vec<_> = child
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::User)
            .collect();
        assert_eq!(user_msgs.len(), 1);
        assert_eq!(user_msgs[0].id, "um-u1");
        assert_eq!(user_msgs[0].content, "Task one done");
    }

    #[tokio::test]
    async fn post_idle_session_attach_streams_approvals_dedups_and_cancels_subagent() {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        {
            let mut guard = manager.lock().unwrap();
            guard.get_or_create("root-bg").title = "Root BG".into();
            guard.set_backend_binding(
                "root-bg",
                "as_root_bg".into(),
                Some("m1".into()),
                Some("pi".into()),
                None,
            );
        }
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let session_streams = SessionStreamMap::new();
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let mut reg = HostRegistry::new();
        reg.register_module(
            &AgentModule::new_with_streams(
                Arc::clone(&manager),
                Arc::clone(&projects),
                Arc::clone(&bots),
                Arc::clone(&snapshots),
                None,
                Arc::clone(&active_streams),
                Arc::clone(&notify),
            )
            .with_session_streams(session_streams.clone()),
        );

        let (turn_out_tx, _turn_out_rx) = mpsc::unbounded_channel();
        let (turn_in_tx, turn_in_rx) = mpsc::unbounded_channel();
        spawn_turn_stream_consumer_with_session_streams(
            "root-bg".into(),
            "turn-bg-1".into(),
            BridgeStream::new(21, turn_out_tx, turn_in_rx),
            None,
            Arc::clone(&manager),
            Arc::clone(&snapshots),
            Arc::clone(&active_streams),
            Some(session_streams.clone()),
            Arc::clone(&notify),
        );

        let (sess_out_tx, mut sess_out_rx) = mpsc::unbounded_channel();
        let (sess_in_tx, sess_in_rx) = mpsc::unbounded_channel();
        spawn_session_stream_consumer(
            "root-bg".into(),
            BridgeStream::new(22, sess_out_tx, sess_in_rx),
            None,
            Arc::clone(&manager),
            Arc::clone(&snapshots),
            session_streams.clone(),
            Arc::clone(&notify),
        );

        // 1) Active turn: both turn_attach and session_attach receive mirrored delta "part1 " -> must dedup!
        let announce = json!({
            "seq": 1,
            "timestamp_ms": 1,
            "event": {
                "type": "subagent_updated",
                "session_id": "bg_s1",
                "parent_session_id": "as_root_bg",
                "title": "BgWorker",
                "can_cancel": true,
                "state": "running"
            }
        });
        let announce_uncancellable = json!({
            "seq": 2,
            "timestamp_ms": 2,
            "event": {
                "type": "subagent_updated",
                "session_id": "bg_s2",
                "parent_session_id": "as_root_bg",
                "title": "ReadonlyWorker",
                "can_cancel": false,
                "state": "running"
            }
        });
        let delta1 = json!({
            "seq": 3,
            "timestamp_ms": 3,
            "scope_session_id": "bg_s1",
            "event": { "type": "text_delta", "text": "part1 " }
        });
        let bg_state = json!({
            "seq": 4,
            "timestamp_ms": 4,
            "event": {
                "type": "state_updated",
                "state": "idle",
                "background": [
                    { "type": "subagent", "session_id": "bg_s1" },
                    { "type": "subagent", "session_id": "bg_s2" }
                ]
            }
        });
        let turn_done = json!({
            "seq": 5,
            "timestamp_ms": 5,
            "event": {
                "type": "turn_completed",
                "stop_reason": "end_turn",
                "final_text": "Running in background.",
                "duration_ms": 50
            }
        });

        for ev in [&announce, &announce_uncancellable, &delta1, &bg_state, &turn_done] {
            turn_in_tx
                .send(BridgeStreamFrame::Data(serde_json::to_vec(ev).unwrap()))
                .unwrap();
        }
        // Mirror onto session_attach (same delta1!)
        for ev in [&announce, &announce_uncancellable, &delta1, &bg_state] {
            sess_in_tx
                .send(BridgeStreamFrame::Data(serde_json::to_vec(ev).unwrap()))
                .unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // 2) Post-idle: turn_attach is closed; session_attach delivers new delta + permission request
        for ev in [
            json!({
                "seq": 5,
                "timestamp_ms": 10,
                "scope_session_id": "bg_s1",
                "event": { "type": "text_delta", "text": "part2" }
            }),
            json!({
                "seq": 6,
                "timestamp_ms": 11,
                "scope_session_id": "bg_s1",
                "event": {
                    "type": "permission_requested",
                    "request_id": "perm_bg_1",
                    "title": "Write report.md",
                    "options": [{ "option_id": "allow", "name": "Allow" }]
                }
            }),
        ] {
            sess_in_tx
                .send(BridgeStreamFrame::Data(serde_json::to_vec(&ev).unwrap()))
                .unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let (bg1_id, bg2_id) = {
            let guard = manager.lock().unwrap();
            let bg1_id = guard
                .find_embedded_subagent_by_native_session_id("root-bg", "bg_s1")
                .unwrap();
            let bg2_id = guard
                .find_embedded_subagent_by_native_session_id("root-bg", "bg_s2")
                .unwrap();
            let bg1 = guard.get(&bg1_id).unwrap();
            let assistant_text: String = bg1
                .messages
                .iter()
                .filter(|m| m.role == MessageRole::Assistant)
                .map(|m| m.content.as_str())
                .collect();
            assert_eq!(assistant_text, "part1 part2");
            assert_eq!(bg1.turn_state, Some(AgentTurnState::WaitingPermission));
            assert_eq!(bg1.pending_permissions.len(), 1);
            (bg1_id, bg2_id)
        };

        // 3) Approve post-idle permission -> must flow over session_attach
        let approve_res = reg
            .call(
                host_methods::AGENT_APPROVE,
                json!({
                    "conversationId": bg1_id,
                    "requestId": "perm_bg_1",
                    "allow": true
                }),
            )
            .await
            .unwrap();
        assert_eq!(approve_res["resolved"], true);
        match sess_out_rx.recv().await {
            Some(BridgeStreamOutgoing::TurnDecision(TurnControlDecision::PermissionResponse {
                request_id,
                allow,
                ..
            })) => {
                assert_eq!(request_id, "perm_bg_1");
                assert!(allow);
            }
            other => panic!("expected PermissionResponse on session_attach, got {other:?}"),
        }

        // 4) Cancel can_cancel=false subagent -> rejected cleanly, neither child nor parent cancelled
        let reject_res = reg
            .call(
                host_methods::AGENT_CANCEL,
                json!({ "conversationId": bg2_id, "reason": "user_stop" }),
            )
            .await
            .unwrap();
        assert_eq!(reject_res["ok"], false);
        assert_eq!(reject_res["cancelled"], false);
        assert_eq!(
            manager.lock().unwrap().get(&bg2_id).unwrap().turn_state,
            Some(AgentTurnState::Running)
        );

        // 5) Cancel can_cancel=true subagent -> CancelSubagent sent over session_attach; parent stays Completed
        let cancel_res = reg
            .call(
                host_methods::AGENT_CANCEL,
                json!({ "conversationId": bg1_id, "reason": "user_stop" }),
            )
            .await
            .unwrap();
        assert_eq!(cancel_res["ok"], true);
        assert_eq!(cancel_res["cancelled"], true);
        match sess_out_rx.recv().await {
            Some(BridgeStreamOutgoing::TurnDecision(TurnControlDecision::CancelSubagent {
                session_id,
                reason,
            })) => {
                assert_eq!(session_id, "bg_s1");
                assert_eq!(reason.as_deref(), Some("user_stop"));
            }
            other => panic!("expected CancelSubagent on session_attach, got {other:?}"),
        }
        {
            let guard = manager.lock().unwrap();
            assert_eq!(
                guard.get(&bg1_id).unwrap().turn_state,
                Some(AgentTurnState::Cancelled)
            );
            assert_eq!(
                guard.get("root-bg").unwrap().turn_state,
                Some(AgentTurnState::Completed)
            );
        }
    }

    #[test]
    fn tool_status_and_turn_state_mapping_handles_cancelled_variants() {
        for raw in ["cancelled", "canceled", "aborted", "CANCELLED", "Aborted"] {
            assert_eq!(normalize_tool_status(raw), "cancelled", "raw={raw}");
            assert_eq!(
                tool_status_to_turn_state(raw),
                AgentTurnState::Cancelled,
                "raw={raw}"
            );
        }
        assert_eq!(
            turn_state_to_step_status(AgentTurnState::Running),
            "running"
        );
        assert_eq!(
            turn_state_to_step_status(AgentTurnState::WaitingPermission),
            "blocked"
        );
        assert_eq!(
            turn_state_to_step_status(AgentTurnState::Completed),
            "done"
        );
        assert_eq!(
            turn_state_to_step_status(AgentTurnState::Cancelled),
            "cancelled"
        );
        assert_eq!(
            turn_state_to_step_status(AgentTurnState::Failed),
            "failed"
        );
        assert_eq!(
            turn_state_to_step_status(AgentTurnState::Unknown),
            "failed"
        );
    }

    #[test]
    fn converge_embedded_subagents_completed_vs_cancelled_behavior() {
        let mut mgr = AgentManager::new();
        let ptid = "turn-conv-diff";
        mgr.get_or_create("parent-1").turn_state = Some(AgentTurnState::Running);

        let sync_id = mgr.ensure_embedded_subagent_conversation(
            "parent-1",
            ptid,
            "tc_sync",
            "Agent",
            None,
            Some("running"),
        );
        let bg_id = mgr.ensure_embedded_subagent_conversation(
            "parent-1",
            ptid,
            "tc_bg",
            "Agent",
            None,
            Some("running"),
        );
        mgr.mark_embedded_subagent_background(&bg_id, Some("bg001".into()));

        mgr.upsert_tool_step(
            "parent-1",
            ptid,
            ToolStep {
                id: Some("tc_sync".into()),
                kind: "subagent".into(),
                label: "Sync child".into(),
                status: "running".into(),
                child_conversation_id: Some(sync_id.clone()),
                ..Default::default()
            },
        );
        mgr.upsert_tool_step(
            "parent-1",
            ptid,
            ToolStep {
                id: Some("tc_bg".into()),
                kind: "subagent".into(),
                label: "Bg child".into(),
                status: "running".into(),
                child_conversation_id: Some(bg_id.clone()),
                ..Default::default()
            },
        );

        // 1) Completed: only sync converges to Completed/"done"; background stays Running/"running"
        mgr.converge_embedded_subagents("parent-1", ptid, AgentTurnState::Completed);
        assert_eq!(
            mgr.get(&sync_id).unwrap().turn_state,
            Some(AgentTurnState::Completed)
        );
        assert_eq!(
            mgr.get(&bg_id).unwrap().turn_state,
            Some(AgentTurnState::Running)
        );
        let parent = mgr.get("parent-1").unwrap();
        let step_status = |id: &str| {
            parent
                .messages
                .iter()
                .flat_map(|m| &m.steps)
                .find(|s| s.id.as_deref() == Some(id))
                .unwrap()
                .status
                .clone()
        };
        assert_eq!(step_status("tc_sync"), "done");
        assert_eq!(step_status("tc_bg"), "running");

        // 2) Cancelled: both sync and background (even across turns when parent_turn_id is empty) converge to Cancelled/"cancelled"
        let sync2_id = mgr.ensure_embedded_subagent_conversation(
            "parent-1",
            "turn-2",
            "tc_sync_2",
            "Agent",
            None,
            Some("running"),
        );
        mgr.upsert_tool_step(
            "parent-1",
            "turn-2",
            ToolStep {
                id: Some("tc_sync_2".into()),
                kind: "subagent".into(),
                label: "Sync child 2".into(),
                status: "running".into(),
                child_conversation_id: Some(sync2_id.clone()),
                ..Default::default()
            },
        );
        mgr.converge_embedded_subagents("parent-1", "", AgentTurnState::Cancelled);
        assert_eq!(
            mgr.get(&bg_id).unwrap().turn_state,
            Some(AgentTurnState::Cancelled)
        );
        assert_eq!(
            mgr.get(&sync2_id).unwrap().turn_state,
            Some(AgentTurnState::Cancelled)
        );
        let parent = mgr.get("parent-1").unwrap();
        let step_status2 = |id: &str| {
            parent
                .messages
                .iter()
                .flat_map(|m| &m.steps)
                .find(|s| s.id.as_deref() == Some(id))
                .unwrap()
                .status
                .clone()
        };
        assert_eq!(step_status2("tc_bg"), "cancelled");
        assert_eq!(step_status2("tc_sync_2"), "cancelled");
    }

    #[tokio::test]
    async fn agent_cancel_cascades_embedded_and_hosted_descendants_and_persists() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-cancel-cascade-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let persist_path = dir.join("conversations.json");

        let manager = Arc::new(Mutex::new(AgentManager::load_or_new(&persist_path)));
        let (sync_id, bg_id, hosted_id, grandchild_id) = {
            let mut mgr = manager.lock().unwrap();
            {
                let root = mgr.get_or_create("conv-root");
                root.turn_state = Some(AgentTurnState::Running);
                root.active_turn_id = Some("turn-root".into());
                root.backend_session_id = Some("as_root".into());
            }
            let sync_id = mgr.ensure_embedded_subagent_conversation(
                "conv-root",
                "turn-root",
                "tc_direct_sync",
                "Agent",
                None,
                Some("running"),
            );
            let bg_id = mgr.ensure_embedded_subagent_conversation(
                "conv-root",
                "turn-root",
                "tc_direct_bg",
                "Agent",
                None,
                Some("running"),
            );
            mgr.mark_embedded_subagent_background(&bg_id, Some("bg_direct".into()));
            mgr.upsert_tool_step(
                "conv-root",
                "turn-root",
                ToolStep {
                    id: Some("tc_direct_sync".into()),
                    kind: "subagent".into(),
                    label: "Direct sync".into(),
                    status: "running".into(),
                    child_conversation_id: Some(sync_id.clone()),
                    ..Default::default()
                },
            );
            mgr.upsert_tool_step(
                "conv-root",
                "turn-root",
                ToolStep {
                    id: Some("tc_direct_bg".into()),
                    kind: "subagent".into(),
                    label: "Direct bg".into(),
                    status: "running".into(),
                    child_conversation_id: Some(bg_id.clone()),
                    ..Default::default()
                },
            );
            mgr.upsert_tool_step(
                "conv-root",
                "turn-root",
                ToolStep {
                    id: Some("tc_hosted".into()),
                    kind: "subagent".into(),
                    label: "Hosted child".into(),
                    status: "running".into(),
                    ..Default::default()
                },
            );
            let hosted_id = mgr.ensure_hosted_subagent_conversation(
                "conv-root",
                "as_hosted",
                Some("turn-hosted"),
                Some("tc_hosted"),
                Some("worker"),
                None,
                None,
            );
            let grandchild_id = mgr.ensure_embedded_subagent_conversation(
                &hosted_id,
                "turn-hosted",
                "tc_grand_bg",
                "Agent",
                None,
                Some("running"),
            );
            mgr.mark_embedded_subagent_background(&grandchild_id, Some("bg_grand".into()));
            mgr.upsert_tool_step(
                &hosted_id,
                "turn-hosted",
                ToolStep {
                    id: Some("tc_grand_bg".into()),
                    kind: "subagent".into(),
                    label: "Grand bg".into(),
                    status: "running".into(),
                    child_conversation_id: Some(grandchild_id.clone()),
                    ..Default::default()
                },
            );
            mgr.save_to_disk();
            (sync_id, bg_id, hosted_id, grandchild_id)
        };

        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let module = AgentModule::new(
            Arc::clone(&manager),
            projects,
            bots,
            snapshots,
            None,
            Arc::new(|| {}),
        );
        let mut registry = HostRegistry::new();
        registry.register_module(&module);

        registry
            .call(
                host_methods::AGENT_CANCEL,
                json!({ "conversationId": "conv-root", "reason": "user_cancelled" }),
            )
            .await
            .unwrap();

        // Reload from disk to verify persistence of all converged children & parent steps
        let reloaded = AgentManager::load_or_new(&persist_path);
        for cid in ["conv-root", &sync_id, &bg_id, &hosted_id, &grandchild_id] {
            let conv = reloaded.get(cid).unwrap();
            assert_eq!(
                conv.turn_state,
                Some(AgentTurnState::Cancelled),
                "conv {cid} should be Cancelled"
            );
            assert!(conv.pending_permissions.is_empty());
            assert!(conv.active_channel.is_none());
        }
        let find_step_status = |conv_id: &str, tc_id: &str| {
            reloaded
                .get(conv_id)
                .unwrap()
                .messages
                .iter()
                .flat_map(|m| &m.steps)
                .find(|s| s.id.as_deref() == Some(tc_id))
                .unwrap()
                .status
                .clone()
        };
        assert_eq!(find_step_status("conv-root", "tc_direct_sync"), "cancelled");
        assert_eq!(find_step_status("conv-root", "tc_direct_bg"), "cancelled");
        assert_eq!(find_step_status("conv-root", "tc_hosted"), "cancelled");
        assert_eq!(find_step_status(&hosted_id, "tc_grand_bg"), "cancelled");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handle_hosted_domain_event_cancelled_converges_embedded_children_and_steps() {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let on_changed: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let (hosted_id, bg_child_id) = {
            let mut mgr = manager.lock().unwrap();
            {
                let root = mgr.get_or_create("conv-top");
                root.backend_session_id = Some("as_top".into());
                root.turn_state = Some(AgentTurnState::Running);
                root.active_turn_id = Some("turn-top".into());
            }
            mgr.upsert_tool_step(
                "conv-top",
                "turn-top",
                ToolStep {
                    id: Some("tc_top_hosted".into()),
                    kind: "subagent".into(),
                    label: "Hosted".into(),
                    status: "running".into(),
                    ..Default::default()
                },
            );
            let hosted_id = mgr.ensure_hosted_subagent_conversation(
                "conv-top",
                "as_child_hosted",
                Some("turn-h1"),
                Some("tc_top_hosted"),
                Some("worker"),
                None,
                None,
            );
            let bg_child_id = mgr.ensure_embedded_subagent_conversation(
                &hosted_id,
                "turn-h1",
                "tc_emb_bg",
                "Agent",
                None,
                Some("running"),
            );
            mgr.mark_embedded_subagent_background(&bg_child_id, Some("emb123".into()));
            mgr.upsert_tool_step(
                &hosted_id,
                "turn-h1",
                ToolStep {
                    id: Some("tc_emb_bg".into()),
                    kind: "subagent".into(),
                    label: "Embedded bg".into(),
                    status: "running".into(),
                    child_conversation_id: Some(bg_child_id.clone()),
                    ..Default::default()
                },
            );
            (hosted_id, bg_child_id)
        };

        let event = crate::bridge::DomainEvent::AgentTurnUpdated {
            conversation_id: "as_child_hosted".into(),
            turn_id: "turn-h1".into(),
            state: AgentTurnState::Cancelled,
            parent_session_id: Some("as_top".into()),
            delta: None,
        };
        let handled = handle_hosted_domain_event(
            &event,
            None,
            &manager,
            &snapshots,
            &active_streams,
            None,
            &on_changed,
        );
        assert!(handled);

        let mgr = manager.lock().unwrap();
        assert_eq!(
            mgr.get(&hosted_id).unwrap().turn_state,
            Some(AgentTurnState::Cancelled)
        );
        assert_eq!(
            mgr.get(&bg_child_id).unwrap().turn_state,
            Some(AgentTurnState::Cancelled)
        );
        let hosted_step = mgr
            .get(&hosted_id)
            .unwrap()
            .messages
            .iter()
            .flat_map(|m| &m.steps)
            .find(|s| s.id.as_deref() == Some("tc_emb_bg"))
            .unwrap()
            .status
            .clone();
        assert_eq!(hosted_step, "cancelled");
        let top_step = mgr
            .get("conv-top")
            .unwrap()
            .messages
            .iter()
            .flat_map(|m| &m.steps)
            .find(|s| s.id.as_deref() == Some("tc_top_hosted"))
            .unwrap()
            .status
            .clone();
        assert_eq!(top_step, "cancelled");
    }

    #[test]
    fn load_or_new_heals_stale_embedded_subagents_and_persists() {
        let dir = std::env::temp_dir().join(format!(
            "ewe-heal-stale-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let persist_path = dir.join("conversations.json");

        // Seed stale conversations on disk directly without running heal yet
        let mut seed = AgentManager::new();

        // Case A: Cancelled parent with running background:true EmbeddedReadOnly child (repro bug)
        {
            let p = seed.get_or_create("parent-cancelled");
            p.turn_state = Some(AgentTurnState::Cancelled);
        }
        let bg_under_cancelled = seed.ensure_embedded_subagent_conversation(
            "parent-cancelled",
            "turn-c",
            "tc_c_bg",
            "Agent",
            None,
            Some("running"),
        );
        seed.mark_embedded_subagent_background(&bg_under_cancelled, Some("bg_c".into()));
        seed.upsert_tool_step(
            "parent-cancelled",
            "turn-c",
            ToolStep {
                id: Some("tc_c_bg".into()),
                kind: "subagent".into(),
                label: "Bg under cancelled".into(),
                status: "running".into(),
                child_conversation_id: Some(bg_under_cancelled.clone()),
                ..Default::default()
            },
        );

        // Case B: Completed parent with sync (must heal) and background:true (must stay Running)
        {
            let p = seed.get_or_create("parent-completed");
            p.turn_state = Some(AgentTurnState::Completed);
        }
        let sync_under_completed = seed.ensure_embedded_subagent_conversation(
            "parent-completed",
            "turn-d",
            "tc_d_sync",
            "Agent",
            None,
            Some("running"),
        );
        let bg_under_completed = seed.ensure_embedded_subagent_conversation(
            "parent-completed",
            "turn-d",
            "tc_d_bg",
            "Agent",
            None,
            Some("running"),
        );
        seed.mark_embedded_subagent_background(&bg_under_completed, Some("bg_d".into()));
        seed.upsert_tool_step(
            "parent-completed",
            "turn-d",
            ToolStep {
                id: Some("tc_d_sync".into()),
                kind: "subagent".into(),
                label: "Sync under completed".into(),
                status: "running".into(),
                child_conversation_id: Some(sync_under_completed.clone()),
                ..Default::default()
            },
        );
        seed.upsert_tool_step(
            "parent-completed",
            "turn-d",
            ToolStep {
                id: Some("tc_d_bg".into()),
                kind: "subagent".into(),
                label: "Bg under completed".into(),
                status: "running".into(),
                child_conversation_id: Some(bg_under_completed.clone()),
                ..Default::default()
            },
        );

        // Case C: Already-terminal embedded & hosted children with lingering "running"/"blocked" parent steps
        let done_embedded = seed.ensure_embedded_subagent_conversation(
            "parent-completed",
            "turn-d",
            "tc_d_done_stale",
            "Agent",
            None,
            Some("done"),
        );
        seed.upsert_tool_step(
            "parent-completed",
            "turn-d",
            ToolStep {
                id: Some("tc_d_done_stale".into()),
                kind: "subagent".into(),
                label: "Done stale step".into(),
                status: "running".into(),
                child_conversation_id: Some(done_embedded.clone()),
                ..Default::default()
            },
        );
        seed.upsert_tool_step(
            "parent-completed",
            "turn-d",
            ToolStep {
                id: Some("tc_d_hosted_stale".into()),
                kind: "subagent".into(),
                label: "Hosted cancelled stale step".into(),
                status: "blocked".into(),
                ..Default::default()
            },
        );
        let hosted_cancelled = seed.ensure_hosted_subagent_conversation(
            "parent-completed",
            "as_hosted_done",
            Some("turn-hc"),
            Some("tc_d_hosted_stale"),
            Some("worker"),
            None,
            None,
        );
        seed.conversations
            .get_mut(&hosted_cancelled)
            .unwrap()
            .turn_state = Some(AgentTurnState::Cancelled);

        // Case D: Orphan embedded child whose parent conversation does not exist
        let mut orphan = Conversation::new("sub:missing-parent:tc_orphan");
        orphan.parent_conversation_id = Some("missing-parent".into());
        orphan.turn_state = Some(AgentTurnState::Running);
        orphan.subagent_origin = Some(SubagentOrigin::EmbeddedReadOnly {
            parent_turn_id: "turn-x".into(),
            parent_tool_call_id: Some("tc_orphan".into()),
            native_session_id: None,
            description: None,
            cwd: None,
            can_cancel: false,
            error_message: None,
            background: true,
            background_agent_id: None,
        });
        seed.conversations.insert(orphan.id.clone(), orphan);

        // Write raw JSON directly to disk
        let raw_items: Vec<Conversation> = seed.conversations.values().cloned().collect();
        write_conversations_snapshot(&persist_path, &raw_items);

        // Loading must auto-heal and persist back to disk
        let healed = AgentManager::load_or_new(&persist_path);
        assert_eq!(
            healed.get(&bg_under_cancelled).unwrap().turn_state,
            Some(AgentTurnState::Cancelled)
        );
        assert_eq!(
            healed.get(&sync_under_completed).unwrap().turn_state,
            Some(AgentTurnState::Completed)
        );
        assert_eq!(
            healed.get(&bg_under_completed).unwrap().turn_state,
            Some(AgentTurnState::Running),
            "background child under Completed parent must be kept for bootstrap reconciliation"
        );
        assert_eq!(
            healed
                .get("sub:missing-parent:tc_orphan")
                .unwrap()
                .turn_state,
            Some(AgentTurnState::Cancelled)
        );

        let step_status = |mgr: &AgentManager, conv_id: &str, tc_id: &str| {
            mgr.get(conv_id)
                .unwrap()
                .messages
                .iter()
                .flat_map(|m| &m.steps)
                .find(|s| s.id.as_deref() == Some(tc_id))
                .unwrap()
                .status
                .clone()
        };
        assert_eq!(step_status(&healed, "parent-cancelled", "tc_c_bg"), "cancelled");
        assert_eq!(step_status(&healed, "parent-completed", "tc_d_sync"), "done");
        assert_eq!(step_status(&healed, "parent-completed", "tc_d_bg"), "running");
        assert_eq!(
            step_status(&healed, "parent-completed", "tc_d_done_stale"),
            "done"
        );
        assert_eq!(
            step_status(&healed, "parent-completed", "tc_d_hosted_stale"),
            "cancelled"
        );

        // Second load from disk should be idempotent (healed state was persisted)
        let mut second = AgentManager::load_or_new(&persist_path);
        assert!(!second.heal_stale_embedded_subagents());
        assert_eq!(
            second.get(&bg_under_cancelled).unwrap().turn_state,
            Some(AgentTurnState::Cancelled)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn converge_orphaned_embedded_subagents_marks_lost_worker_background_children_unknown() {
        let mut mgr = AgentManager::new();

        // Completed parent whose backend session disappeared from Worker
        {
            let p = mgr.get_or_create("parent-lost");
            p.turn_state = Some(AgentTurnState::Completed);
            p.backend_session_id = Some("as_dead".into());
        }
        let bg_lost = mgr.ensure_embedded_subagent_conversation(
            "parent-lost",
            "turn-lost",
            "tc_bg_lost",
            "Agent",
            None,
            Some("running"),
        );
        mgr.mark_embedded_subagent_background(&bg_lost, Some("bg_dead".into()));
        mgr.upsert_tool_step(
            "parent-lost",
            "turn-lost",
            ToolStep {
                id: Some("tc_bg_lost".into()),
                kind: "subagent".into(),
                label: "Bg lost".into(),
                status: "running".into(),
                child_conversation_id: Some(bg_lost.clone()),
                ..Default::default()
            },
        );

        // Completed parent whose backend session is still alive on Worker
        {
            let p = mgr.get_or_create("parent-alive");
            p.turn_state = Some(AgentTurnState::Completed);
            p.backend_session_id = Some("as_alive".into());
        }
        let bg_alive = mgr.ensure_embedded_subagent_conversation(
            "parent-alive",
            "turn-alive",
            "tc_bg_alive",
            "Agent",
            None,
            Some("running"),
        );
        mgr.mark_embedded_subagent_background(&bg_alive, Some("bg_live".into()));
        mgr.upsert_tool_step(
            "parent-alive",
            "turn-alive",
            ToolStep {
                id: Some("tc_bg_alive".into()),
                kind: "subagent".into(),
                label: "Bg alive".into(),
                status: "running".into(),
                child_conversation_id: Some(bg_alive.clone()),
                ..Default::default()
            },
        );

        let seen: HashSet<String> = HashSet::from(["as_alive".to_string()]);
        let changed = mgr.converge_orphaned_embedded_subagents(&seen);
        assert!(changed);

        assert_eq!(
            mgr.get(&bg_lost).unwrap().turn_state,
            Some(AgentTurnState::Unknown)
        );
        assert_eq!(
            mgr.get(&bg_alive).unwrap().turn_state,
            Some(AgentTurnState::Running)
        );

        let lost_step = mgr
            .get("parent-lost")
            .unwrap()
            .messages
            .iter()
            .flat_map(|m| &m.steps)
            .find(|s| s.id.as_deref() == Some("tc_bg_lost"))
            .unwrap()
            .status
            .clone();
        assert_eq!(lost_step, "failed");

        let alive_step = mgr
            .get("parent-alive")
            .unwrap()
            .messages
            .iter()
            .flat_map(|m| &m.steps)
            .find(|s| s.id.as_deref() == Some("tc_bg_alive"))
            .unwrap()
            .status
            .clone();
        assert_eq!(alive_step, "running");

        // Second call is a no-op
        assert!(!mgr.converge_orphaned_embedded_subagents(&seen));
    }

    #[tokio::test]
    async fn passive_parent_cancel_with_active_hosted_children_transitions_to_idle_and_auto_resumes_once()
    {
        use crate::bridge::{
            BoxFuture, Bridge, BridgeStream, BridgeStreamFrame, DomainEvent, TurnControlDecision,
        };
        use tokio::sync::{broadcast, mpsc};

        struct ResumeMockBridge {
            rpc_calls: Arc<Mutex<Vec<(String, Value)>>>,
            events: broadcast::Sender<DomainEvent>,
        }

        impl Bridge for ResumeMockBridge {
            fn name(&self) -> &'static str {
                "resume-mock"
            }
            fn endpoint(&self) -> String {
                "mock://resume".into()
            }
            fn mode(&self) -> crate::bridge::BridgeMode {
                crate::bridge::BridgeMode::LocalOnly
            }
            fn rpc(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
                let method = method.to_string();
                let calls = Arc::clone(&self.rpc_calls);
                Box::pin(async move {
                    calls.lock().unwrap().push((method.clone(), params.clone()));
                    match method.as_str() {
                        "agent.turn_get" => Ok(json!({
                            "state": "completed",
                            "final_text": "child finished via turn_get",
                        })),
                        "agent.turn_start" => Ok(json!({
                            "turn_id": "turn-auto-resume-1",
                        })),
                        _ => Ok(json!({})),
                    }
                })
            }
            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> BoxFuture<'_, anyhow::Result<BridgeStream>> {
                Box::pin(async move {
                    let (out_tx, _out_rx) = mpsc::unbounded_channel();
                    let (in_tx, in_rx) = mpsc::unbounded_channel();
                    let done = json!({
                        "seq": 1,
                        "event": {
                            "type": "turn_completed",
                            "stop_reason": "end_turn",
                            "final_text": "验收完成",
                        }
                    });
                    let _ = in_tx.send(BridgeStreamFrame::Data(
                        serde_json::to_vec(&done).unwrap(),
                    ));
                    let _ = in_tx.send(BridgeStreamFrame::Closed);
                    Ok(BridgeStream::new(99, out_tx, in_rx))
                })
            }
            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: TurnControlDecision,
            ) -> BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn attach_stream(&self, _channel: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                let (_tx, rx) = mpsc::unbounded_channel();
                rx
            }
            fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
                self.events.subscribe()
            }
            fn poll_events(&self) -> BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async { Ok(json!({})) })
            }
        }

        let rpc_calls = Arc::new(Mutex::new(Vec::new()));
        let (ev_tx, _) = broadcast::channel(16);
        let bridge: Arc<dyn Bridge> = Arc::new(ResumeMockBridge {
            rpc_calls: Arc::clone(&rpc_calls),
            events: ev_tx,
        });

        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let (child1_id, child2_id, emb_id) = {
            let mut mgr = manager.lock().unwrap();
            {
                let parent = mgr.get_or_create("parent-coord");
                parent.backend_session_id = Some("as_parent".into());
                parent.active_bot_tag = Some("@coordinator".into());
                parent.active_turn_id = Some("turn-p1".into());
                parent.turn_state = Some(AgentTurnState::Running);
                parent.model = Some("claude-opus".into());
            }
            mgr.set_disallowed_tools("parent-coord", vec!["write".into(), "edit".into()]);

            let c1 = mgr.ensure_hosted_subagent_conversation(
                "parent-coord",
                "as_child_1",
                Some("turn-c1"),
                Some("tc_1"),
                Some("Coder"),
                None,
                None,
            );
            mgr.append_assistant_delta(&c1, "turn-c1", "实现了状态机修复");
            let c2 = mgr.ensure_hosted_subagent_conversation(
                "parent-coord",
                "as_child_2",
                Some("turn-c2"),
                Some("tc_2"),
                Some("Reviewer"),
                None,
                None,
            );
            let emb = mgr.ensure_embedded_subagent_conversation(
                "parent-coord",
                "turn-p1",
                "tc_emb",
                "Explore",
                None,
                Some("running"),
            );
            (c1, c2, emb)
        };

        // 1) 父会话在未显式取消的情况下收到 turn_completed(cancelled)（模拟 1800s watchdog 超时）
        let (out_tx, _out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let parent_stream = BridgeStream::new(11, out_tx, in_rx);
        spawn_turn_stream_consumer_with_bridge(
            "parent-coord".into(),
            "turn-p1".into(),
            parent_stream,
            Some(Arc::clone(&bridge)),
            Arc::clone(&manager),
            Arc::clone(&snapshots),
            Arc::clone(&active_streams),
            Arc::clone(&notify),
        );
        let cancel_env = json!({
            "seq": 1,
            "event": {
                "type": "turn_completed",
                "stop_reason": "cancelled",
            }
        });
        in_tx
            .send(BridgeStreamFrame::Data(
                serde_json::to_vec(&cancel_env).unwrap(),
            ))
            .unwrap();
        in_tx.send(BridgeStreamFrame::Closed).unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let done = {
                    let mgr = manager.lock().unwrap();
                    let p = mgr.get("parent-coord").unwrap();
                    p.turn_state == Some(AgentTurnState::Idle) && p.active_channel.is_none()
                };
                if done {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("parent should transition to Idle on passive cancel with active hosted children");

        {
            let mgr = manager.lock().unwrap();
            let parent = mgr.get("parent-coord").unwrap();
            assert_eq!(parent.turn_state, Some(AgentTurnState::Idle));
            assert!(parent.awaiting_children_resume);
            assert_eq!(parent.auto_resume_count, 0);
            assert!(parent.messages.iter().any(|m| {
                m.role == MessageRole::System
                    && m.level == Some(SystemNoticeLevel::Warning)
                    && m.content.contains("已转为待命（idle）")
            }));
            // B 类内生子代理收敛为 Cancelled，A 类 Hosted 子会话保持 Running
            assert_eq!(
                mgr.get(&emb_id).unwrap().turn_state,
                Some(AgentTurnState::Cancelled)
            );
            assert_eq!(
                mgr.get(&child1_id).unwrap().turn_state,
                Some(AgentTurnState::Running)
            );
            assert_eq!(
                mgr.get(&child2_id).unwrap().turn_state,
                Some(AgentTurnState::Running)
            );
        }

        // 2) 第一个 Hosted 子会话完成：还有第二个在运行，父会话保持 Idle 且不触发唤醒
        handle_hosted_domain_event(
            &DomainEvent::AgentTurnUpdated {
                conversation_id: "as_child_1".into(),
                turn_id: "turn-c1".into(),
                state: AgentTurnState::Completed,
                parent_session_id: Some("as_parent".into()),
                delta: None,
            },
            Some(Arc::clone(&bridge)),
            &manager,
            &snapshots,
            &active_streams,
            None,
            &notify,
        );
        {
            let mgr = manager.lock().unwrap();
            let parent = mgr.get("parent-coord").unwrap();
            assert_eq!(parent.turn_state, Some(AgentTurnState::Idle));
            assert!(parent.awaiting_children_resume);
            assert!(
                !rpc_calls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(m, _)| m == "agent.turn_start"),
                "must not auto-resume while child-2 is still running"
            );
        }

        // 3) 最后一个 Hosted 子会话完成：自动唤醒父会话一次，保留 read_only 并完成验收回合
        handle_hosted_domain_event(
            &DomainEvent::AgentTurnUpdated {
                conversation_id: "as_child_2".into(),
                turn_id: "turn-c2".into(),
                state: AgentTurnState::Completed,
                parent_session_id: Some("as_parent".into()),
                delta: None,
            },
            Some(Arc::clone(&bridge)),
            &manager,
            &snapshots,
            &active_streams,
            None,
            &notify,
        );

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let done = {
                    let mgr = manager.lock().unwrap();
                    let p = mgr.get("parent-coord").unwrap();
                    p.active_turn_id.as_deref() == Some("turn-auto-resume-1")
                        && p.turn_state == Some(AgentTurnState::Completed)
                };
                if done {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("parent should auto-resume and finish once last hosted child completes");

        {
            let mgr = manager.lock().unwrap();
            let parent = mgr.get("parent-coord").unwrap();
            assert!(!parent.awaiting_children_resume);
            assert_eq!(parent.auto_resume_count, 1);
            assert!(parent.messages.iter().any(|m| m.content.contains("验收完成")));
        }

        let calls = rpc_calls.lock().unwrap();
        let start_calls: Vec<&Value> = calls
            .iter()
            .filter(|(m, _)| m == "agent.turn_start")
            .map(|(_, p)| p)
            .collect();
        assert_eq!(start_calls.len(), 1);
        assert_eq!(start_calls[0]["session_id"], "as_parent");
        assert_eq!(start_calls[0]["access"], "read_only");
        let prompt_text = start_calls[0]["text"].as_str().unwrap();
        assert!(prompt_text.contains("as_child_1"));
        assert!(prompt_text.contains("实现了状态机修复"));
        assert!(prompt_text.contains("as_child_2"));
        assert!(prompt_text.contains("child finished via turn_get"));
    }

    #[test]
    fn passive_cancel_without_active_hosted_children_and_auto_resume_cap() {
        let mut mgr = AgentManager::new();
        {
            let parent = mgr.get_or_create("p-solo");
            parent.backend_session_id = Some("as_solo".into());
            parent.active_turn_id = Some("turn-1".into());
            parent.turn_state = Some(AgentTurnState::Running);
        }
        let finished_child = mgr.ensure_hosted_subagent_conversation(
            "p-solo",
            "as_child_done",
            Some("turn-c1"),
            None,
            Some("Coder"),
            None,
            None,
        );
        mgr.set_turn_state(&finished_child, AgentTurnState::Completed);

        // 无活跃 Hosted 子会话时，被动取消仍收敛为 Cancelled
        let st = mgr.resolve_turn_cancelled_state("p-solo", "turn-1");
        assert_eq!(st, AgentTurnState::Cancelled);
        assert!(!mgr.get("p-solo").unwrap().awaiting_children_resume);

        // 达到自动唤醒上限后，再次被动中断 -> Idle，但子任务结束不再自动唤醒而是推送 Info 提示
        let running_child = mgr.ensure_hosted_subagent_conversation(
            "p-solo",
            "as_child_2",
            Some("turn-c2"),
            None,
            Some("Coder"),
            None,
            None,
        );
        mgr.conversations.get_mut("p-solo").unwrap().auto_resume_count = MAX_AUTO_RESUME_ATTEMPTS;
        let st2 = mgr.resolve_turn_cancelled_state("p-solo", "turn-2");
        assert_eq!(st2, AgentTurnState::Idle);
        mgr.set_turn_state("p-solo", st2);
        assert!(mgr.get("p-solo").unwrap().awaiting_children_resume);

        mgr.set_turn_state(&running_child, AgentTurnState::Completed);
        let (plan, changed) = mgr.claim_idle_parent_auto_resume(&running_child);
        assert!(plan.is_none(), "should not auto-resume beyond cap");
        assert!(changed);
        let parent = mgr.get("p-solo").unwrap();
        assert_eq!(parent.turn_state, Some(AgentTurnState::Idle));
        assert!(!parent.awaiting_children_resume);
        assert!(parent.messages.iter().any(|m| {
            m.role == MessageRole::System
                && m.level == Some(SystemNoticeLevel::Info)
                && m.content.contains("已达自动唤醒上限")
        }));

        // 用户手动发新消息后重置自动唤醒计数
        mgr.record_user_turn("p-solo", None, None, "继续".into());
        assert_eq!(mgr.get("p-solo").unwrap().auto_resume_count, 0);
        assert!(!mgr.get("p-solo").unwrap().awaiting_children_resume);
    }

    #[tokio::test]
    async fn explicit_user_cancel_on_idle_parent_disarms_resume_and_never_downgrades_to_idle() {
        use crate::bridge::{BoxFuture, Bridge, BridgeStream, DomainEvent, TurnControlDecision};
        use tokio::sync::{broadcast, mpsc};

        struct CancelSpyBridge {
            rpc_calls: Arc<Mutex<Vec<(String, Value)>>>,
            events: broadcast::Sender<DomainEvent>,
        }
        impl Bridge for CancelSpyBridge {
            fn name(&self) -> &'static str {
                "cancel-spy"
            }
            fn endpoint(&self) -> String {
                "mock://cancel".into()
            }
            fn mode(&self) -> crate::bridge::BridgeMode {
                crate::bridge::BridgeMode::LocalOnly
            }
            fn rpc(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
                let method = method.to_string();
                let calls = Arc::clone(&self.rpc_calls);
                Box::pin(async move {
                    calls.lock().unwrap().push((method, params));
                    Ok(json!({}))
                })
            }
            fn open_stream(
                &self,
                _method: &str,
                _params: Value,
            ) -> BoxFuture<'_, anyhow::Result<BridgeStream>> {
                Box::pin(async { anyhow::bail!("unused") })
            }
            fn send_turn_decision(
                &self,
                _channel: u32,
                _decision: TurnControlDecision,
            ) -> BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn attach_stream(&self, _channel: u32) -> mpsc::UnboundedReceiver<(bool, Vec<u8>)> {
                let (_tx, rx) = mpsc::unbounded_channel();
                rx
            }
            fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
                self.events.subscribe()
            }
            fn poll_events(&self) -> BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async { Ok(json!({})) })
            }
        }

        let rpc_calls = Arc::new(Mutex::new(Vec::new()));
        let (ev_tx, _) = broadcast::channel(8);
        let bridge: Arc<dyn Bridge> = Arc::new(CancelSpyBridge {
            rpc_calls: Arc::clone(&rpc_calls),
            events: ev_tx,
        });

        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let child_id = {
            let mut mgr = manager.lock().unwrap();
            {
                let p = mgr.get_or_create("p-idle");
                p.backend_session_id = Some("as_p_idle".into());
                p.active_turn_id = Some("turn-p-idle".into());
                p.turn_state = Some(AgentTurnState::Idle);
                p.awaiting_children_resume = true;
            }
            mgr.ensure_hosted_subagent_conversation(
                "p-idle",
                "as_c_idle",
                Some("turn-c-idle"),
                None,
                Some("Coder"),
                None,
                None,
            )
        };

        let mut reg = HostRegistry::new();
        let module = AgentModule::new(
            Arc::clone(&manager),
            projects,
            bots,
            Arc::clone(&snapshots),
            Some(Arc::clone(&bridge)),
            Arc::clone(&notify),
        );
        reg.register_module(&module);

        reg.call(
            host_methods::AGENT_CANCEL,
            json!({ "conversationId": "p-idle", "reason": "user_cancelled" }),
        )
        .await
        .unwrap();

        // 显式取消后：父会话与子会话均收敛为 Cancelled，且解除 awaiting_children_resume
        {
            let mgr = manager.lock().unwrap();
            let p = mgr.get("p-idle").unwrap();
            assert_eq!(p.turn_state, Some(AgentTurnState::Cancelled));
            assert!(!p.awaiting_children_resume);
            assert_eq!(
                mgr.get(&child_id).unwrap().turn_state,
                Some(AgentTurnState::Cancelled)
            );
            // 显式取消标记生效：即使迟到 Cancelled 事件重入，也绝不退回 Idle
            assert!(mgr.is_explicitly_cancelled("p-idle", "turn-p-idle"));
        }

        // 模拟子会话迟到的 Cancelled DomainEvent：不得重新唤醒已显式取消的父会话
        handle_hosted_domain_event(
            &DomainEvent::AgentTurnUpdated {
                conversation_id: "as_c_idle".into(),
                turn_id: "turn-c-idle".into(),
                state: AgentTurnState::Cancelled,
                parent_session_id: Some("as_p_idle".into()),
                delta: None,
            },
            Some(Arc::clone(&bridge)),
            &manager,
            &snapshots,
            &active_streams,
            None,
            &notify,
        );

        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        let calls = rpc_calls.lock().unwrap();
        assert!(
            calls.iter().any(|(m, p)| m == "agent.turn_cancel"
                && p["session_id"] == "as_c_idle"
                && p["turn_id"] == "turn-c-idle"),
            "explicit cancel must cascade agent.turn_cancel to active hosted child"
        );
        assert!(
            !calls.iter().any(|(m, _)| m == "agent.turn_start"),
            "explicitly cancelled parent must never auto-resume"
        );
    }

}
