//! 通用 Agent `Thread` / `SubagentRun` 状态机（`ewe-core` 对话内核）：
//! - 主表 `AgentManager.conversations` 只存储面向用户的一等 `Thread`（永不混入只读伪会话）；
//! - 所有一次性执行器（Hosted 与 Embedded）统一收口在所属 Thread 的 `subagent_runs` 中；
//! - `BackendSessionRoute` 按 `backend_session_id` 将 Sheepcote 通用事件精准路由至 Thread 或 SubagentRun；
//! - 持久化 Schema 版本为 `3`，检测到旧版 `conversations.json` 时自动备份为 `conversations.v<old>.bak.json` 并干净初始化。

pub mod lonewolf;
mod module;
mod streams;
#[cfg(test)]
mod tests;
mod thumbnail;

pub use lonewolf::{
    AgentExecutionMode, DEFAULT_LONEWOLF_CONCLUDED_RETENTION_DAYS,
    DEFAULT_LONEWOLF_HARD_MAX_TURNS_PER_EPOCH, DEFAULT_LONEWOLF_MAX_AUTO_HANDOFFS_PER_RUN,
    DEFAULT_LONEWOLF_MAX_CONTEXT_TOKENS, DEFAULT_LONEWOLF_MAX_RETAINED_EPOCHS,
    DEFAULT_LONEWOLF_MAX_TURNS_PER_EPOCH, DEFAULT_LONEWOLF_MIN_CONTEXT_TOKENS_FOR_TURN_HANDOFF,
    DEFAULT_LONEWOLF_STEER_GRACE_STEPS, GitGroundTruth, HandoffRecord, HandoffTaskStatus,
    HandoffTrigger, LoneWolfHandoffPhase, LoneWolfPolicy, LoneWolfState, StructuredHandoffInput,
    build_emergency_fallback_handoff, build_handoff_writing_prompt, build_resume_handoff_section,
    build_resume_handoff_section_with_history, build_steer_handoff_prompt,
    check_lonewolf_threshold, cleanup_active_handoff_pointer, cleanup_conversation_handoffs,
    cleanup_workspace_fallback_handoff, collect_git_ground_truth, compute_workspace_diff_hash,
    detect_handoff_stagnation, effective_context_tokens, estimate_epoch_tokens,
    extract_first_next_step, format_utc_timestamp, gc_stale_handoffs, handoff_dir,
    handoff_epoch_file_name, is_stagnant_handoff, message_contains_decision_card,
    normalize_handoff_markdown, normalize_handoff_markdown_with_ground_truth, now_epoch_ms,
    parse_fallback_handoff_file, prepare_workspace_fallback_handoff_path, read_handoff_file,
    redact_sensitive_content, step_similarity, validate_and_render_structured_handoff,
    validate_handoff_payload, write_handoff_files,
};
pub use module::AgentModule;
pub use streams::{
    ActiveStreamMap, SessionStreamMap, ensure_session_stream, execute_idle_parent_auto_resume,
    handle_hosted_domain_event, spawn_session_stream_consumer, spawn_subagent_stream_consumer,
    spawn_turn_stream_consumer_with_session_streams,
};

use crate::{
    bot::BotStore,
    bridge::AgentTurnState,
    commands::{AgentCommandOption, CommandCatalogStore, InvokedCommand, InvokedSkill},
    copy_store::{backup_corrupt_file, write_atomic},
    model_families::ResolvedModelProvenance,
    project::ProjectStore,
    snapshot::{LiveSnapshotStore, topics},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::{SystemTime, UNIX_EPOCH};

pub const THREAD_TYPE_CHAT: &str = "chat";
pub const THREAD_TYPE_PROJECT: &str = "project";
pub const CONVERSATIONS_SCHEMA_VERSION: u32 = 3;
pub const MAX_RETAINED_SUBAGENT_TRANSCRIPTS: usize = 20;
/// 受控编排最大嵌套深度：0 = 用户根 Thread / Promoted Thread，1 = 自动派生子级，2 = 叶子（零注入编排工具）。
pub const MAX_ORCHESTRATION_DEPTH: u8 = 2;
/// 父 Thread 被动中断转入 `Idle` 等待子任务时，允许自动唤醒的最大次数（防死循环）。
pub const MAX_AUTO_RESUME_ATTEMPTS: u8 = 1;

static TURN_SEQ: AtomicU64 = AtomicU64::new(1);
static SESSION_SEQ: AtomicU64 = AtomicU64::new(2);
static RUN_SEQ: AtomicU64 = AtomicU64::new(1);
static UPDATE_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_update_seq() -> u64 {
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

pub(crate) fn next_session_id() -> String {
    format!("session-{}", SESSION_SEQ.fetch_add(1, Ordering::Relaxed))
}

pub(crate) fn next_run_id() -> String {
    format!("run-{}", RUN_SEQ.fetch_add(1, Ordering::Relaxed))
}

pub(crate) fn next_turn_id() -> String {
    format!("turn-{}", TURN_SEQ.fetch_add(1, Ordering::Relaxed))
}

/// 会话所属作用域（三值正交：`chat`、`code`、`ewe`，显式持久化，零历史启发式推导）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionScope {
    #[default]
    Chat,
    Code,
    Ewe,
}

impl SessionScope {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().trim_start_matches('@').to_ascii_lowercase().as_str() {
            "chat" => Some(SessionScope::Chat),
            "code" => Some(SessionScope::Code),
            "ewe" => Some(SessionScope::Ewe),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            SessionScope::Chat => "chat",
            SessionScope::Code => "code",
            SessionScope::Ewe => "ewe",
        }
    }
}

/// 按作用域分槽的活跃会话状态机，确保 Chat / Code / Ewe 三域并行交互互不抢占焦点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveConversationsByScope {
    pub chat: String,
    pub code: String,
    pub ewe: String,
}

impl Default for ActiveConversationsByScope {
    fn default() -> Self {
        Self {
            chat: "session-1".to_string(),
            code: "session-code-1".to_string(),
            ewe: "session-ewe-1".to_string(),
        }
    }
}

impl ActiveConversationsByScope {
    pub fn get(&self, scope: SessionScope) -> &str {
        match scope {
            SessionScope::Chat => &self.chat,
            SessionScope::Code => &self.code,
            SessionScope::Ewe => &self.ewe,
        }
    }

    pub fn set(&mut self, scope: SessionScope, id: String) {
        match scope {
            SessionScope::Chat => self.chat = id,
            SessionScope::Code => self.code = id,
            SessionScope::Ewe => self.ewe = id,
        }
    }
}

pub(crate) fn is_ewe_bot_tag(tag: Option<&str>) -> bool {
    tag.map(str::trim)
        .map(|t| t.trim_start_matches('@'))
        .is_some_and(|t| {
            t.eq_ignore_ascii_case("ewe")
                || t.eq_ignore_ascii_case("coordinator")
                || t.eq_ignore_ascii_case("lonewolf")
        })
}

pub(crate) fn is_strict_ewe_bot_tag(tag: Option<&str>) -> bool {
    tag.map(str::trim)
        .map(|t| t.trim_start_matches('@'))
        .is_some_and(|t| t.eq_ignore_ascii_case("ewe"))
}

pub(crate) fn derive_title(text: &str) -> String {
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

/// 一等 Thread 的显式血缘。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ThreadOrigin {
    #[default]
    User,
    Spawned {
        parent_thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_call_id: Option<String>,
    },
    Promoted {
        parent_thread_id: String,
        subagent_run_id: String,
    },
    HandedOff {
        source_thread_id: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        source_message_ids: Vec<String>,
    },
}

/// `ToolStep` 强类型跳转指针。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepLink {
    Thread { thread_id: String },
    Subagent { run_id: String },
}

/// 一次性执行器（SubagentRun）的底层载体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubagentCarrier {
    Hosted {
        backend_session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_turn_id: Option<String>,
        #[serde(default)]
        projected_seq: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_channel: Option<u32>,
        #[serde(default)]
        history_incomplete: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        access: Option<String>,
        #[serde(default)]
        background: bool,
    },
    Embedded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_session_id: Option<String>,
        #[serde(default)]
        can_cancel: bool,
        #[serde(default)]
        background: bool,
    },
}

/// Subagent 单次运行的 Token 与 Diff 用量统计（绝不叠加进父 Thread 上下文进度条）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub diff_added: u64,
    #[serde(default)]
    pub diff_removed: u64,
}

/// 隶属于父 Thread 的一次性执行器记录（Hosted 与 Embedded 统一收口）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentRun {
    pub id: String,
    pub parent_turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub carrier: SubagentCarrier,
    pub state: AgentTurnState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provenance: Option<ResolvedModelProvenance>,
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub usage: SubagentUsage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_permissions: Vec<PendingPermission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted_thread_id: Option<String>,
    /// 完整过程流（全局 `v1.agent.changed` 广播时剥离，仅 `Subagents` 面板按需拉取/订阅）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transcript: Vec<ChatMessage>,
}

impl SubagentRun {
    pub fn is_active(&self) -> bool {
        matches!(
            self.state,
            AgentTurnState::Running | AgentTurnState::WaitingPermission
        )
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self.state,
            AgentTurnState::Completed
                | AgentTurnState::Cancelled
                | AgentTurnState::Interrupted
                | AgentTurnState::Failed
                | AgentTurnState::Unknown
        )
    }

    pub fn is_hosted(&self) -> bool {
        matches!(self.carrier, SubagentCarrier::Hosted { .. })
    }

    pub fn is_background(&self) -> bool {
        match &self.carrier {
            SubagentCarrier::Hosted { background, .. }
            | SubagentCarrier::Embedded { background, .. } => *background,
        }
    }

    pub fn backend_session_id(&self) -> Option<&str> {
        match &self.carrier {
            SubagentCarrier::Hosted {
                backend_session_id, ..
            } => Some(backend_session_id.as_str()),
            SubagentCarrier::Embedded { .. } => None,
        }
    }

    /// 供 `v1.agent.changed` 广播使用的轻量摘要视图（剥离 `transcript`）。
    pub fn to_summary(&self) -> SubagentRunSummary {
        SubagentRunSummary {
            id: self.id.clone(),
            parent_turn_id: self.parent_turn_id.clone(),
            parent_tool_call_id: self.parent_tool_call_id.clone(),
            title: self.title.clone(),
            role_label: self.role_label.clone(),
            cwd: self.cwd.clone(),
            carrier: self.carrier.clone(),
            state: self.state,
            model_provenance: self.model_provenance.clone(),
            started_at: self.started_at,
            finished_at: self.finished_at,
            error_message: self.error_message.clone(),
            summary: self.summary.clone(),
            usage: self.usage.clone(),
            pending_permissions: self.pending_permissions.clone(),
            promoted_thread_id: self.promoted_thread_id.clone(),
            transcript_count: self.transcript.len(),
        }
    }

    pub fn latest_assistant_excerpt(&self, max_chars: usize) -> Option<String> {
        if let Some(ref sum) = self.summary
            && !sum.trim().is_empty()
        {
            return Some(truncate_resume_excerpt(sum, max_chars));
        }
        self.transcript
            .iter()
            .rev()
            .find(|m| m.role == MessageRole::Assistant && !m.content.trim().is_empty())
            .map(|m| truncate_resume_excerpt(&m.content, max_chars))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentRunSummary {
    pub id: String,
    pub parent_turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub carrier: SubagentCarrier,
    pub state: AgentTurnState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provenance: Option<ResolvedModelProvenance>,
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub usage: SubagentUsage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_permissions: Vec<PendingPermission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted_thread_id: Option<String>,
    #[serde(default)]
    pub transcript_count: usize,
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
    pub(crate) fn from_str_lossy(raw: Option<&str>) -> Self {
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default = "default_step_kind")]
    pub kind: String,
    pub label: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub meta: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub detail: String,
    #[serde(default = "default_step_status")]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub substeps: Vec<ToolSubstep>,
    /// 强类型跳转指针（区分跳转到独立 Thread 还是右侧 SubagentRun 面板）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<StepLink>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMessageMeta {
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

fn default_thread_type() -> String {
    THREAD_TYPE_CHAT.to_string()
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MessageAttachment {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub size: u64,
}

impl MessageAttachment {
    fn estimate_chars(&self) -> u64 {
        (self.path.len() as u64 + self.size / 1024).max(16)
    }
}

#[derive(Debug)]
pub(crate) struct IncomingAttachment {
    pub name: String,
    pub mime: String,
    pub data: Vec<u8>,
    pub size: u64,
}

/// 单文件附件字节上限（10 MiB，与前端 `MAX_ATTACHMENT_BYTES` 对齐）。
pub const MAX_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;
/// 单条消息全部附件原始字节总上限（20 MiB，与前端 `MAX_TOTAL_ATTACHMENT_BYTES` 及 WebSocket 帧上限对齐）。
pub const MAX_TOTAL_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;
/// 单条消息最多附带的附件个数。
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 10;

pub(crate) fn sanitize_attachment_name(raw: &str) -> String {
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

pub(crate) fn mime_ext(mime: &str) -> String {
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

/// 在解码 Base64 之前估算精确解码后字节数，提前拦截超限附件避免无谓大内存分配。
pub(crate) fn encoded_base64_exceeds_limit(raw: &str, max_bytes: u64) -> bool {
    let payload = raw.trim();
    let b64 = if let Some(rest) = payload.strip_prefix("data:") {
        match rest.find("base64,") {
            Some(idx) => rest[idx + "base64,".len()..].trim(),
            None => return false,
        }
    } else {
        payload
    };
    let max_effective_chars = (max_bytes / 3)
        .saturating_mul(4)
        .saturating_add(match max_bytes % 3 {
            1 => 2,
            2 => 3,
            _ => 0,
        });
    let raw_len = b64.len() as u64;
    if raw_len <= max_effective_chars {
        return false;
    }
    let max_b64_chars = max_bytes.div_ceil(3).saturating_mul(4);
    if raw_len > max_b64_chars.saturating_mul(2).saturating_add(1024) {
        return true;
    }
    let effective_chars = b64
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .count() as u64;
    effective_chars > max_effective_chars
}

pub(crate) fn decode_attachment_data(raw: &str) -> Option<Vec<u8>> {
    let payload = raw.trim();
    let b64 = if let Some(rest) = payload.strip_prefix("data:") {
        let idx = rest.find("base64,")?;
        rest[idx + "base64,".len()..].trim()
    } else {
        payload
    };
    base64_decode(b64)
}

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

pub fn validate_conversation_id(conversation_id: &str) -> Result<()> {
    crate::validate_safe_id("conversationId", conversation_id)
}

pub(crate) fn describe_attachments(_atts: &[IncomingAttachment]) -> &'static str {
    "（随消息附带了文件附件，见下方附件列表）"
}

pub(crate) fn write_attachments(
    root: &Path,
    conversation_id: &str,
    incoming: &[IncomingAttachment],
) -> Result<Vec<MessageAttachment>> {
    validate_conversation_id(conversation_id)?;
    if incoming.len() > MAX_ATTACHMENTS_PER_MESSAGE {
        bail!(
            "单条消息最多附带 {MAX_ATTACHMENTS_PER_MESSAGE} 个附件（收到 {} 个）",
            incoming.len()
        );
    }
    if incoming.is_empty() {
        return Ok(Vec::new());
    }
    let mut total_bytes: u64 = 0;
    for att in incoming {
        let len = att.data.len() as u64;
        if len > MAX_ATTACHMENT_BYTES {
            bail!(
                "附件 {} 超过单文件上限（{} MB）",
                att.name,
                MAX_ATTACHMENT_BYTES / (1024 * 1024)
            );
        }
        total_bytes = total_bytes.saturating_add(len);
        if total_bytes > MAX_TOTAL_ATTACHMENT_BYTES {
            bail!(
                "单条消息附件总大小超过上限（{} MB）",
                MAX_TOTAL_ATTACHMENT_BYTES / (1024 * 1024)
            );
        }
    }
    let dir = root.join(conversation_id);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("创建附件目录失败: {}", dir.display()))?;
    let mut out = Vec::with_capacity(incoming.len());
    for (idx, att) in incoming.iter().enumerate() {
        let safe_name = sanitize_attachment_name(&att.name);
        let file_name = format!("{stamp}-{idx}-{safe_name}");
        let path = dir.join(&file_name);
        std::fs::write(&path, &att.data)
            .with_context(|| format!("写入附件失败: {}", path.display()))?;
        out.push(MessageAttachment {
            path: path.to_string_lossy().into_owned(),
            mime_type: Some(att.mime.clone()),
            name: Some(safe_name),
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<MessageAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invoked_skills: Vec<InvokedSkill>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invoked_command: Option<InvokedCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provenance: Option<ResolvedModelProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_message: Option<SessionMessageMeta>,
    /// 独狼模式 Handoff 换底分割线元数据（仅交接分割系统消息携带）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_record: Option<HandoffRecord>,
}

impl ChatMessage {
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_run_id: Option<String>,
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

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

#[derive(Debug, Clone)]
pub struct IdleSubagentSummary {
    pub run_id: String,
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
    pub subagents: Vec<IdleSubagentSummary>,
}

/// 一等 Thread（面向用户的完整可交互会话）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    #[serde(default)]
    pub scope: SessionScope,
    #[serde(default = "default_thread_type")]
    pub thread_type: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capability_tags: Vec<String>,
    #[serde(default)]
    pub origin: ThreadOrigin,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub active_bot_tag: Option<String>,
    /// 会话执行模式（`standard` 或与 `@coordinator` 平级的 `lonewolf`）
    #[serde(default, skip_serializing_if = "AgentExecutionMode::is_standard")]
    pub execution_mode: AgentExecutionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lone_wolf_policy: Option<LoneWolfPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lone_wolf_state: Option<LoneWolfState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model_provenance: Option<ResolvedModelProvenance>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub available_models: Vec<AgentModelOption>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub available_efforts: Vec<AgentEffortOption>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_commands: Vec<AgentCommandOption>,
    #[serde(default = "default_permission_mode")]
    pub permission_mode: String,
    #[serde(default)]
    pub branch: Option<String>,
    /// 本 Thread 自身上下文窗口占用（绝不叠加 Subagent 上下文）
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
    #[serde(default)]
    pub diff_added: u64,
    #[serde(default)]
    pub diff_removed: u64,
    #[serde(default)]
    pub concluded: bool,
    #[serde(default)]
    pub turn_state: Option<AgentTurnState>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub awaiting_subagents_resume: bool,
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
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub orchestration_depth: u8,
    #[serde(default, skip_serializing_if = "is_false")]
    pub preserve_existing_mcp_on_reuse: bool,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub pending_permissions: Vec<PendingPermission>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagent_runs: Vec<SubagentRun>,
    /// 增量估算最后一条流式消息字符数，避免每个 `text_delta` 重扫全量历史。
    #[serde(skip)]
    last_delta_msg_chars: Option<(usize, u64)>,
}

/// 供 `v1.agent.changed` 全局广播使用的零拷贝借用投影：直接序列化 `SubagentRunSummary`，
/// 避免先全量序列化所有子代理 `transcript` 再丢弃。
#[derive(Serialize)]
struct ConversationBroadcast<'a> {
    id: &'a str,
    scope: SessionScope,
    thread_type: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    capability_tags: &'a Vec<String>,
    origin: &'a ThreadOrigin,
    title: &'a str,
    updated_at: u64,
    project_id: &'a Option<String>,
    active_bot_tag: &'a Option<String>,
    #[serde(skip_serializing_if = "AgentExecutionMode::is_standard")]
    execution_mode: AgentExecutionMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    lone_wolf_policy: &'a Option<LoneWolfPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lone_wolf_state: &'a Option<LoneWolfState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_family: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pinned_model: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort_override: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_model_provenance: &'a Option<ResolvedModelProvenance>,
    model: &'a Option<String>,
    available_models: &'a [AgentModelOption],
    effort: &'a Option<String>,
    available_efforts: &'a [AgentEffortOption],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    available_commands: &'a Vec<AgentCommandOption>,
    permission_mode: &'a str,
    branch: &'a Option<String>,
    context_tokens: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_window: Option<u64>,
    diff_added: u64,
    diff_removed: u64,
    concluded: bool,
    turn_state: Option<AgentTurnState>,
    #[serde(skip_serializing_if = "is_false")]
    awaiting_subagents_resume: bool,
    #[serde(skip_serializing_if = "is_zero_u8")]
    auto_resume_count: u8,
    active_turn_id: &'a Option<String>,
    projected_seq: u64,
    session_projected_seq: u64,
    history_incomplete: bool,
    active_channel: Option<u32>,
    backend_session_id: &'a Option<String>,
    machine_id: &'a Option<String>,
    profile_id: &'a Option<String>,
    cwd: &'a Option<String>,
    #[serde(skip_serializing_if = "is_zero_u8")]
    orchestration_depth: u8,
    #[serde(skip_serializing_if = "is_false")]
    preserve_existing_mcp_on_reuse: bool,
    messages: &'a [ChatMessage],
    pending_permissions: &'a [PendingPermission],
    subagent_runs: Vec<SubagentRunSummary>,
}

impl Conversation {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            scope: SessionScope::Chat,
            thread_type: THREAD_TYPE_CHAT.to_string(),
            capability_tags: Vec::new(),
            origin: ThreadOrigin::User,
            title: String::new(),
            updated_at: 0,
            project_id: None,
            active_bot_tag: None,
            execution_mode: AgentExecutionMode::Standard,
            lone_wolf_policy: None,
            lone_wolf_state: None,
            model_family: None,
            pinned_model: None,
            effort_override: None,
            last_model_provenance: None,
            model: None,
            available_models: Vec::new(),
            effort: None,
            available_efforts: Vec::new(),
            available_commands: Vec::new(),
            permission_mode: default_permission_mode(),
            branch: Some("main".to_string()),
            context_tokens: 0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            context_window: None,
            diff_added: 0,
            diff_removed: 0,
            concluded: false,
            turn_state: None,
            awaiting_subagents_resume: false,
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
            orchestration_depth: 0,
            preserve_existing_mcp_on_reuse: false,
            messages: Vec::new(),
            pending_permissions: Vec::new(),
            subagent_runs: Vec::new(),
            last_delta_msg_chars: None,
        }
    }

    /// 供 `v1.agent.changed` 全局广播使用的轻量 JSON 投影（直接序列化 `SubagentRunSummary`，不序列化 `transcript`）。
    pub fn to_broadcast_json(&self) -> Value {
        let summaries: Vec<SubagentRunSummary> =
            self.subagent_runs.iter().map(SubagentRun::to_summary).collect();
        let view = ConversationBroadcast {
            id: &self.id,
            scope: self.scope,
            thread_type: &self.thread_type,
            capability_tags: &self.capability_tags,
            origin: &self.origin,
            title: &self.title,
            updated_at: self.updated_at,
            project_id: &self.project_id,
            active_bot_tag: &self.active_bot_tag,
            execution_mode: self.execution_mode,
            lone_wolf_policy: &self.lone_wolf_policy,
            lone_wolf_state: &self.lone_wolf_state,
            model_family: &self.model_family,
            pinned_model: &self.pinned_model,
            effort_override: &self.effort_override,
            last_model_provenance: &self.last_model_provenance,
            model: &self.model,
            available_models: &self.available_models,
            effort: &self.effort,
            available_efforts: &self.available_efforts,
            available_commands: &self.available_commands,
            permission_mode: &self.permission_mode,
            branch: &self.branch,
            context_tokens: self.context_tokens,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            context_window: self.context_window,
            diff_added: self.diff_added,
            diff_removed: self.diff_removed,
            concluded: self.concluded,
            turn_state: self.turn_state,
            awaiting_subagents_resume: self.awaiting_subagents_resume,
            auto_resume_count: self.auto_resume_count,
            active_turn_id: &self.active_turn_id,
            projected_seq: self.projected_seq,
            session_projected_seq: self.session_projected_seq,
            history_incomplete: self.history_incomplete,
            active_channel: self.active_channel,
            backend_session_id: &self.backend_session_id,
            machine_id: &self.machine_id,
            profile_id: &self.profile_id,
            cwd: &self.cwd,
            orchestration_depth: self.orchestration_depth,
            preserve_existing_mcp_on_reuse: self.preserve_existing_mcp_on_reuse,
            messages: &self.messages,
            pending_permissions: &self.pending_permissions,
            subagent_runs: summaries,
        };
        serde_json::to_value(&view).unwrap_or(Value::Null)
    }

    /// 判断当前会话是否为常驻 `@ewe` 主会话（用户源且 `thread_type == "ewe"` 或 `active_bot_tag == "ewe"`）。
    /// `@ewe` 主会话角色受宿主强保护，严禁被覆盖为 `@lonewolf`、`@coordinator` 或其他 Bot。
    pub fn is_main_ewe_session(&self) -> bool {
        matches!(self.origin, ThreadOrigin::User)
            && (self.thread_type.eq_ignore_ascii_case("ewe")
                || is_strict_ewe_bot_tag(self.active_bot_tag.as_deref()))
    }

    pub fn effective_lone_wolf_policy(&self) -> LoneWolfPolicy {
        self.lone_wolf_policy
            .clone()
            .unwrap_or_default()
            .sanitized()
    }

    pub fn ensure_lone_wolf_mode(&mut self, policy: Option<LoneWolfPolicy>) {
        if self.is_main_ewe_session() {
            return;
        }
        self.execution_mode = AgentExecutionMode::LoneWolf;
        if let Some(p) = policy {
            self.lone_wolf_policy = Some(p.sanitized());
        }
        if self.lone_wolf_state.is_none() {
            self.lone_wolf_state = Some(LoneWolfState {
                epoch_start_message_idx: self.messages.len(),
                ..LoneWolfState::default()
            });
        }
    }
}

/// 持久化快照包裹（v2，检测到 v1/不兼容格式自动备份为 `conversations.v1.bak.json` 并干净初始化）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ConversationsFileV2 {
    schema_version: u32,
    conversations: Vec<Conversation>,
}

/// 仅驻留内存的已授权 DevTools 会话提示上下文（不落盘、不含凭据或令牌）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevSessionPromptContext {
    pub instance_id: String,
    pub view_id: String,
    pub block_id: String,
    pub scope: String,
    pub sdk_path: PathBuf,
    pub skill_path: PathBuf,
    pub handle_path: Option<PathBuf>,
}

impl DevSessionPromptContext {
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

/// 本地纯内存路由索引：仅凭 Sheepcote `backend_session_id` 精准分流，零依赖 Sheepcote 侧任何 ewe 字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendSessionRoute {
    Thread {
        conversation_id: String,
    },
    Subagent {
        conversation_id: String,
        run_id: String,
    },
}

/// 一键 Promote 的原子返回结果。
#[derive(Debug, Clone)]
pub struct PromoteSubagentOutcome {
    pub promoted_thread: Conversation,
    pub backend_session_id: String,
    pub active_turn_id: Option<String>,
    pub was_active: bool,
    pub idle_parent_resume_plan: Option<IdleParentResumePlan>,
}

/// 删除 Thread 的返回结果（含需要通知 Sheepcote 取消/关闭的自有 Hosted Subagent 列表，绝不包含独立子 Thread）。
#[derive(Debug, Clone, Default)]
pub struct DeleteSessionOutcome {
    pub deleted: bool,
    pub running_turn: Option<(Option<String>, Option<String>)>,
    pub hosted_subagents: Vec<(String, String, Option<String>)>,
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
    map.insert("lonewolf".to_string(), (vec!["subagent".to_string()], false));
    map
}

struct PersistJob {
    seq: u64,
    path: PathBuf,
    items: Vec<Conversation>,
    done: Option<tokio::sync::oneshot::Sender<()>>,
}

/// 单一串行 `conversations.json` 写入队列：
/// - 每次快照携带严格递增的 `seq`，通过单一串行 IO 锁与后台单写线程保证旧快照绝不覆盖新快照；
/// - 并发高频异步 checkpoint 自动合并到最新 `seq`，同步 `save_to_disk` 与异步流落盘共享同一串行顺序。
#[derive(Debug)]
struct ConversationPersistQueue {
    io_lock: Arc<Mutex<u64>>,
    worker_tx: Mutex<Option<std::sync::mpsc::Sender<PersistJob>>>,
}

impl Default for ConversationPersistQueue {
    fn default() -> Self {
        Self {
            io_lock: Arc::new(Mutex::new(0)),
            worker_tx: Mutex::new(None),
        }
    }
}

impl ConversationPersistQueue {
    fn write_sync(&self, seq: u64, path: &Path, items: &[Conversation]) {
        write_snapshot_serialized(&self.io_lock, seq, path, items);
    }

    fn ensure_worker(&self) -> std::sync::mpsc::Sender<PersistJob> {
        let mut guard = self.worker_tx.lock().unwrap();
        if let Some(ref tx) = *guard {
            return tx.clone();
        }
        let (tx, rx) = std::sync::mpsc::channel::<PersistJob>();
        let io_lock = Arc::clone(&self.io_lock);
        let spawn_res = std::thread::Builder::new()
            .name("ewe-conv-persist".to_string())
            .spawn(move || {
                while let Ok(first) = rx.recv() {
                    let mut latest = first;
                    let mut waiters = Vec::new();
                    if let Some(done) = latest.done.take() {
                        waiters.push(done);
                    }
                    while let Ok(mut next) = rx.try_recv() {
                        if let Some(done) = next.done.take() {
                            waiters.push(done);
                        }
                        if next.seq >= latest.seq {
                            latest = next;
                        }
                    }
                    write_snapshot_serialized(&io_lock, latest.seq, &latest.path, &latest.items);
                    for waiter in waiters {
                        let _ = waiter.send(());
                    }
                }
            });
        if spawn_res.is_ok() {
            *guard = Some(tx.clone());
        }
        tx
    }

    fn enqueue_async(
        &self,
        seq: u64,
        path: PathBuf,
        items: Vec<Conversation>,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let tx = self.ensure_worker();
        if let Err(err) = tx.send(PersistJob {
            seq,
            path,
            items,
            done: Some(done_tx),
        }) {
            let job = err.0;
            write_snapshot_serialized(&self.io_lock, job.seq, &job.path, &job.items);
            if let Some(done) = job.done {
                let _ = done.send(());
            }
        }
        done_rx
    }
}

/// 绑定单调序号与串行落盘队列的会话磁盘快照。
pub struct ConversationDiskSnapshot {
    seq: u64,
    path: PathBuf,
    items: Vec<Conversation>,
    queue: Arc<ConversationPersistQueue>,
}

impl ConversationDiskSnapshot {
    pub fn persist_sync(self) {
        self.queue.write_sync(self.seq, &self.path, &self.items);
    }

    pub fn persist_async(self) -> tokio::sync::oneshot::Receiver<()> {
        self.queue.enqueue_async(self.seq, self.path, self.items)
    }
}

#[derive(Debug)]
pub struct AgentManager {
    pub(crate) conversations: BTreeMap<String, Conversation>,
    active_conversation_id: String,
    active_by_scope: ActiveConversationsByScope,
    persist_path: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    persist_seq: AtomicU64,
    persist_queue: Arc<ConversationPersistQueue>,
    backend_routes: HashMap<String, BackendSessionRoute>,
    dev_sessions: HashMap<String, DevSessionPromptContext>,
    session_l1_skills_catalog: HashMap<String, String>,
    session_access: HashMap<String, String>,
    session_mcp_handle: HashMap<String, Option<PathBuf>>,
    session_orchestrator_mcp: HashMap<String, Option<PathBuf>>,
    model_catalog: Option<Arc<Mutex<crate::model_families::ModelCatalogStore>>>,
    command_catalog: Option<Arc<Mutex<CommandCatalogStore>>>,
    disallowed_tools: HashMap<String, Vec<String>>,
    bot_policies: HashMap<String, (Vec<String>, bool)>,
    bot_prompts: HashMap<String, String>,
    explicitly_cancelled_turns: HashSet<(String, String)>,
    internal_handoff_cancelled_turns: HashSet<(String, String)>,
}

impl Default for AgentManager {
    fn default() -> Self {
        let active_by_scope = ActiveConversationsByScope::default();
        Self {
            conversations: BTreeMap::new(),
            active_conversation_id: active_by_scope.chat.clone(),
            active_by_scope,
            persist_path: None,
            state_dir: None,
            persist_seq: AtomicU64::new(0),
            persist_queue: Arc::new(ConversationPersistQueue::default()),
            backend_routes: HashMap::new(),
            dev_sessions: HashMap::new(),
            session_l1_skills_catalog: HashMap::new(),
            session_access: HashMap::new(),
            session_mcp_handle: HashMap::new(),
            session_orchestrator_mcp: HashMap::new(),
            model_catalog: None,
            command_catalog: None,
            disallowed_tools: HashMap::new(),
            bot_policies: default_bot_policies(),
            bot_prompts: HashMap::new(),
            explicitly_cancelled_turns: HashSet::new(),
            internal_handoff_cancelled_turns: HashSet::new(),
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

    pub fn set_command_catalog(&mut self, catalog: Arc<Mutex<CommandCatalogStore>>) {
        self.command_catalog = Some(catalog);
    }

    pub fn set_state_dir(&mut self, state_dir: PathBuf) {
        self.state_dir = Some(state_dir);
    }

    pub fn state_dir(&self) -> Option<&Path> {
        self.state_dir.as_deref()
    }

    pub fn mark_internal_handoff_cancel(&mut self, conversation_id: &str, turn_id: &str) {
        self.internal_handoff_cancelled_turns
            .insert((conversation_id.to_string(), turn_id.to_string()));
    }

    pub fn take_internal_handoff_cancel(&mut self, conversation_id: &str, turn_id: &str) -> bool {
        self.internal_handoff_cancelled_turns
            .remove(&(conversation_id.to_string(), turn_id.to_string()))
    }

    /// 启动期 GC：清理孤儿 handoff 目录与超过保留天数（30 天）的已结案归档目录。
    pub fn gc_stale_handoffs_on_startup(&self) -> usize {
        let Some(ref state_dir) = self.state_dir else {
            return 0;
        };
        let active_ids: HashSet<String> = self.conversations.keys().cloned().collect();
        let concluded_ts: HashMap<String, u64> = self
            .conversations
            .iter()
            .filter(|(_, c)| c.concluded)
            .map(|(id, c)| (id.clone(), c.updated_at))
            .collect();
        gc_stale_handoffs(
            state_dir,
            &active_ids,
            &concluded_ts,
            DEFAULT_LONEWOLF_CONCLUDED_RETENTION_DAYS,
        )
    }

    /// 启动崩溃恢复：按持久化的 `LoneWolfHandoffPhase` 确定性修复中间态并重建 `seen_tool_call_ids`。
    pub fn recover_lonewolf_states_on_startup(&mut self) {
        let state_dir = self.state_dir.clone();
        let mut dirty = false;
        for (conv_id, conv) in &mut self.conversations {
            if !conv.execution_mode.is_lonewolf() {
                continue;
            }
            let Some(ref mut lw) = conv.lone_wolf_state else {
                conv.lone_wolf_state = Some(LoneWolfState {
                    epoch_start_message_idx: conv.messages.len(),
                    ..LoneWolfState::default()
                });
                dirty = true;
                continue;
            };
            lw.rebuild_seen_tool_ids(&conv.messages);
            match lw.phase {
                LoneWolfHandoffPhase::Working | LoneWolfHandoffPhase::PausedForUser => {}
                LoneWolfHandoffPhase::HandoffRequested | LoneWolfHandoffPhase::HandoffWriting => {
                    let has_archive = state_dir.as_deref().is_some_and(|sd| {
                        handoff_dir(sd, conv_id)
                            .ok()
                            .is_some_and(|d| d.join(handoff_epoch_file_name(lw.epoch)).is_file())
                    });
                    if has_archive {
                        lw.phase = LoneWolfHandoffPhase::PausedForUser;
                        lw.pending_handoff_epoch = Some(lw.epoch);
                        lw.pause_reason = Some(
                            "进程重启前已完成本周期交接单落盘，点击继续即可开启干净新周期。"
                                .to_string(),
                        );
                    } else {
                        lw.phase = LoneWolfHandoffPhase::Working;
                        lw.steps_since_handoff_req = 0;
                    }
                    dirty = true;
                }
                LoneWolfHandoffPhase::Rotating => {
                    conv.backend_session_id = None;
                    lw.phase = LoneWolfHandoffPhase::PausedForUser;
                    if lw.pending_handoff_epoch.is_none() && lw.epoch > 1 {
                        lw.pending_handoff_epoch = Some(lw.epoch.saturating_sub(1));
                    }
                    lw.pause_reason = Some(
                        "进程在上下文换底期间重启，已保留交接单；发送消息或点击继续将开启全新会话并加载 handoff.md。"
                            .to_string(),
                    );
                    dirty = true;
                }
                LoneWolfHandoffPhase::Resuming => {
                    lw.phase = LoneWolfHandoffPhase::PausedForUser;
                    if lw.pending_handoff_epoch.is_none() && lw.epoch > 1 {
                        lw.pending_handoff_epoch = Some(lw.epoch.saturating_sub(1));
                    }
                    lw.pause_reason = Some(
                        "进程在新周期启动前重启，交接单尚未消费；发送消息或点击继续即可无缝恢复。"
                            .to_string(),
                    );
                    dirty = true;
                }
            }
        }
        if dirty {
            self.rebuild_backend_routes();
            self.save_to_disk();
        }
    }

    /// 绑定离线本地历史持久化文件（`data_dir/conversations.json`，Schema v2）。
    /// 检测到旧版 v1 数组或版本不匹配时自动备份为 `conversations.v1.bak.json` 并干净初始化。
    /// 保留非终态 SubagentRun 状态，推迟至连接 Sheepcote 后统一对账续流。
    pub fn load_or_new(persist_path: impl AsRef<Path>) -> Self {
        let path = persist_path.as_ref().to_path_buf();
        let mut mgr = Self {
            persist_path: Some(path.clone()),
            ..Self::default()
        };
        match std::fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<ConversationsFileV2>(&raw) {
                Ok(mut file) if file.schema_version == CONVERSATIONS_SCHEMA_VERSION => {
                    let mut max_seq = 1u64;
                    let mut max_run = 0u64;
                    for conv in &mut file.conversations {
                        conv.active_channel = None;
                        conv.session_channel = None;
                        if let Some(n) = conv
                            .id
                            .strip_prefix("session-")
                            .and_then(|s| s.parse::<u64>().ok())
                        {
                            max_seq = max_seq.max(n);
                        }
                        for run in &mut conv.subagent_runs {
                            if let SubagentCarrier::Hosted {
                                ref mut active_channel,
                                ..
                            } = run.carrier
                            {
                                *active_channel = None;
                            }
                            if let Some(n) = run
                                .id
                                .strip_prefix("run-")
                                .and_then(|s| s.parse::<u64>().ok())
                            {
                                max_run = max_run.max(n);
                            }
                        }
                    }
                    SESSION_SEQ.fetch_max(max_seq.saturating_add(1), Ordering::Relaxed);
                    RUN_SEQ.fetch_max(max_run.saturating_add(1), Ordering::Relaxed);
                    for conv in file.conversations {
                        mgr.conversations.insert(conv.id.clone(), conv);
                    }
                    mgr.rebuild_backend_routes();
                    let sorted = mgr.sessions();
                    if let Some(c) = sorted.iter().find(|c| c.scope == SessionScope::Chat) {
                        mgr.active_by_scope.chat = c.id.clone();
                    }
                    if let Some(c) = sorted.iter().find(|c| c.scope == SessionScope::Code) {
                        mgr.active_by_scope.code = c.id.clone();
                    }
                    if let Some(c) = sorted.iter().find(|c| c.scope == SessionScope::Ewe) {
                        mgr.active_by_scope.ewe = c.id.clone();
                    }
                    if let Some(latest) = sorted.iter().find(|c| c.scope != SessionScope::Ewe) {
                        mgr.active_conversation_id = latest.id.clone();
                    } else if let Some(latest) = sorted.first() {
                        mgr.active_conversation_id = latest.id.clone();
                    }
                }
                Ok(old_ver) => {
                    let backup = backup_legacy_conversations(&path, Some(old_ver.schema_version));
                    log::warn!(
                        "[agent] 检测到旧版 schema_version={}（当前={}），已备份至 {:?} 并干净初始化",
                        old_ver.schema_version,
                        CONVERSATIONS_SCHEMA_VERSION,
                        backup
                    );
                    if backup.is_some() {
                        mgr.save_to_disk();
                    } else {
                        mgr.persist_path = None;
                    }
                }
                Err(err) => {
                    let backup = if raw.trim_start().starts_with('[') {
                        backup_legacy_conversations(&path, Some(1))
                    } else {
                        let parsed_ver = serde_json::from_str::<Value>(&raw)
                            .ok()
                            .and_then(|v| v.get("schema_version").and_then(Value::as_u64))
                            .and_then(|n| u32::try_from(n).ok());
                        if let Some(ver) = parsed_ver {
                            backup_legacy_conversations(&path, Some(ver))
                        } else {
                            backup_corrupt_file(&path)
                        }
                    };
                    log::warn!(
                        "[agent] 历史会话文件 {} 与 v{} Schema 不兼容 ({err})，已备份至 {:?} 并干净初始化",
                        path.display(),
                        CONVERSATIONS_SCHEMA_VERSION,
                        backup
                    );
                    if backup.is_some() {
                        mgr.save_to_disk();
                    } else {
                        mgr.persist_path = None;
                    }
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                let backup = backup_corrupt_file(&path);
                log::error!(
                    "[agent] 历史会话文件 {} 包含损坏字节 ({err})，已备份至 {:?}",
                    path.display(),
                    backup
                );
                if backup.is_some() {
                    mgr.save_to_disk();
                } else {
                    mgr.persist_path = None;
                }
            }
            Err(err) => {
                log::error!(
                    "[agent] 读取历史会话文件 {} 失败 ({err})，已暂停写回以避免覆盖已有历史",
                    path.display()
                );
                mgr.persist_path = None;
            }
        }
        mgr
    }

    pub fn rebuild_backend_routes(&mut self) {
        self.backend_routes.clear();
        for (cid, conv) in &self.conversations {
            if let Some(ref sid) = conv.backend_session_id {
                self.backend_routes.insert(
                    sid.clone(),
                    BackendSessionRoute::Thread {
                        conversation_id: cid.clone(),
                    },
                );
            }
            for run in &conv.subagent_runs {
                if run.promoted_thread_id.is_some() {
                    continue;
                }
                if let SubagentCarrier::Hosted {
                    ref backend_session_id,
                    ..
                } = run.carrier
                {
                    self.backend_routes.insert(
                        backend_session_id.clone(),
                        BackendSessionRoute::Subagent {
                            conversation_id: cid.clone(),
                            run_id: run.id.clone(),
                        },
                    );
                }
            }
        }
    }

    pub fn find_route_by_backend_session_id(
        &self,
        backend_session_id: &str,
    ) -> Option<BackendSessionRoute> {
        if let Some(route) = self.backend_routes.get(backend_session_id) {
            return Some(route.clone());
        }
        if self.conversations.contains_key(backend_session_id) {
            return Some(BackendSessionRoute::Thread {
                conversation_id: backend_session_id.to_string(),
            });
        }
        None
    }

    pub fn dev_session_context(&self, conversation_id: &str) -> Option<&DevSessionPromptContext> {
        self.dev_sessions.get(conversation_id)
    }

    /// 返回全部持有活跃 DevTools 授权的会话（按 `session_id` 字典序排列，确保受信任审批视图全量扫描）。
    pub fn all_dev_session_contexts(&self) -> Vec<(String, &DevSessionPromptContext)> {
        let mut items: Vec<(String, &DevSessionPromptContext)> = self
            .dev_sessions
            .iter()
            .map(|(k, v)| (k.clone(), v))
            .collect();
        items.sort_by(|a, b| a.0.cmp(&b.0));
        items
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

    pub fn session_l1_skills_catalog(&self, conversation_id: &str) -> Option<&str> {
        self.session_l1_skills_catalog
            .get(conversation_id)
            .map(String::as_str)
    }

    pub fn set_session_l1_skills_catalog(
        &mut self,
        conversation_id: impl Into<String>,
        catalog: Option<String>,
    ) {
        let key = conversation_id.into();
        match catalog.filter(|s| !s.trim().is_empty()) {
            Some(block) => {
                self.session_l1_skills_catalog.insert(key, block);
            }
            None => {
                self.session_l1_skills_catalog.remove(&key);
            }
        }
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

    pub fn cache_bot_policy(&mut self, bot: &crate::bot::Bot) {
        let key = bot.tag.trim().trim_start_matches('@').to_ascii_lowercase();
        if !key.is_empty() {
            self.bot_policies.insert(
                key.clone(),
                (
                    module::bot_disallowed_tools(bot),
                    crate::bot::bot_can_spawn_subagents(bot),
                ),
            );
            if !bot.system_prompt.trim().is_empty() {
                self.bot_prompts
                    .insert(key, bot.system_prompt.trim().to_string());
            }
        }
    }

    pub fn cached_bot_prompt(&self, tag: &str) -> Option<&str> {
        let key = tag.trim().trim_start_matches('@').to_ascii_lowercase();
        self.bot_prompts.get(&key).map(String::as_str)
    }

    pub fn sync_bot_policies(&mut self, bots: &BotStore) {
        let mut policies = default_bot_policies();
        let mut prompts = HashMap::new();
        for bot in bots.list() {
            let key = bot.tag.trim().trim_start_matches('@').to_ascii_lowercase();
            if !key.is_empty() {
                policies.insert(
                    key.clone(),
                    (
                        module::bot_disallowed_tools(&bot),
                        crate::bot::bot_can_spawn_subagents(&bot),
                    ),
                );
                if !bot.system_prompt.trim().is_empty() {
                    prompts.insert(key, bot.system_prompt.trim().to_string());
                }
            }
        }
        self.bot_policies = policies;
        self.bot_prompts = prompts;

        // 启动自愈：常驻 @ewe 主会话角色不可被历史误操作覆盖为 @lonewolf 或其他 Bot
        let mut repaired_main_ewe = false;
        for conv in self.conversations.values_mut() {
            if conv.is_main_ewe_session() {
                let needs_repair = conv.scope != SessionScope::Ewe
                    || !conv.thread_type.eq_ignore_ascii_case("ewe")
                    || !is_strict_ewe_bot_tag(conv.active_bot_tag.as_deref())
                    || conv.execution_mode.is_lonewolf()
                    || conv.lone_wolf_policy.is_some()
                    || conv.lone_wolf_state.is_some();
                if needs_repair {
                    conv.scope = SessionScope::Ewe;
                    conv.thread_type = "ewe".to_string();
                    conv.active_bot_tag = Some("ewe".to_string());
                    conv.execution_mode = AgentExecutionMode::Standard;
                    conv.lone_wolf_policy = None;
                    conv.lone_wolf_state = None;
                    repaired_main_ewe = true;
                }
            }
        }
        if repaired_main_ewe {
            self.save_to_disk();
        }

        let entries: Vec<(String, Option<String>, u8)> = self
            .conversations
            .iter()
            .map(|(id, c)| (id.clone(), c.active_bot_tag.clone(), c.orchestration_depth))
            .collect();
        for (conv_id, tag, depth) in entries {
            let resolved = tag.as_deref().and_then(|t| bots.resolve_tag(t));
            let (disallowed, _turn_access, session_access, _allows_spawn) =
                module::compute_bot_access_policy(resolved.as_ref(), depth);
            self.set_disallowed_tools(conv_id.clone(), disallowed);
            self.set_session_access(conv_id.clone(), session_access);
            if resolved.as_ref().is_some_and(crate::bot::bot_is_lonewolf) {
                let bot_policy = resolved.as_ref().and_then(crate::bot::bot_handoff_policy);
                if let Some(conv) = self.conversations.get_mut(&conv_id)
                    && !conv.is_main_ewe_session()
                {
                    conv.ensure_lone_wolf_mode(bot_policy);
                }
            }
        }
        self.recover_lonewolf_states_on_startup();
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

    pub fn session_orchestrator_mcp_entry(&self, conversation_id: &str) -> Option<&Option<PathBuf>> {
        self.session_orchestrator_mcp.get(conversation_id)
    }

    pub fn set_session_orchestrator_mcp(
        &mut self,
        conversation_id: impl Into<String>,
        path: Option<PathBuf>,
    ) {
        self.session_orchestrator_mcp
            .insert(conversation_id.into(), path);
    }

    pub fn prepare_disk_snapshot(&self) -> Option<ConversationDiskSnapshot> {
        let path = self.persist_path.clone()?;
        let items: Vec<Conversation> = self
            .conversations
            .values()
            .filter(|c| {
                !c.messages.is_empty()
                    || c.backend_session_id.is_some()
                    || c.active_turn_id.is_some()
                    || !c.subagent_runs.is_empty()
            })
            .cloned()
            .collect();
        let seq = self.persist_seq.fetch_add(1, Ordering::SeqCst) + 1;
        Some(ConversationDiskSnapshot {
            seq,
            path,
            items,
            queue: Arc::clone(&self.persist_queue),
        })
    }

    pub fn save_to_disk(&self) {
        let Some(snapshot) = self.prepare_disk_snapshot() else {
            return;
        };
        snapshot.persist_sync();
    }

    pub fn set_backend_binding(
        &mut self,
        conversation_id: &str,
        backend_session_id: String,
        machine_id: Option<String>,
        profile_id: Option<String>,
        cwd: Option<String>,
    ) {
        if let Some(old_sid) = self
            .conversations
            .get(conversation_id)
            .and_then(|c| c.backend_session_id.clone())
            && old_sid != backend_session_id
        {
            self.backend_routes.remove(&old_sid);
        }
        let conv = self.get_or_create(conversation_id);
        conv.backend_session_id = Some(backend_session_id.clone());
        if machine_id.is_some() {
            conv.machine_id = machine_id;
        }
        if profile_id.is_some() {
            conv.profile_id = profile_id;
        }
        if cwd.is_some() {
            conv.cwd = cwd;
        }
        self.backend_routes.insert(
            backend_session_id,
            BackendSessionRoute::Thread {
                conversation_id: conversation_id.to_string(),
            },
        );
        self.save_to_disk();
    }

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
        if let Some(tid) = cleared_turn
            && let Some(conv) = self.conversations.get_mut(conversation_id)
        {
            for run in &mut conv.subagent_runs {
                if matches!(run.carrier, SubagentCarrier::Embedded { .. })
                    && run.parent_turn_id == tid
                {
                    run.pending_permissions.clear();
                }
            }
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
        upsert_tool_step_in_messages(
            &mut conv.messages,
            turn_id,
            conv.active_bot_tag.clone(),
            conv.last_model_provenance.clone(),
            step,
            now,
        );
    }

    pub fn append_tool_step_output(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        tool_call_id: &str,
        text: &str,
    ) -> Option<(String, Option<StepLink>)> {
        let conv = self.conversations.get_mut(conversation_id)?;
        for msg in conv.messages.iter_mut().rev() {
            if msg.turn_id.as_deref() != Some(turn_id) {
                break;
            }
            if msg.role == MessageRole::Assistant
                && let Some(step) = msg
                    .steps
                    .iter_mut()
                    .find(|s| s.id.as_deref() == Some(tool_call_id))
            {
                step.output.get_or_insert_with(String::new).push_str(text);
                conv.updated_at = next_update_seq();
                return Some((step.kind.clone(), step.link.clone()));
            }
        }
        None
    }

    pub fn set_latest_tool_step_status(
        &mut self,
        conversation_id: &str,
        tool_call_id: &str,
        status: &str,
    ) {
        let Some(conv) = self.conversations.get_mut(conversation_id) else {
            return;
        };
        for msg in conv.messages.iter_mut().rev() {
            if msg.role == MessageRole::Assistant
                && let Some(step) = msg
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

    pub fn link_tool_step(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        tool_call_id: &str,
        link: StepLink,
    ) {
        let Some(conv) = self.conversations.get_mut(conversation_id) else {
            return;
        };
        for msg in conv.messages.iter_mut().rev() {
            if msg.turn_id.as_deref() != Some(turn_id) {
                break;
            }
            if msg.role == MessageRole::Assistant
                && let Some(step) = msg
                    .steps
                    .iter_mut()
                    .find(|s| s.id.as_deref() == Some(tool_call_id))
            {
                step.link = Some(link);
                return;
            }
        }
    }

    // ─── SubagentRun 管理（Hosted 与 Embedded 统一收口于父 Thread）──────────

    /// 登记一条新的 Hosted `SubagentRun`（由 `OrchestratorEndpoint` 在拿到 Sheepcote `backend_session_id` 后调用）。
    #[allow(clippy::too_many_arguments)]
    pub fn register_hosted_subagent_run(
        &mut self,
        parent_conversation_id: &str,
        parent_turn_id: &str,
        parent_tool_call_id: Option<String>,
        title: String,
        role_label: Option<String>,
        cwd: Option<String>,
        backend_session_id: String,
        active_turn_id: Option<String>,
        profile_id: Option<String>,
        machine_id: Option<String>,
        access: Option<String>,
        background: bool,
        model_provenance: Option<ResolvedModelProvenance>,
        initial_prompt: Option<String>,
    ) -> SubagentRun {
        let run_id = next_run_id();
        let now = next_update_seq();
        let mut transcript = Vec::new();
        if let Some(prompt) = initial_prompt.filter(|p| !p.trim().is_empty()) {
            transcript.push(ChatMessage {
                id: format!("msg-u-{run_id}-1"),
                role: MessageRole::User,
                level: None,
                content: prompt,
                thinking: None,
                thinking_duration_ms: None,
                bot_tag: None,
                turn_id: active_turn_id.clone(),
                steps: Vec::new(),
                attachments: Vec::new(),
                model_provenance: None,
                invoked_skills: Vec::new(),
            invoked_command: None,
            session_message: None,
            handoff_record: None,
            });
        }
        let run = SubagentRun {
            id: run_id.clone(),
            parent_turn_id: parent_turn_id.to_string(),
            parent_tool_call_id: parent_tool_call_id.clone(),
            title,
            role_label,
            cwd,
            carrier: SubagentCarrier::Hosted {
                backend_session_id: backend_session_id.clone(),
                active_turn_id,
                projected_seq: 0,
                active_channel: None,
                history_incomplete: false,
                profile_id,
                machine_id,
                access,
                background,
            },
            state: AgentTurnState::Running,
            model_provenance,
            started_at: now,
            finished_at: None,
            error_message: None,
            summary: None,
            usage: SubagentUsage::default(),
            pending_permissions: Vec::new(),
            promoted_thread_id: None,
            transcript,
        };
        let conv = self.get_or_create(parent_conversation_id);
        conv.subagent_runs.push(run.clone());
        conv.updated_at = now;
        if let Some(ref tc_id) = parent_tool_call_id {
            self.link_tool_step(
                parent_conversation_id,
                parent_turn_id,
                tc_id,
                StepLink::Subagent {
                    run_id: run_id.clone(),
                },
            );
        }
        self.backend_routes.insert(
            backend_session_id,
            BackendSessionRoute::Subagent {
                conversation_id: parent_conversation_id.to_string(),
                run_id,
            },
        );
        self.save_to_disk();
        run
    }

    /// 查找指定 Thread 下某个 `SubagentRun`。
    pub fn get_subagent_run(&self, conversation_id: &str, run_id: &str) -> Option<SubagentRun> {
        self.conversations
            .get(conversation_id)?
            .subagent_runs
            .iter()
            .find(|r| r.id == run_id)
            .cloned()
    }

    pub fn get_subagent_run_mut(
        &mut self,
        conversation_id: &str,
        run_id: &str,
    ) -> Option<&mut SubagentRun> {
        self.conversations
            .get_mut(conversation_id)?
            .subagent_runs
            .iter_mut()
            .find(|r| r.id == run_id)
    }

    pub fn find_embedded_run_by_native_session_id(
        &self,
        conversation_id: &str,
        native_session_id: &str,
    ) -> Option<String> {
        let target = native_session_id.trim();
        if target.is_empty() {
            return None;
        }
        self.conversations
            .get(conversation_id)?
            .subagent_runs
            .iter()
            .find(|r| {
                matches!(
                    &r.carrier,
                    SubagentCarrier::Embedded {
                        native_session_id: Some(sid),
                        ..
                    } if sid == target
                )
            })
            .map(|r| r.id.clone())
    }

    pub fn find_run_by_tool_call(
        &self,
        conversation_id: &str,
        tool_call_id: &str,
    ) -> Option<String> {
        self.conversations
            .get(conversation_id)?
            .subagent_runs
            .iter()
            .find(|r| r.parent_tool_call_id.as_deref() == Some(tool_call_id))
            .map(|r| r.id.clone())
    }

    pub fn has_active_embedded_subagents(&self, conversation_id: &str) -> bool {
        self.conversations
            .get(conversation_id)
            .is_some_and(|c| {
                c.subagent_runs.iter().any(|r| {
                    matches!(r.carrier, SubagentCarrier::Embedded { .. })
                        && (r.is_active() || r.is_background())
                })
            })
    }

    pub fn active_hosted_subagent_runs(&self, conversation_id: &str) -> Vec<SubagentRun> {
        self.conversations
            .get(conversation_id)
            .map(|c| {
                c.subagent_runs
                    .iter()
                    .filter(|r| {
                        r.is_hosted() && r.promoted_thread_id.is_none() && r.is_active()
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 创建或更新一条 Embedded `SubagentRun`（ACP 嵌套孙代理统一拍平归入根 Thread 的 `subagent_runs`）。
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_embedded_subagent_run(
        &mut self,
        conversation_id: &str,
        parent_turn_id: &str,
        native_session_id: Option<&str>,
        parent_tool_call_id: Option<&str>,
        title: Option<&str>,
        role_label: Option<&str>,
        cwd: Option<&str>,
        can_cancel: Option<bool>,
        state: Option<AgentTurnState>,
        error_message: Option<&str>,
        background: Option<bool>,
        initial_prompt: Option<&str>,
    ) -> String {
        let existing_id = native_session_id
            .and_then(|sid| self.find_embedded_run_by_native_session_id(conversation_id, sid))
            .or_else(|| {
                parent_tool_call_id
                    .and_then(|tc| self.find_run_by_tool_call(conversation_id, tc))
            });
        let now = next_update_seq();

        if let Some(run_id) = existing_id {
            if let Some(run) = self.get_subagent_run_mut(conversation_id, &run_id) {
                if let SubagentCarrier::Embedded {
                    native_session_id: ref mut sid_slot,
                    can_cancel: ref mut cancel_slot,
                    background: ref mut bg_slot,
                } = run.carrier
                {
                    if let Some(sid) = native_session_id.filter(|s| !s.trim().is_empty()) {
                        *sid_slot = Some(sid.trim().to_string());
                    }
                    if let Some(cc) = can_cancel {
                        *cancel_slot = cc;
                    }
                    if let Some(bg) = background {
                        *bg_slot = bg;
                    }
                }
                if run.parent_tool_call_id.is_none()
                    && let Some(tc) = parent_tool_call_id.filter(|s| !s.trim().is_empty())
                {
                    run.parent_tool_call_id = Some(tc.trim().to_string());
                }
                if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
                    let is_generic = run.title.is_empty()
                        || run.title.eq_ignore_ascii_case("subagent")
                        || run.title.eq_ignore_ascii_case("tool call")
                        || run.parent_tool_call_id.as_deref() == Some(run.title.as_str());
                    if is_generic {
                        run.title = t.to_string();
                    }
                }
                if run.role_label.is_none()
                    && let Some(r) = role_label.map(str::trim).filter(|s| !s.is_empty())
                {
                    run.role_label = Some(r.to_string());
                }
                if let Some(c) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
                    run.cwd = Some(c.to_string());
                }
                if let Some(err) = error_message.map(str::trim) {
                    run.error_message = if err.is_empty() {
                        None
                    } else {
                        Some(err.to_string())
                    };
                }
                if let Some(st) = state {
                    run.state = st;
                    if run.is_terminal() {
                        run.finished_at.get_or_insert(now);
                        run.pending_permissions.clear();
                        if let SubagentCarrier::Embedded {
                            ref mut background,
                            ref mut can_cancel,
                            ..
                        } = run.carrier
                        {
                            *background = false;
                            *can_cancel = false;
                        }
                    } else if st == AgentTurnState::Running {
                        run.error_message = None;
                    }
                }
                if let Some(prompt) = initial_prompt.map(str::trim).filter(|s| !s.is_empty())
                    && !run.transcript.iter().any(|m| m.role == MessageRole::User)
                {
                    run.transcript.insert(
                        0,
                        ChatMessage {
                            id: format!("msg-u-{run_id}-0"),
                            role: MessageRole::User,
                            level: None,
                            content: prompt.to_string(),
                            thinking: None,
                            thinking_duration_ms: None,
                            bot_tag: None,
                            turn_id: Some(parent_turn_id.to_string()),
                            steps: Vec::new(),
                            attachments: Vec::new(),
                            model_provenance: None,
                            invoked_skills: Vec::new(),
            invoked_command: None,
            session_message: None,
            handoff_record: None,
                        },
                    );
                }
            }
            self.prune_subagent_transcripts(conversation_id);
            return run_id;
        }

        let run_id = next_run_id();
        let resolved_title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(role_label.map(str::trim).filter(|s| !s.is_empty()))
            .unwrap_or("Subagent")
            .to_string();
        let initial_state = state.unwrap_or(AgentTurnState::Running);
        let mut transcript = Vec::new();
        if let Some(prompt) = initial_prompt.map(str::trim).filter(|s| !s.is_empty()) {
            transcript.push(ChatMessage {
                id: format!("msg-u-{run_id}-0"),
                role: MessageRole::User,
                level: None,
                content: prompt.to_string(),
                thinking: None,
                thinking_duration_ms: None,
                bot_tag: None,
                turn_id: Some(parent_turn_id.to_string()),
                steps: Vec::new(),
                attachments: Vec::new(),
                model_provenance: None,
                invoked_skills: Vec::new(),
            invoked_command: None,
            session_message: None,
            handoff_record: None,
            });
        }
        let run = SubagentRun {
            id: run_id.clone(),
            parent_turn_id: parent_turn_id.to_string(),
            parent_tool_call_id: parent_tool_call_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            title: resolved_title,
            role_label: role_label
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            cwd: cwd
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            carrier: SubagentCarrier::Embedded {
                native_session_id: native_session_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                can_cancel: can_cancel.unwrap_or(false),
                background: background.unwrap_or(false),
            },
            state: initial_state,
            model_provenance: None,
            started_at: now,
            finished_at: if matches!(
                initial_state,
                AgentTurnState::Completed
                    | AgentTurnState::Cancelled
                    | AgentTurnState::Interrupted
                    | AgentTurnState::Failed
                    | AgentTurnState::Unknown
            ) {
                Some(now)
            } else {
                None
            },
            error_message: error_message
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            summary: None,
            usage: SubagentUsage::default(),
            pending_permissions: Vec::new(),
            promoted_thread_id: None,
            transcript,
        };
        let conv = self.get_or_create(conversation_id);
        conv.subagent_runs.push(run);
        conv.updated_at = now;
        self.prune_subagent_transcripts(conversation_id);
        run_id
    }

    pub fn append_subagent_delta(
        &mut self,
        conversation_id: &str,
        run_id: &str,
        turn_id: &str,
        delta: &str,
    ) {
        let now = next_update_seq();
        let Some(conv) = self.conversations.get_mut(conversation_id) else {
            return;
        };
        conv.updated_at = now;
        let Some(run) = conv.subagent_runs.iter_mut().find(|r| r.id == run_id) else {
            return;
        };
        append_assistant_delta_in_messages(&mut run.transcript, turn_id, None, None, delta);
    }

    pub fn replace_subagent_text(
        &mut self,
        conversation_id: &str,
        run_id: &str,
        turn_id: &str,
        text: &str,
    ) {
        let now = next_update_seq();
        let Some(conv) = self.conversations.get_mut(conversation_id) else {
            return;
        };
        conv.updated_at = now;
        let Some(run) = conv.subagent_runs.iter_mut().find(|r| r.id == run_id) else {
            return;
        };
        if let Some(last) = run.transcript.last_mut()
            && last.role == MessageRole::Assistant
            && last.turn_id.as_deref() == Some(turn_id)
        {
            last.content = text.to_string();
        } else {
            run.transcript.push(ChatMessage {
                id: format!("msg-a-{}", run.transcript.len() + 1),
                role: MessageRole::Assistant,
                level: None,
                content: text.to_string(),
                thinking: None,
                thinking_duration_ms: None,
                bot_tag: None,
                turn_id: Some(turn_id.to_string()),
                steps: Vec::new(),
                attachments: Vec::new(),
                model_provenance: run.model_provenance.clone(),
                invoked_skills: Vec::new(),
            invoked_command: None,
            session_message: None,
            handoff_record: None,
            });
        }
    }

    pub fn append_subagent_thinking(
        &mut self,
        conversation_id: &str,
        run_id: &str,
        turn_id: &str,
        chunk: &str,
    ) {
        let now = next_update_seq();
        let Some(conv) = self.conversations.get_mut(conversation_id) else {
            return;
        };
        conv.updated_at = now;
        let Some(run) = conv.subagent_runs.iter_mut().find(|r| r.id == run_id) else {
            return;
        };
        append_assistant_thinking_in_messages(&mut run.transcript, turn_id, None, None, chunk, None);
    }

    pub fn upsert_subagent_tool_step(
        &mut self,
        conversation_id: &str,
        run_id: &str,
        turn_id: &str,
        mut step: ToolStep,
    ) {
        let now = next_update_seq();
        let Some(conv) = self.conversations.get_mut(conversation_id) else {
            return;
        };
        conv.updated_at = now;
        let Some(run) = conv.subagent_runs.iter_mut().find(|r| r.id == run_id) else {
            return;
        };
        if step.started_at.is_none() && step.status.eq_ignore_ascii_case("running") {
            step.started_at = Some(now);
        }
        upsert_tool_step_in_messages(
            &mut run.transcript,
            turn_id,
            None,
            run.model_provenance.clone(),
            step,
            now,
        );
    }

    pub fn append_subagent_tool_output(
        &mut self,
        conversation_id: &str,
        run_id: &str,
        turn_id: &str,
        tool_call_id: &str,
        text: &str,
    ) {
        let now = next_update_seq();
        let Some(conv) = self.conversations.get_mut(conversation_id) else {
            return;
        };
        conv.updated_at = now;
        let Some(run) = conv.subagent_runs.iter_mut().find(|r| r.id == run_id) else {
            return;
        };
        for msg in run.transcript.iter_mut().rev() {
            if msg.turn_id.as_deref() != Some(turn_id) {
                break;
            }
            if msg.role == MessageRole::Assistant
                && let Some(step) = msg
                    .steps
                    .iter_mut()
                    .find(|s| s.id.as_deref() == Some(tool_call_id))
            {
                step.output.get_or_insert_with(String::new).push_str(text);
                return;
            }
        }
    }

    pub fn push_subagent_permission(
        &mut self,
        conversation_id: &str,
        run_id: &str,
        mut perm: PendingPermission,
    ) {
        perm.subagent_run_id = Some(run_id.to_string());
        let now = next_update_seq();
        let parent_tc = {
            let Some(conv) = self.conversations.get_mut(conversation_id) else {
                return;
            };
            conv.updated_at = now;
            let Some(run) = conv.subagent_runs.iter_mut().find(|r| r.id == run_id) else {
                return;
            };
            if let Some(existing) = run
                .pending_permissions
                .iter_mut()
                .find(|p| p.request_id == perm.request_id)
            {
                *existing = perm;
            } else {
                run.pending_permissions.push(perm);
            }
            run.state = AgentTurnState::WaitingPermission;
            run.parent_tool_call_id.clone()
        };
        if let Some(ptc) = parent_tc {
            self.set_latest_tool_step_status(conversation_id, &ptc, "blocked");
        }
    }

    pub fn resolve_subagent_permission(
        &mut self,
        conversation_id: &str,
        run_id: &str,
        request_id: &str,
    ) -> Option<PendingPermission> {
        let (removed, still_pending, parent_tc) = {
            let conv = self.conversations.get_mut(conversation_id)?;
            let run = conv.subagent_runs.iter_mut().find(|r| r.id == run_id)?;
            let idx = run
                .pending_permissions
                .iter()
                .position(|p| p.request_id == request_id)?;
            let removed = run.pending_permissions.remove(idx);
            let still_pending = !run.pending_permissions.is_empty();
            if !still_pending && run.state == AgentTurnState::WaitingPermission {
                run.state = AgentTurnState::Running;
            }
            (removed, still_pending, run.parent_tool_call_id.clone())
        };
        if !still_pending && let Some(ptc) = parent_tc {
            self.set_latest_tool_step_status(conversation_id, &ptc, "running");
        }
        Some(removed)
    }

    pub fn set_subagent_state(
        &mut self,
        conversation_id: &str,
        run_id: &str,
        state: AgentTurnState,
        error_message: Option<String>,
    ) {
        let now = next_update_seq();
        let parent_tc = {
            let Some(conv) = self.conversations.get_mut(conversation_id) else {
                return;
            };
            conv.updated_at = now;
            let Some(run) = conv.subagent_runs.iter_mut().find(|r| r.id == run_id) else {
                return;
            };
            run.state = state;
            if let Some(err) = error_message {
                run.error_message = Some(err);
            } else if state == AgentTurnState::Running {
                run.error_message = None;
                run.finished_at = None;
            }
            if run.is_terminal() {
                run.finished_at.get_or_insert(now);
                run.pending_permissions.clear();
                if run.summary.is_none() {
                    run.summary = run.latest_assistant_excerpt(1200);
                }
                match &mut run.carrier {
                    SubagentCarrier::Hosted {
                        active_channel, ..
                    } => {
                        *active_channel = None;
                    }
                    SubagentCarrier::Embedded {
                        background,
                        can_cancel,
                        ..
                    } => {
                        *background = false;
                        *can_cancel = false;
                    }
                }
            }
            run.parent_tool_call_id.clone()
        };
        if let Some(ptc) = parent_tc {
            self.set_latest_tool_step_status(
                conversation_id,
                &ptc,
                turn_state_to_step_status(state),
            );
        }
        self.prune_subagent_transcripts(conversation_id);
        self.save_to_disk();
    }

    /// 终态 `transcript` 留存策略：活跃项全留，单 Thread 最近 20 条终态保留完整 `transcript`，更早记录裁剪为元信息 + `summary`。
    pub fn prune_subagent_transcripts(&mut self, conversation_id: &str) {
        let Some(conv) = self.conversations.get_mut(conversation_id) else {
            return;
        };
        let mut terminal_indices: Vec<(usize, u64)> = conv
            .subagent_runs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.is_terminal())
            .map(|(i, r)| (i, r.finished_at.unwrap_or(r.started_at)))
            .collect();
        if terminal_indices.len() <= MAX_RETAINED_SUBAGENT_TRANSCRIPTS {
            return;
        }
        // 最新的排前面，保留前 20 条，其余裁剪 transcript（确保 summary 已固化）。
        terminal_indices.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        for (idx, _) in terminal_indices.into_iter().skip(MAX_RETAINED_SUBAGENT_TRANSCRIPTS) {
            let run = &mut conv.subagent_runs[idx];
            if !run.transcript.is_empty() {
                if run.summary.is_none() {
                    run.summary = run.latest_assistant_excerpt(1200);
                }
                run.transcript.clear();
            }
        }
    }

    /// 一键 Promote（仅 Hosted，运行中 / 待审批 / 终态均支持）：
    /// 原子创建一等 Thread（`origin: Promoted`, `orchestration_depth: 0`, `preserve_existing_mcp_on_reuse: true`），
    /// 继承 `backend_session_id` / `cwd` / `project_id` / `transcript` / `pending_permissions`，
    /// 重绑 `BackendSessionRoute`，在原 `SubagentRun` 写入 `promoted_thread_id`，并重算父 Thread 的 `awaiting_subagents_resume`。
    pub fn promote_subagent_run(
        &mut self,
        conversation_id: &str,
        run_id: &str,
    ) -> Result<PromoteSubagentOutcome> {
        let (
            parent_scope,
            parent_project_id,
            parent_branch,
            parent_perm_mode,
            run_snapshot,
        ) = {
            let parent = self
                .conversations
                .get(conversation_id)
                .with_context(|| format!("父 Thread 不存在: {conversation_id}"))?;
            let run = parent
                .subagent_runs
                .iter()
                .find(|r| r.id == run_id)
                .with_context(|| format!("SubagentRun 不存在: {run_id}"))?
                .clone();
            if let Some(ref existing_tid) = run.promoted_thread_id {
                if let Some(existing) = self.conversations.get(existing_tid).cloned() {
                    let bsid = run.backend_session_id().unwrap_or("").to_string();
                    return Ok(PromoteSubagentOutcome {
                        promoted_thread: existing,
                        backend_session_id: bsid,
                        active_turn_id: None,
                        was_active: false,
                        idle_parent_resume_plan: None,
                    });
                }
            }
            (
                parent.scope,
                parent.project_id.clone(),
                parent.branch.clone(),
                parent.permission_mode.clone(),
                run,
            )
        };

        let SubagentCarrier::Hosted {
            backend_session_id,
            active_turn_id,
            projected_seq,
            active_channel,
            history_incomplete,
            profile_id,
            machine_id,
            access,
            ..
        } = run_snapshot.carrier.clone()
        else {
            bail!("仅宿主托管（Hosted）Subagent 支持转为独立 Thread");
        };

        let new_thread_id = next_session_id();
        let now = next_update_seq();
        let was_active = run_snapshot.is_active();

        let mut migrated_perms = run_snapshot.pending_permissions.clone();
        for p in &mut migrated_perms {
            p.conversation_id = new_thread_id.clone();
            p.subagent_run_id = None;
        }

        let thread_type = if parent_project_id.is_some() || run_snapshot.cwd.is_some() {
            THREAD_TYPE_PROJECT.to_string()
        } else {
            THREAD_TYPE_CHAT.to_string()
        };

        let mut promoted = Conversation::new(&new_thread_id);
        promoted.scope = parent_scope;
        promoted.thread_type = thread_type;
        promoted.origin = ThreadOrigin::Promoted {
            parent_thread_id: conversation_id.to_string(),
            subagent_run_id: run_id.to_string(),
        };
        promoted.title = if run_snapshot.title.trim().is_empty() {
            run_snapshot
                .role_label
                .clone()
                .unwrap_or_else(|| "Promoted thread".to_string())
        } else {
            run_snapshot.title.clone()
        };
        promoted.updated_at = now;
        promoted.project_id = parent_project_id;
        promoted.branch = parent_branch;
        promoted.permission_mode = parent_perm_mode;
        promoted.last_model_provenance = run_snapshot.model_provenance.clone();
        promoted.model = run_snapshot
            .model_provenance
            .as_ref()
            .and_then(|p| p.resolved_model_id.clone());
        promoted.effort = run_snapshot
            .model_provenance
            .as_ref()
            .and_then(|p| p.resolved_effort.clone());
        promoted.turn_state = Some(run_snapshot.state);
        promoted.active_turn_id = active_turn_id.clone();
        promoted.projected_seq = projected_seq;
        promoted.active_channel = active_channel;
        promoted.history_incomplete = history_incomplete;
        promoted.backend_session_id = Some(backend_session_id.clone());
        promoted.machine_id = machine_id;
        promoted.profile_id = profile_id;
        promoted.cwd = run_snapshot.cwd.clone();
        promoted.orchestration_depth = 0;
        promoted.preserve_existing_mcp_on_reuse = true;
        promoted.messages = run_snapshot.transcript.clone();
        promoted.pending_permissions = migrated_perms;
        promoted.context_tokens = estimate_tokens(&promoted.messages);
        promoted.input_tokens = run_snapshot.usage.input_tokens;
        promoted.output_tokens = run_snapshot.usage.output_tokens;
        promoted.cache_read_tokens = run_snapshot.usage.cache_read_tokens;
        promoted.cache_write_tokens = run_snapshot.usage.cache_write_tokens;
        promoted.diff_added = run_snapshot.usage.diff_added;
        promoted.diff_removed = run_snapshot.usage.diff_removed;

        // 1. 写入新 Thread，更新原 SubagentRun 指针并清理其待审（已迁移至新 Thread）
        self.conversations
            .insert(new_thread_id.clone(), promoted.clone());
        if let Some(acc) = access {
            self.session_access.insert(new_thread_id.clone(), acc);
        }
        if let Some(parent) = self.conversations.get_mut(conversation_id)
            && let Some(run) = parent.subagent_runs.iter_mut().find(|r| r.id == run_id)
        {
            run.promoted_thread_id = Some(new_thread_id.clone());
            run.pending_permissions.clear();
            if let SubagentCarrier::Hosted {
                ref mut active_channel,
                ..
            } = run.carrier
            {
                *active_channel = None;
            }
        }
        // 2. 重绑 BackendSessionRoute 至新 Thread
        self.backend_routes.insert(
            backend_session_id.clone(),
            BackendSessionRoute::Thread {
                conversation_id: new_thread_id.clone(),
            },
        );
        self.active_by_scope
            .set(promoted.scope, new_thread_id.clone());
        if promoted.scope != SessionScope::Ewe {
            self.active_conversation_id = new_thread_id;
        }

        // 3. 若其为父 Thread 等待中的最后一个活跃 Hosted Subagent，重算 awaiting_subagents_resume
        let (resume_plan, _) = self.claim_idle_parent_auto_resume_for_parent(conversation_id);
        self.save_to_disk();

        Ok(PromoteSubagentOutcome {
            promoted_thread: promoted,
            backend_session_id,
            active_turn_id,
            was_active,
            idle_parent_resume_plan: resume_plan,
        })
    }

    /// 父回合收敛其下所有前景非终态 Embedded Subagent（后台 Embedded 保持存活由 `session_attach` 跟进）。
    pub fn converge_embedded_subagents(
        &mut self,
        conversation_id: &str,
        parent_turn_id: &str,
        final_state: AgentTurnState,
    ) {
        let now = next_update_seq();
        let mut links_to_update = Vec::new();
        if let Some(conv) = self.conversations.get_mut(conversation_id) {
            for run in &mut conv.subagent_runs {
                if run.parent_turn_id != parent_turn_id || run.is_terminal() {
                    continue;
                }
                let SubagentCarrier::Embedded {
                    background,
                    can_cancel,
                    ..
                } = &mut run.carrier
                else {
                    continue;
                };
                if *background && final_state == AgentTurnState::Completed {
                    continue;
                }
                *can_cancel = false;
                run.state = final_state;
                run.finished_at.get_or_insert(now);
                run.pending_permissions.clear();
                if let Some(ref ptc) = run.parent_tool_call_id {
                    links_to_update.push(ptc.clone());
                }
            }
        }
        let step_st = turn_state_to_step_status(final_state);
        for ptc in links_to_update {
            self.set_latest_tool_step_status(conversation_id, &ptc, step_st);
        }
    }

    /// 显式取消或失联时收敛该 Thread 下全部非终态 Embedded Subagent（含后台）。
    pub fn converge_all_embedded_subagents(
        &mut self,
        conversation_id: &str,
        final_state: AgentTurnState,
    ) {
        let now = next_update_seq();
        let mut links_to_update = Vec::new();
        if let Some(conv) = self.conversations.get_mut(conversation_id) {
            for run in &mut conv.subagent_runs {
                if run.is_terminal() {
                    continue;
                }
                let SubagentCarrier::Embedded {
                    background,
                    can_cancel,
                    ..
                } = &mut run.carrier
                else {
                    continue;
                };
                *background = false;
                *can_cancel = false;
                run.state = final_state;
                run.finished_at.get_or_insert(now);
                run.pending_permissions.clear();
                if let Some(ref ptc) = run.parent_tool_call_id {
                    links_to_update.push(ptc.clone());
                }
            }
        }
        let step_st = turn_state_to_step_status(final_state);
        for ptc in links_to_update {
            self.set_latest_tool_step_status(conversation_id, &ptc, step_st);
        }
    }

    /// 连上 Sheepcote 并完成 `agent.session_list` 对账后调用：
    /// 将确认失联的 Hosted / Embedded 非终态 SubagentRun 标为 `AgentTurnState::Interrupted`，并清理悬空 `awaiting_subagents_resume`。
    pub fn reconcile_orphaned_subagents_after_bridge(
        &mut self,
        seen_backend_sessions: &HashSet<String>,
    ) -> bool {
        let now = next_update_seq();
        let mut changed = false;
        let conv_ids: Vec<String> = self.conversations.keys().cloned().collect();
        for cid in conv_ids {
            let mut parent_links = Vec::new();
            let Some(conv) = self.conversations.get_mut(&cid) else {
                continue;
            };
            let parent_alive = conv
                .backend_session_id
                .as_deref()
                .is_some_and(|sid| seen_backend_sessions.contains(sid));
            for run in &mut conv.subagent_runs {
                if run.is_terminal() {
                    continue;
                }
                match &mut run.carrier {
                    SubagentCarrier::Hosted {
                        backend_session_id,
                        active_channel,
                        ..
                    } => {
                        if active_channel.is_none()
                            && !seen_backend_sessions.contains(backend_session_id.as_str())
                        {
                            run.state = AgentTurnState::Interrupted;
                            run.finished_at.get_or_insert(now);
                            run.pending_permissions.clear();
                            if run.error_message.is_none() {
                                run.error_message =
                                    Some("宿主或 Worker 重启导致子代理会话失联".to_string());
                            }
                            if let Some(ref ptc) = run.parent_tool_call_id {
                                parent_links.push(ptc.clone());
                            }
                            changed = true;
                        }
                    }
                    SubagentCarrier::Embedded {
                        background,
                        can_cancel,
                        ..
                    } => {
                        if !parent_alive {
                            run.state = AgentTurnState::Interrupted;
                            run.finished_at.get_or_insert(now);
                            run.pending_permissions.clear();
                            *background = false;
                            *can_cancel = false;
                            if let Some(ref ptc) = run.parent_tool_call_id {
                                parent_links.push(ptc.clone());
                            }
                            changed = true;
                        }
                    }
                }
            }
            // 若父 Thread 标记 awaiting_subagents_resume 但已无任何活跃 Hosted Subagent 且后端会话已失联，清理悬空标记
            let has_active_hosted = conv
                .subagent_runs
                .iter()
                .any(|r| r.is_hosted() && r.promoted_thread_id.is_none() && r.is_active());
            if conv.awaiting_subagents_resume && !has_active_hosted && !parent_alive {
                conv.awaiting_subagents_resume = false;
                if conv.turn_state == Some(AgentTurnState::Idle) {
                    conv.turn_state = Some(AgentTurnState::Interrupted);
                }
                changed = true;
            }
            for ptc in parent_links {
                self.set_latest_tool_step_status(&cid, &ptc, "failed");
            }
        }
        if changed {
            self.save_to_disk();
        }
        changed
    }

    pub fn mark_explicit_cancel(&mut self, conversation_id: &str, turn_id: Option<&str>) {
        if let Some(conv) = self.conversations.get_mut(conversation_id) {
            conv.awaiting_subagents_resume = false;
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

    /// 解析父 Thread 回合收到 `Cancelled` 时的最终状态：
    /// 仅绑定当前 Thread 下仍活跃的 Hosted `SubagentRun`；绝不绑定独立 `Spawned` Thread。
    pub fn resolve_turn_cancelled_state(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
    ) -> AgentTurnState {
        self.converge_all_embedded_subagents(conversation_id, AgentTurnState::Cancelled);
        if self.is_explicitly_cancelled(conversation_id, turn_id) {
            if let Some(conv) = self.conversations.get_mut(conversation_id) {
                conv.awaiting_subagents_resume = false;
            }
            return AgentTurnState::Cancelled;
        }
        let active_hosted = self.active_hosted_subagent_runs(conversation_id);
        let already_awaiting = self
            .conversations
            .get(conversation_id)
            .is_some_and(|c| c.awaiting_subagents_resume);
        if active_hosted.is_empty() && !already_awaiting {
            if let Some(conv) = self.conversations.get_mut(conversation_id) {
                conv.awaiting_subagents_resume = false;
            }
            return AgentTurnState::Cancelled;
        }
        let can_auto_resume = self
            .conversations
            .get(conversation_id)
            .is_some_and(|c| c.auto_resume_count < MAX_AUTO_RESUME_ATTEMPTS);
        let has_notice = self.conversations.get(conversation_id).is_some_and(|c| {
            c.messages.iter().any(|m| {
                m.role == MessageRole::System
                    && m.turn_id.as_deref() == Some(turn_id)
                    && m.content.contains("已转为待命（idle）")
            })
        });
        if let Some(conv) = self.conversations.get_mut(conversation_id) {
            conv.awaiting_subagents_resume = true;
        }
        if !already_awaiting && !has_notice && !active_hosted.is_empty() {
            let count = active_hosted.len();
            let notice = if can_auto_resume {
                format!(
                    "当前回合已被动中断或挂起，仍有 {count} 个 Subagent 在后台运行；已转为待命（idle），待其全部结束后将自动唤醒继续验收。"
                )
            } else {
                format!(
                    "当前回合已被动中断或挂起，仍有 {count} 个 Subagent 在后台运行；已转为待命（idle），待其结束后请发送消息继续验收。"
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

    /// 检查父 Thread 是否满足自动唤醒条件（仅针对其自有 Hosted `SubagentRun`）。
    pub fn claim_idle_parent_auto_resume_for_parent(
        &mut self,
        parent_id: &str,
    ) -> (Option<IdleParentResumePlan>, bool) {
        let (
            is_idle_awaiting,
            active_channel,
            auto_resume_count,
            backend_session_id,
            model,
            effort,
            active_bot_tag,
        ) = {
            let Some(parent) = self.conversations.get(parent_id) else {
                return (None, false);
            };
            (
                parent.turn_state == Some(AgentTurnState::Idle)
                    && parent.awaiting_subagents_resume,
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
        if !self.active_hosted_subagent_runs(parent_id).is_empty() {
            return (None, false);
        }
        if auto_resume_count >= MAX_AUTO_RESUME_ATTEMPTS {
            if let Some(parent) = self.conversations.get_mut(parent_id) {
                parent.awaiting_subagents_resume = false;
                parent.updated_at = next_update_seq();
            }
            self.push_system_notice(
                parent_id,
                None,
                SystemNoticeLevel::Info,
                "后台 Subagent 已全部结束（已达自动唤醒上限），请发送消息继续验收或汇总。",
            );
            self.save_to_disk();
            return (None, true);
        }
        let Some(backend_session_id) = backend_session_id.filter(|s| !s.trim().is_empty()) else {
            if let Some(parent) = self.conversations.get_mut(parent_id) {
                parent.awaiting_subagents_resume = false;
                parent.updated_at = next_update_seq();
            }
            self.save_to_disk();
            return (None, true);
        };

        let subagents: Vec<IdleSubagentSummary> = self
            .conversations
            .get(parent_id)
            .map(|p| {
                p.subagent_runs
                    .iter()
                    .filter(|r| r.is_hosted())
                    .map(|r| {
                        let (bsid, atid) = match &r.carrier {
                            SubagentCarrier::Hosted {
                                backend_session_id,
                                active_turn_id,
                                ..
                            } => (Some(backend_session_id.clone()), active_turn_id.clone()),
                            SubagentCarrier::Embedded { .. } => (None, None),
                        };
                        IdleSubagentSummary {
                            run_id: r.id.clone(),
                            backend_session_id: bsid,
                            active_turn_id: atid,
                            role_label: r
                                .role_label
                                .clone()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or_else(|| "Subagent".to_string()),
                            title: r.title.clone(),
                            state: r.state,
                            text_excerpt: r.latest_assistant_excerpt(500),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut disallowed = self.disallowed_tools(parent_id).to_vec();
        if disallowed.is_empty()
            && let Some(tag) = active_bot_tag.as_deref()
        {
            let key = tag.trim().trim_start_matches('@').to_ascii_lowercase();
            if let Some((policy_disallowed, _)) = self.bot_policies.get(&key) {
                disallowed = policy_disallowed.clone();
            }
        }
        let turn_access = if module::requires_read_only_access(&disallowed) {
            Some("read_only".to_string())
        } else {
            None
        };

        if let Some(parent) = self.conversations.get_mut(parent_id) {
            parent.awaiting_subagents_resume = false;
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
            "后台 Subagent 已全部结束，正在自动唤醒继续验收…",
        );
        self.save_to_disk();

        (
            Some(IdleParentResumePlan {
                parent_conversation_id: parent_id.to_string(),
                backend_session_id,
                turn_access,
                model,
                effort,
                subagents,
            }),
            true,
        )
    }

    // ─── Thread 常规读写与管理 ──────────────────────────────────────────────

    pub fn active_conversation_id(&self) -> &str {
        &self.active_conversation_id
    }

    pub fn active_by_scope(&self) -> &ActiveConversationsByScope {
        &self.active_by_scope
    }

    pub fn active_conversation_id_for_scope(&self, scope: SessionScope) -> &str {
        self.active_by_scope.get(scope)
    }

    pub fn active_conversation_for_scope(&self, scope: SessionScope) -> Conversation {
        let id = self.active_by_scope.get(scope);
        self.conversations
            .get(id)
            .cloned()
            .unwrap_or_else(|| {
                let mut conv = Conversation::new(id);
                conv.scope = scope;
                if scope == SessionScope::Ewe {
                    conv.thread_type = "ewe".to_string();
                    conv.active_bot_tag = Some("ewe".to_string());
                }
                conv
            })
    }

    fn is_workbench_in_ewe_scope(&self) -> bool {
        self.active_conversation_id == self.active_by_scope.ewe
            || self
                .conversations
                .get(&self.active_conversation_id)
                .is_some_and(|c| c.scope == SessionScope::Ewe)
    }

    /// 主工作台在 `Chat <-> Code <-> Ewe (Studio)` 间切换时，将主窗活跃会话槽位投影到对应域的记忆会话。
    pub fn sync_workbench_scope(&mut self, scope: SessionScope) {
        let target_id = self.active_by_scope.get(scope).to_string();
        if scope == SessionScope::Ewe && !self.conversations.contains_key(&target_id) {
            let mut conv = Conversation::new(&target_id);
            conv.scope = SessionScope::Ewe;
            conv.thread_type = "ewe".to_string();
            conv.active_bot_tag = Some("ewe".to_string());
            self.conversations.insert(target_id.clone(), conv);
        }
        self.active_conversation_id = target_id;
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

    pub fn is_child_of_ewe(&self, conversation_id: &str) -> bool {
        let mut current = conversation_id;
        for _ in 0..16 {
            let Some(conv) = self.conversations.get(current) else {
                break;
            };
            let parent_id = match &conv.origin {
                ThreadOrigin::Spawned {
                    parent_thread_id, ..
                }
                | ThreadOrigin::Promoted {
                    parent_thread_id, ..
                } => parent_thread_id.as_str(),
                ThreadOrigin::User | ThreadOrigin::HandedOff { .. } => break,
            };
            if parent_id == current || parent_id == conversation_id {
                break;
            }
            let Some(parent) = self.conversations.get(parent_id) else {
                break;
            };
            if is_strict_ewe_bot_tag(parent.active_bot_tag.as_deref()) {
                return true;
            }
            current = parent_id;
        }
        false
    }

    /// 返回按最近更新倒序排列的所有一等 Thread（主表已纯化，无需任何伪子会话过滤）。
    pub fn sessions(&self) -> Vec<Conversation> {
        let mut list: Vec<Conversation> = self
            .conversations
            .values()
            .filter(|c| !c.messages.is_empty() || !matches!(c.origin, ThreadOrigin::User))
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

    pub fn create_new_session_with_scope(
        &mut self,
        project_id: Option<String>,
        scope: SessionScope,
        thread_type: Option<String>,
    ) -> Conversation {
        let id = next_session_id();
        let in_ewe = self.is_workbench_in_ewe_scope();
        self.active_by_scope.set(scope, id.clone());
        if scope != SessionScope::Ewe || in_ewe {
            self.active_conversation_id = id.clone();
        }
        let mut conv = Conversation::new(&id);
        conv.scope = scope;
        conv.thread_type = thread_type.unwrap_or_else(|| {
            if scope == SessionScope::Ewe {
                "ewe".to_string()
            } else if project_id.is_some() {
                THREAD_TYPE_PROJECT.to_string()
            } else {
                THREAD_TYPE_CHAT.to_string()
            }
        });
        if scope == SessionScope::Ewe && conv.active_bot_tag.is_none() {
            conv.active_bot_tag = Some("ewe".to_string());
        }
        conv.project_id = project_id;
        self.conversations.insert(id, conv.clone());
        conv
    }

    pub fn select_session_with_scope(
        &mut self,
        conversation_id: Option<&str>,
        project_id: Option<String>,
        scope: Option<SessionScope>,
        thread_type: Option<String>,
    ) -> Conversation {
        match conversation_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "new")
        {
            Some(id) => {
                let exists = self.conversations.contains_key(id);
                let mut conv = self
                    .conversations
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| Conversation::new(id));
                if conv.project_id.is_none() && project_id.is_some() {
                    conv.project_id = project_id;
                }
                if !exists {
                    if let Some(s) = scope {
                        conv.scope = s;
                    }
                    if let Some(tt) = thread_type {
                        conv.thread_type = tt;
                    } else if conv.scope == SessionScope::Ewe {
                        conv.thread_type = "ewe".to_string();
                    } else if conv.project_id.is_some() {
                        conv.thread_type = THREAD_TYPE_PROJECT.to_string();
                    }
                    if conv.scope == SessionScope::Ewe && conv.active_bot_tag.is_none() {
                        conv.active_bot_tag = Some("ewe".to_string());
                    }
                }
                let in_ewe = self.is_workbench_in_ewe_scope();
                let effective_scope = scope.unwrap_or(conv.scope);
                self.active_by_scope.set(effective_scope, id.to_string());
                if effective_scope != SessionScope::Ewe || in_ewe {
                    self.active_conversation_id = id.to_string();
                }
                self.conversations.insert(id.to_string(), conv.clone());
                conv
            }
            None => self.create_new_session_with_scope(
                project_id,
                scope.unwrap_or(SessionScope::Chat),
                thread_type,
            ),
        }
    }

    /// 删除指定 Thread：绝不级联删除独立 `Spawned` / `Promoted` Thread；
    /// 返回需要通知 Sheepcote 取消/关闭的自有 Hosted `SubagentRun` 列表，并彻底清理 `BackendSessionRoute`。
    pub fn delete_session(&mut self, conversation_id: &str) -> DeleteSessionOutcome {
        let Some(removed_conv) = self.conversations.remove(conversation_id) else {
            return DeleteSessionOutcome::default();
        };
        if let Some(ref sid) = removed_conv.backend_session_id {
            self.backend_routes.remove(sid);
        }
        let running_turn = matches!(
            removed_conv.turn_state,
            Some(AgentTurnState::Running | AgentTurnState::WaitingPermission)
        )
        .then(|| {
            (
                removed_conv.backend_session_id.clone(),
                removed_conv.active_turn_id.clone(),
            )
        });
        let mut hosted_subagents = Vec::new();
        for run in &removed_conv.subagent_runs {
            if run.promoted_thread_id.is_some() {
                continue;
            }
            if let SubagentCarrier::Hosted {
                ref backend_session_id,
                ref active_turn_id,
                ..
            } = run.carrier
            {
                self.backend_routes.remove(backend_session_id);
                hosted_subagents.push((
                    run.id.clone(),
                    backend_session_id.clone(),
                    active_turn_id.clone(),
                ));
            }
        }
        self.dev_sessions.remove(conversation_id);
        self.session_l1_skills_catalog.remove(conversation_id);
        self.disallowed_tools.remove(conversation_id);
        self.session_access.remove(conversation_id);
        self.session_mcp_handle.remove(conversation_id);
        self.session_orchestrator_mcp.remove(conversation_id);
        self.clear_explicit_cancel(conversation_id);
        self.internal_handoff_cancelled_turns
            .retain(|(cid, _)| cid != conversation_id);
        if let Some(ref lw) = removed_conv.lone_wolf_state
            && let Some(ref fb) = lw.workspace_fallback_file
        {
            cleanup_workspace_fallback_handoff(fb);
        }
        if let Some(ref sd) = self.state_dir {
            cleanup_conversation_handoffs(sd, conversation_id);
        }
        let fallback_for_scope = |sessions: &[Conversation], scope: SessionScope| -> String {
            sessions
                .iter()
                .find(|c| c.scope == scope)
                .map(|c| c.id.clone())
                .unwrap_or_else(next_session_id)
        };
        let remaining = self.sessions();
        if self.active_by_scope.chat == conversation_id {
            self.active_by_scope.chat = fallback_for_scope(&remaining, SessionScope::Chat);
        }
        if self.active_by_scope.code == conversation_id {
            self.active_by_scope.code = fallback_for_scope(&remaining, SessionScope::Code);
        }
        if self.active_by_scope.ewe == conversation_id {
            self.active_by_scope.ewe = fallback_for_scope(&remaining, SessionScope::Ewe);
        }
        if self.active_conversation_id == conversation_id {
            self.active_conversation_id = match removed_conv.scope {
                SessionScope::Code => self.active_by_scope.code.clone(),
                SessionScope::Ewe => self.active_by_scope.ewe.clone(),
                SessionScope::Chat => self.active_by_scope.chat.clone(),
            };
        }
        self.save_to_disk();
        DeleteSessionOutcome {
            deleted: true,
            running_turn,
            hosted_subagents,
        }
    }

    pub fn record_user_turn(
        &mut self,
        conversation_id: &str,
        project_id: Option<String>,
        bot_tag: Option<String>,
        text: String,
    ) -> (String, Conversation) {
        self.record_user_turn_full(conversation_id, project_id, bot_tag, None, text, Vec::new())
    }

    pub fn record_user_turn_full(
        &mut self,
        conversation_id: &str,
        project_id: Option<String>,
        bot_tag: Option<String>,
        model: Option<String>,
        text: String,
        attachments: Vec<MessageAttachment>,
    ) -> (String, Conversation) {
        self.record_turn_inner(
            conversation_id,
            project_id,
            bot_tag,
            model,
            text,
            attachments,
            Vec::new(),
            None,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_user_turn_with_commands(
        &mut self,
        conversation_id: &str,
        project_id: Option<String>,
        bot_tag: Option<String>,
        model: Option<String>,
        text: String,
        attachments: Vec<MessageAttachment>,
        invoked_skills: Vec<InvokedSkill>,
        invoked_command: Option<InvokedCommand>,
    ) -> (String, Conversation) {
        self.record_turn_inner(
            conversation_id,
            project_id,
            bot_tag,
            model,
            text,
            attachments,
            invoked_skills,
            invoked_command,
            true,
        )
    }

    /// 供后台编排器派发子线程写入首条任务消息：
    /// 不修改 `active_conversation_id`，也不重置 `Spawned` 线程的 `orchestration_depth`。
    pub fn record_spawned_initial_turn(
        &mut self,
        conversation_id: &str,
        bot_tag: Option<String>,
        text: String,
    ) -> (String, Conversation) {
        self.record_turn_inner(
            conversation_id,
            None,
            bot_tag,
            None,
            text,
            Vec::new(),
            Vec::new(),
            None,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_turn_inner(
        &mut self,
        conversation_id: &str,
        project_id: Option<String>,
        bot_tag: Option<String>,
        model: Option<String>,
        text: String,
        attachments: Vec<MessageAttachment>,
        invoked_skills: Vec<InvokedSkill>,
        invoked_command: Option<InvokedCommand>,
        user_takeover: bool,
    ) -> (String, Conversation) {
        let turn_id = next_turn_id();
        self.clear_explicit_cancel(conversation_id);
        let conv_scope = {
            let conv = self.get_or_create(conversation_id);
            conv.scope
        };
        if user_takeover {
            let in_ewe = self.is_workbench_in_ewe_scope();
            self.active_by_scope
                .set(conv_scope, conversation_id.to_string());
            if conv_scope != SessionScope::Ewe || in_ewe {
                self.active_conversation_id = conversation_id.to_string();
            }
        }
        let conv = self.get_or_create(conversation_id);
        if conv.title.is_empty() {
            conv.title = derive_title(&text);
        }
        conv.updated_at = next_update_seq();
        if let Some(pid) = project_id {
            conv.project_id = Some(pid);
        }
        if let Some(tag) = bot_tag {
            if conv.is_main_ewe_session() {
                conv.active_bot_tag = Some("ewe".to_string());
            } else {
                conv.active_bot_tag = Some(tag.trim_start_matches('@').to_string());
            }
        }
        if let Some(m) = model {
            conv.model = Some(m);
        }
        // 仅用户直接接管（回复）Spawned Thread 时重置其自动化深度为 0
        if user_takeover && matches!(conv.origin, ThreadOrigin::Spawned { .. }) {
            conv.orchestration_depth = 0;
        }
        if user_takeover {
            if let Some(ref mut lw) = conv.lone_wolf_state {
                lw.auto_handoff_chain_count = 0;
                if lw.phase == LoneWolfHandoffPhase::PausedForUser {
                    lw.phase = LoneWolfHandoffPhase::Working;
                    lw.pause_reason = None;
                }
            }
        }
        conv.awaiting_subagents_resume = false;
        conv.auto_resume_count = 0;
        conv.turn_state = Some(AgentTurnState::Running);
        conv.messages.push(ChatMessage {
            id: format!("msg-u-{}", conv.messages.len() + 1),
            role: MessageRole::User,
            level: None,
            content: text,
            thinking: None,
            thinking_duration_ms: None,
            bot_tag: conv.active_bot_tag.clone(),
            turn_id: Some(turn_id.clone()),
            steps: Vec::new(),
            attachments,
            model_provenance: None,
            invoked_skills,
            invoked_command,
            session_message: None,
            handoff_record: None,
        });
        conv.last_delta_msg_chars = None;
        if conv.execution_mode.is_lonewolf() {
            let start = conv
                .lone_wolf_state
                .as_ref()
                .map_or(0, |s| s.epoch_start_message_idx.min(conv.messages.len()));
            conv.context_tokens = estimate_epoch_tokens(&conv.messages[start..]);
        } else {
            conv.context_tokens = estimate_tokens(&conv.messages);
        }
        let cloned = conv.clone();
        self.save_to_disk();
        (turn_id, cloned)
    }

    pub fn push_system_notice(
        &mut self,
        conversation_id: &str,
        turn_id: Option<&str>,
        level: SystemNoticeLevel,
        text: &str,
    ) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        conv.messages.push(ChatMessage {
            id: format!("msg-s-{}", conv.messages.len() + 1),
            role: MessageRole::System,
            level: Some(level),
            content: text.to_string(),
            thinking: None,
            thinking_duration_ms: None,
            bot_tag: None,
            turn_id: turn_id.map(str::to_string),
            steps: Vec::new(),
            attachments: Vec::new(),
            model_provenance: None,
            invoked_skills: Vec::new(),
            invoked_command: None,
            session_message: None,
            handoff_record: None,
        });
        conv.last_delta_msg_chars = None;
        conv.context_tokens = estimate_tokens(&conv.messages);
        self.save_to_disk();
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
        let bot_tag = conv.active_bot_tag.clone();
        let prov = conv.last_model_provenance.clone();
        let appended_existing = conv.messages.last().is_some_and(|last| {
            last.role == MessageRole::Assistant && last.turn_id.as_deref() == Some(turn_id)
        });
        let delta_chars = delta.chars().count() as u64;
        if appended_existing {
            let idx = conv.messages.len() - 1;
            let prev_chars = match conv.last_delta_msg_chars {
                Some((i, c)) if i == idx => c,
                _ => conv.messages[idx].content.chars().count() as u64,
            };
            let att_chars = conv.messages[idx].estimate_attachments_chars();
            let old_tokens = ((prev_chars + att_chars) / 3).max(1);
            append_assistant_delta_in_messages(&mut conv.messages, turn_id, bot_tag, prov, delta);
            let new_chars = prev_chars + delta_chars;
            conv.last_delta_msg_chars = Some((idx, new_chars));
            let new_tokens = ((new_chars + att_chars) / 3).max(1);
            conv.context_tokens = conv
                .context_tokens
                .saturating_sub(old_tokens)
                .saturating_add(new_tokens);
        } else {
            append_assistant_delta_in_messages(&mut conv.messages, turn_id, bot_tag, prov, delta);
            if let Some(idx) = conv.messages.len().checked_sub(1) {
                conv.last_delta_msg_chars = Some((idx, delta_chars));
                conv.context_tokens = conv
                    .context_tokens
                    .saturating_add((delta_chars / 3).max(1));
            }
        }
        if !steps.is_empty()
            && let Some(last) = conv.messages.last_mut()
            && last.role == MessageRole::Assistant
            && last.turn_id.as_deref() == Some(turn_id)
        {
            last.steps.extend(steps);
        }
    }

    pub fn replace_assistant_text(&mut self, conversation_id: &str, turn_id: &str, text: &str) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        if let Some(last) = conv.messages.last_mut()
            && last.role == MessageRole::Assistant
            && last.turn_id.as_deref() == Some(turn_id)
        {
            last.content = text.to_string();
        } else {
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
                invoked_skills: Vec::new(),
            invoked_command: None,
            session_message: None,
            handoff_record: None,
            });
        }
        conv.last_delta_msg_chars = None;
        conv.context_tokens = estimate_tokens(&conv.messages);
    }

    pub fn append_assistant_thinking(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        chunk: &str,
        duration_ms: Option<u64>,
    ) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        let bot_tag = conv.active_bot_tag.clone();
        let prov = conv.last_model_provenance.clone();
        append_assistant_thinking_in_messages(
            &mut conv.messages,
            turn_id,
            bot_tag,
            prov,
            chunk,
            duration_ms,
        );
    }

    pub fn replace_assistant_thinking(&mut self, conversation_id: &str, turn_id: &str, text: &str) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        if let Some(last) = conv.messages.last_mut()
            && last.role == MessageRole::Assistant
            && last.turn_id.as_deref() == Some(turn_id)
            && last.content.trim().is_empty()
        {
            last.thinking = Some(text.to_string());
        } else {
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
                invoked_skills: Vec::new(),
            invoked_command: None,
            session_message: None,
            handoff_record: None,
            });
        }
    }

    pub fn set_thinking_duration(&mut self, conversation_id: &str, turn_id: &str, duration_ms: u64) {
        let Some(conv) = self.conversations.get_mut(conversation_id) else {
            return;
        };
        if let Some(last) = conv.messages.last_mut()
            && last.role == MessageRole::Assistant
            && last.turn_id.as_deref() == Some(turn_id)
            && last.thinking.is_some()
        {
            last.thinking_duration_ms = Some(duration_ms);
        }
    }

    pub fn set_session_models(
        &mut self,
        conversation_id: &str,
        current_model: Option<String>,
        available_models: Vec<AgentModelOption>,
    ) {
        let (machine_id, profile_id) = {
            let conv = self.get_or_create(conversation_id);
            if let Some(ref cur) = current_model
                && !cur.trim().is_empty()
            {
                conv.model = Some(cur.clone());
            }
            if !available_models.is_empty() {
                conv.available_models = available_models.clone();
            }
            (conv.machine_id.clone(), conv.profile_id.clone())
        };
        if let (Some(catalog), Some(prof)) = (self.model_catalog.as_ref(), profile_id.as_deref()) {
            let mut cat = catalog.lock().unwrap();
            if !available_models.is_empty() {
                cat.learn_session_models(machine_id.as_deref(), prof, &available_models);
            }
        }
        self.save_to_disk();
    }

    pub fn set_session_efforts(
        &mut self,
        conversation_id: &str,
        current_effort: Option<String>,
        available_efforts: Vec<AgentEffortOption>,
    ) {
        let (machine_id, profile_id) = {
            let conv = self.get_or_create(conversation_id);
            if let Some(ref cur) = current_effort
                && !cur.trim().is_empty()
            {
                conv.effort = Some(cur.clone());
            }
            if !available_efforts.is_empty() {
                conv.available_efforts = available_efforts.clone();
            }
            (conv.machine_id.clone(), conv.profile_id.clone())
        };
        if let (Some(catalog), Some(prof)) = (self.model_catalog.as_ref(), profile_id.as_deref())
            && !available_efforts.is_empty()
        {
            catalog.lock().unwrap().learn_session_efforts(
                machine_id.as_deref(),
                prof,
                &available_efforts,
            );
        }
        self.save_to_disk();
    }

    pub fn set_session_commands(
        &mut self,
        conversation_id: &str,
        available_commands: Vec<AgentCommandOption>,
    ) {
        if available_commands.is_empty() {
            return;
        }
        let (machine_id, profile_id, cwd) = {
            let conv = self.get_or_create(conversation_id);
            conv.available_commands = available_commands.clone();
            (
                conv.machine_id.clone(),
                conv.profile_id.clone(),
                conv.cwd.clone(),
            )
        };
        if let (Some(catalog), Some(prof)) = (self.command_catalog.as_ref(), profile_id.as_deref()) {
            catalog.lock().unwrap().learn_session_commands(
                machine_id.as_deref(),
                prof,
                cwd.as_deref(),
                &available_commands,
            );
        }
        self.save_to_disk();
    }

    pub fn set_turn_provenance(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        provenance: ResolvedModelProvenance,
    ) {
        let conv = self.get_or_create(conversation_id);
        conv.last_model_provenance = Some(provenance.clone());
        for msg in conv.messages.iter_mut().rev() {
            if msg.turn_id.as_deref() != Some(turn_id) {
                break;
            }
            if msg.role == MessageRole::Assistant {
                msg.model_provenance = Some(provenance.clone());
            }
        }
        self.save_to_disk();
    }

    pub fn update_model_selection(
        &mut self,
        conversation_id: &str,
        model_family: Option<Option<String>>,
        pinned_model: Option<Option<String>>,
        effort_override: Option<Option<String>>,
    ) -> Conversation {
        let conv = self.get_or_create(conversation_id);
        if let Some(fam) = model_family {
            let cleaned = fam
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            conv.model_family = cleaned.clone();
            if cleaned.is_some() {
                conv.pinned_model = None;
            }
        }
        if let Some(pin) = pinned_model {
            let cleaned = pin.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            conv.pinned_model = cleaned.clone();
            if cleaned.is_some() {
                conv.model = cleaned;
            }
        }
        if let Some(eff) = effort_override {
            let cleaned = eff.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            conv.effort_override = cleaned.clone();
            if cleaned.is_some() {
                conv.effort = cleaned;
            }
        }
        conv.updated_at = next_update_seq();
        let cloned = conv.clone();
        self.save_to_disk();
        cloned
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
            conv.permission_mode = mode;
        }
        if let Some(pid) = project_id {
            conv.project_id = pid;
        }
        if let Some(tag) = bot_tag {
            if conv.is_main_ewe_session() {
                conv.active_bot_tag = Some("ewe".to_string());
            } else {
                conv.active_bot_tag = tag
                    .map(|s| s.trim().trim_start_matches('@').to_string())
                    .filter(|s| !s.is_empty());
            }
        }
        if let Some(m) = model {
            conv.model = m;
        }
        if let Some(e) = effort {
            conv.effort = e;
        }
        if let Some(b) = branch {
            let trimmed = b.trim();
            if !trimmed.is_empty() {
                conv.branch = Some(trimmed.to_string());
            }
        }
        if let Some(mid) = machine_id {
            let changed = conv.machine_id != mid;
            conv.machine_id = mid;
            if changed {
                conv.available_models.clear();
                conv.available_efforts.clear();
                conv.available_commands.clear();
            }
        }
        if let Some(prof) = profile_id {
            let changed = conv.profile_id != prof;
            conv.profile_id = prof;
            if changed {
                conv.model = None;
                conv.pinned_model = None;
                conv.available_models.clear();
                conv.effort = None;
                conv.effort_override = None;
                conv.available_efforts.clear();
                conv.available_commands.clear();
            }
        }
        if let Some(dir) = cwd {
            conv.cwd = dir;
        }
        conv.updated_at = next_update_seq();
        let cloned = conv.clone();
        self.save_to_disk();
        cloned
    }

    pub fn set_session_scope(
        &mut self,
        conversation_id: &str,
        scope: SessionScope,
    ) -> Conversation {
        let conv = self.get_or_create(conversation_id);
        conv.scope = scope;
        conv.updated_at = next_update_seq();
        let cloned = conv.clone();
        self.save_to_disk();
        cloned
    }

    pub fn update_thread_fields(
        &mut self,
        conversation_id: &str,
        thread_type: Option<String>,
        capability_tags: Option<Vec<String>>,
        concluded: Option<bool>,
    ) -> Conversation {
        let state_dir = self.state_dir.clone();
        let conv = self.get_or_create(conversation_id);
        if let Some(tt) = thread_type.filter(|s| !s.trim().is_empty()) {
            conv.thread_type = tt.trim().to_string();
        }
        if let Some(tags) = capability_tags {
            conv.capability_tags = tags;
        }
        if let Some(done) = concluded {
            conv.concluded = done;
            if done {
                if let Some(ref sd) = state_dir {
                    cleanup_active_handoff_pointer(sd, conversation_id);
                }
                if let Some(ref mut lw) = conv.lone_wolf_state {
                    lw.pending_handoff_epoch = None;
                    if let Some(fb) = lw.workspace_fallback_file.take() {
                        cleanup_workspace_fallback_handoff(&fb);
                    }
                }
            }
        }
        conv.updated_at = next_update_seq();
        let cloned = conv.clone();
        self.save_to_disk();
        cloned
    }

    pub fn update_lone_wolf_policy(
        &mut self,
        conversation_id: &str,
        policy: Option<LoneWolfPolicy>,
    ) -> Conversation {
        let conv = self.get_or_create(conversation_id);
        conv.lone_wolf_policy = policy.map(LoneWolfPolicy::sanitized);
        conv.updated_at = next_update_seq();
        let cloned = conv.clone();
        self.save_to_disk();
        cloned
    }

    pub fn push_handoff_divider_message(
        &mut self,
        conversation_id: &str,
        record: HandoffRecord,
        next_epoch: u32,
    ) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        let status_label = match record.status {
            HandoffTaskStatus::InProgress => "自动续跑",
            HandoffTaskStatus::WaitingUser => "等待用户确认",
            HandoffTaskStatus::Completed => "任务已完成",
        };
        let text = format!(
            "Context Handoff · Epoch #{} → #{}（{} · {} · {} tokens / {} 轮）\n{}",
            record.epoch,
            next_epoch,
            record.trigger.human_label(),
            status_label,
            record.context_tokens_at_handoff,
            record.steps_at_handoff,
            record.summary
        );
        conv.messages.push(ChatMessage {
            id: format!("msg-handoff-{}-{}", record.epoch, conv.messages.len() + 1),
            role: MessageRole::System,
            level: Some(if record.fallback_generated {
                SystemNoticeLevel::Warning
            } else {
                SystemNoticeLevel::Info
            }),
            content: text,
            thinking: None,
            thinking_duration_ms: None,
            bot_tag: conv.active_bot_tag.clone(),
            turn_id: None,
            steps: Vec::new(),
            attachments: Vec::new(),
            model_provenance: None,
            invoked_skills: Vec::new(),
            invoked_command: None,
            session_message: None,
            handoff_record: Some(record),
        });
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
            if let Some(target) = scope
                && conv.scope != target
            {
                continue;
            }
            let ts = conv.updated_at;
            if let Some(since) = since_ms
                && ts > 0
                && ts < since
            {
                continue;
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
            let has_pending_subagent_perm = conv
                .subagent_runs
                .iter()
                .any(|r| !r.pending_permissions.is_empty());
            let is_problem = matches!(
                conv.turn_state,
                Some(
                    AgentTurnState::Failed
                        | AgentTurnState::WaitingPermission
                        | AgentTurnState::Interrupted
                        | AgentTurnState::Unknown
                )
            ) || !conv.pending_permissions.is_empty()
                || has_pending_subagent_perm;

            let title_display = if conv.title.is_empty() {
                "Untitled"
            } else {
                conv.title.as_str()
            };

            let (kind, summary) = if is_problem {
                let detail = if !conv.pending_permissions.is_empty()
                    || has_pending_subagent_perm
                    || conv.turn_state == Some(AgentTurnState::WaitingPermission)
                {
                    "waiting approval"
                } else if conv.turn_state == Some(AgentTurnState::Interrupted) {
                    "interrupted"
                } else if conv.turn_state == Some(AgentTurnState::Unknown) {
                    "unknown outcome"
                } else {
                    "failed"
                };
                ("problems", format!("#{} {} · {}", conv.id, detail, title_display))
            } else if conv.turn_state == Some(AgentTurnState::Completed) && has_diff {
                (
                    "landed",
                    format!(
                        "#{} +{} -{} · {}",
                        conv.id, conv.diff_added, conv.diff_removed, title_display
                    ),
                )
            } else {
                let suffix = match &conv.origin {
                    ThreadOrigin::Spawned {
                        parent_thread_id, ..
                    } => format!(" from #{parent_thread_id}"),
                    ThreadOrigin::Promoted {
                        parent_thread_id, ..
                    } => format!(" promoted from #{parent_thread_id}"),
                    ThreadOrigin::HandedOff {
                        source_thread_id, ..
                    } => format!(" handed off from #{source_thread_id}"),
                    ThreadOrigin::User => String::new(),
                };
                ("branches", format!("#{}{suffix} {}", conv.id, title_display))
            };

            if let Some(f) = filter
                && f != "all"
                && f != kind
            {
                continue;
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
                | AgentTurnState::Interrupted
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

    /// 全局广播载荷：每个 Thread 的 `subagent_runs` 均剥离 `transcript` 仅保留轻量 `SubagentRunSummary`。
    pub fn active_state_json(&self) -> Value {
        let active = self.active_conversation().to_broadcast_json();
        let sessions: Vec<Value> = self
            .sessions()
            .into_iter()
            .map(|c| c.to_broadcast_json())
            .collect();
        json!({
            "activeConversationId": self.active_conversation_id,
            "activeByScope": self.active_by_scope,
            "conversation": active,
            "sessions": sessions,
        })
    }

    pub fn sync_snapshot(&self, snapshots: &mut LiveSnapshotStore) {
        snapshots.publish(topics::AGENTS, self.active_state_json());
    }

    /// 离线预览（`--mock`）示例数据：包含 Thread、Project、Bot 与 Hosted/Embedded `SubagentRun` 示例。
    pub fn seed_showcase_session(&mut self, projects: &mut ProjectStore, bots: &mut BotStore) {
        if !self.conversations.is_empty() {
            return;
        }

        let proj_id = "proj-ewe-workspace".to_string();
        if projects.get(&proj_id).is_none() {
            projects.upsert(crate::project::Project {
                id: proj_id.clone(),
                name: "ewe".to_string(),
                description: "ewe personal agent workspace".to_string(),
                instructions: "# AGENTS.md\n\n- Keep UI colors strictly on theme() semantic tokens.\n- Verify UI changes with real diagnostics.".to_string(),
                machine_id: Some("local".to_string()),
                workspace_path: Some("/root/workspace/ewe".to_string()),
                default_bot_id: None,
                knowledge_refs: vec!["AGENTS.md".to_string()],
                metadata: json!({ "instructions_file": "AGENTS.md" }),
            });
        }

        if bots.list().is_empty() {
            let _ = bots.load_builtin_ewe();
            let _ = bots.load_builtin_coordinator();
            let _ = bots.load_builtin_lonewolf();
        }

        let now = next_update_seq();
        // 1. Chat 示例会话
        let chat_id = "session-chat-showcase".to_string();
        let mut chat_conv = Conversation::new(&chat_id);
        chat_conv.scope = SessionScope::Chat;
        chat_conv.thread_type = THREAD_TYPE_CHAT.to_string();
        chat_conv.title = "产品方案头脑风暴".to_string();
        chat_conv.updated_at = now.saturating_sub(30_000);
        chat_conv.model = Some("claude-sonnet".to_string());
        chat_conv.turn_state = Some(AgentTurnState::Completed);
        chat_conv.messages = vec![
            ChatMessage {
                id: "msg-chat-u-1".into(),
                role: MessageRole::User,
                level: None,
                content: "帮我整理一下 Chat 与 Code 双模式分离的核心价值。".into(),
                thinking: None,
                thinking_duration_ms: None,
                bot_tag: None,
                turn_id: Some("turn-mock-chat-1".into()),
                steps: Vec::new(),
                attachments: Vec::new(),
                model_provenance: None,
                invoked_skills: Vec::new(),
                invoked_command: None,
                session_message: None,
                handoff_record: None,
            },
            ChatMessage {
                id: "msg-chat-a-1".into(),
                role: MessageRole::Assistant,
                level: None,
                content: "核心价值在于让思考调研与软件工程各归其位：\n\n- **Chat 模式**：极简对话流 + Project / Memory / Artifact；\n- **Code 模式**：仓库锚定 + Diff / Terminal / Worktree 并发隔离；\n- **`pixelEwe` 伴随体**：随时唤起 `@ewe` 改进 ewe 自身而不打断主工作流。".into(),
                thinking: None,
                thinking_duration_ms: None,
                bot_tag: None,
                turn_id: Some("turn-mock-chat-1".into()),
                steps: Vec::new(),
                attachments: Vec::new(),
                model_provenance: None,
                invoked_skills: Vec::new(),
                invoked_command: None,
                session_message: None,
                handoff_record: None,
            },
        ];

        // 2. Code 示例会话（带 Project、Subagent 与 Diff）
        let conv_id = "session-showcase".to_string();
        let mut conv = Conversation::new(&conv_id);
        conv.scope = SessionScope::Code;
        conv.thread_type = THREAD_TYPE_PROJECT.to_string();
        conv.title = "搜索筛选栏改造".to_string();
        conv.updated_at = now;
        conv.project_id = Some(proj_id.clone());
        conv.cwd = Some("/root/workspace/ewe".to_string());
        conv.branch = Some("main".to_string());
        conv.model = Some("claude-sonnet".to_string());
        conv.effort = Some("high".to_string());
        conv.context_tokens = 24_800;
        conv.context_window = Some(200_000);
        conv.diff_added = 142;
        conv.diff_removed = 38;
        conv.turn_state = Some(AgentTurnState::Completed);
        conv.messages = vec![
            ChatMessage {
                id: "msg-u-1".into(),
                role: MessageRole::User,
                level: None,
                content: "帮我检查并优化搜索筛选栏的交互体验，同时把子代理进度展示在右侧面板。".into(),
                thinking: None,
                thinking_duration_ms: None,
                bot_tag: None,
                turn_id: Some("turn-mock-1".into()),
                steps: Vec::new(),
                attachments: Vec::new(),
                model_provenance: None,
                invoked_skills: Vec::new(),
            invoked_command: None,
            session_message: None,
            handoff_record: None,
            },
            ChatMessage {
                id: "msg-a-1".into(),
                role: MessageRole::Assistant,
                level: None,
                content: "已完成搜索筛选栏与右侧 `Subagents` 面板联动改造：\n\n1. 移除了旧顶栏与底栏，改为 40px 融合顶栏；\n2. 子代理过程收口至右侧 `workspace-side` 面板，并支持一键转为独立 Thread。".into(),
                thinking: Some("先派发 Explorer 侦察搜索框现状，再派发 Developer 完成改动。".into()),
                thinking_duration_ms: Some(1800),
                bot_tag: None,
                turn_id: Some("turn-mock-1".into()),
                steps: vec![
                    ToolStep {
                        id: Some("tc-exp-1".into()),
                        kind: "subagent".into(),
                        label: "Explorer".into(),
                        target: Some("定位搜索框与筛选状态管理".into()),
                        status: "done".into(),
                        duration_ms: Some(4200),
                        link: Some(StepLink::Subagent {
                            run_id: "run-mock-1".into(),
                        }),
                        ..Default::default()
                    },
                    ToolStep {
                        id: Some("tc-dev-1".into()),
                        kind: "subagent".into(),
                        label: "Developer".into(),
                        target: Some("实现筛选胶囊与键盘导航".into()),
                        status: "running".into(),
                        link: Some(StepLink::Subagent {
                            run_id: "run-mock-2".into(),
                        }),
                        ..Default::default()
                    },
                ],
                attachments: Vec::new(),
                model_provenance: None,
                invoked_skills: Vec::new(),
            invoked_command: None,
            session_message: None,
            handoff_record: None,
            },
        ];
        conv.subagent_runs = vec![
            SubagentRun {
                id: "run-mock-1".into(),
                parent_turn_id: "turn-mock-1".into(),
                parent_tool_call_id: Some("tc-exp-1".into()),
                title: "定位搜索框与筛选状态管理".into(),
                role_label: Some("Explorer".into()),
                cwd: Some("/root/workspace/ewe".into()),
                carrier: SubagentCarrier::Hosted {
                    backend_session_id: "mock-bs-1".into(),
                    active_turn_id: Some("mock-bt-1".into()),
                    projected_seq: 4,
                    active_channel: None,
                    history_incomplete: false,
                    profile_id: Some("claude".into()),
                    machine_id: Some("local".into()),
                    access: Some("read_only".into()),
                    background: false,
                },
                state: AgentTurnState::Completed,
                model_provenance: None,
                started_at: now.saturating_sub(15_000),
                finished_at: Some(now.saturating_sub(10_800)),
                error_message: None,
                summary: Some("已定位 `defaults/extensions/search/index.tsx` 与 `v1.workspace.mode` 状态绑定。".into()),
                usage: SubagentUsage {
                    input_tokens: 4200,
                    output_tokens: 680,
                    ..Default::default()
                },
                pending_permissions: Vec::new(),
                promoted_thread_id: None,
                transcript: vec![ChatMessage {
                    id: "sub-msg-1".into(),
                    role: MessageRole::Assistant,
                    level: None,
                    content: "检查了 `defaults/extensions/search/index.tsx`，发现筛选条件可以直接按 `v1.workspace.mode` 区分 Chat / Code。".into(),
                    thinking: None,
                    thinking_duration_ms: None,
                    bot_tag: None,
                    turn_id: Some("mock-bt-1".into()),
                    steps: Vec::new(),
                    attachments: Vec::new(),
                    model_provenance: None,
                    invoked_skills: Vec::new(),
            invoked_command: None,
            session_message: None,
            handoff_record: None,
                }],
            },
            SubagentRun {
                id: "run-mock-2".into(),
                parent_turn_id: "turn-mock-1".into(),
                parent_tool_call_id: Some("tc-dev-1".into()),
                title: "实现筛选胶囊与键盘导航".into(),
                role_label: Some("Developer".into()),
                cwd: Some("/root/workspace/ewe/.worktrees/search-bar".into()),
                carrier: SubagentCarrier::Hosted {
                    backend_session_id: "mock-bs-2".into(),
                    active_turn_id: Some("mock-bt-2".into()),
                    projected_seq: 2,
                    active_channel: None,
                    history_incomplete: false,
                    profile_id: Some("claude".into()),
                    machine_id: Some("local".into()),
                    access: Some("workspace".into()),
                    background: true,
                },
                state: AgentTurnState::Running,
                model_provenance: None,
                started_at: now.saturating_sub(8_000),
                finished_at: None,
                error_message: None,
                summary: None,
                usage: SubagentUsage {
                    input_tokens: 6100,
                    output_tokens: 1200,
                    diff_added: 84,
                    diff_removed: 19,
                    ..Default::default()
                },
                pending_permissions: Vec::new(),
                promoted_thread_id: None,
                transcript: vec![ChatMessage {
                    id: "sub-msg-2".into(),
                    role: MessageRole::Assistant,
                    level: None,
                    content: "正在 `defaults/extensions/search/index.tsx` 中更新键盘导航与结果高亮逻辑…".into(),
                    thinking: None,
                    thinking_duration_ms: None,
                    bot_tag: None,
                    turn_id: Some("mock-bt-2".into()),
                    steps: Vec::new(),
                    attachments: Vec::new(),
                    model_provenance: None,
                    invoked_skills: Vec::new(),
            invoked_command: None,
            session_message: None,
            handoff_record: None,
                }],
            },
        ];

        // 3. @ewe 正交元层示例 Thread（供 pixelEwe L1 / L2 验收）
        let mut ewe_conv = Conversation::new("session-ewe-showcase");
        ewe_conv.scope = SessionScope::Ewe;
        ewe_conv.thread_type = "ewe".to_string();
        ewe_conv.active_bot_tag = Some("ewe".to_string());
        ewe_conv.title = "@ewe 工作台规划".to_string();
        ewe_conv.updated_at = now.saturating_sub(60_000);
        ewe_conv.turn_state = Some(AgentTurnState::Completed);
        ewe_conv.messages = vec![ChatMessage {
            id: "msg-ewe-1".into(),
            role: MessageRole::Assistant,
            level: None,
            content: "我是 `@ewe` 协调者。告诉我你想改进工作台的哪一部分，我会为你分诊或派发独立的 `@coordinator` Thread。".into(),
            thinking: None,
            thinking_duration_ms: None,
            bot_tag: Some("ewe".into()),
            turn_id: Some("turn-ewe-1".into()),
            steps: Vec::new(),
            attachments: Vec::new(),
            model_provenance: None,
            invoked_skills: Vec::new(),
            invoked_command: None,
            session_message: None,
            handoff_record: None,
        }];

        self.conversations.insert(chat_id.clone(), chat_conv);
        self.conversations.insert(conv_id.clone(), conv);
        self.conversations
            .insert(ewe_conv.id.clone(), ewe_conv.clone());
        self.active_by_scope = ActiveConversationsByScope {
            chat: chat_id.clone(),
            code: conv_id.clone(),
            ewe: ewe_conv.id,
        };
        self.active_conversation_id = chat_id;
        self.rebuild_backend_routes();
    }
}

// ─── 内部共享消息拼接与工具函数 ─────────────────────────────────────────────

pub(crate) fn upsert_tool_step_in_messages(
    messages: &mut Vec<ChatMessage>,
    turn_id: &str,
    bot_tag: Option<String>,
    model_provenance: Option<ResolvedModelProvenance>,
    mut step: ToolStep,
    now: u64,
) {
    if let Some(ref sid) = step.id {
        for msg in messages.iter_mut().rev() {
            if msg.turn_id.as_deref() != Some(turn_id) {
                break;
            }
            if msg.role == MessageRole::Assistant
                && let Some(existing) = msg
                    .steps
                    .iter_mut()
                    .find(|s| s.id.as_deref() == Some(sid.as_str()))
            {
                if step.started_at.is_none() {
                    step.started_at = existing.started_at;
                }
                if step.duration_ms.is_none() && !step.status.eq_ignore_ascii_case("running")
                    && let Some(started) = step.started_at
                {
                    step.duration_ms = Some(now.saturating_sub(started));
                }
                if step.substeps.is_empty() && !existing.substeps.is_empty() {
                    step.substeps = existing.substeps.clone();
                }
                if step.link.is_none() {
                    step.link = existing.link.clone();
                }
                if step.output.is_none() {
                    step.output = existing.output.clone();
                }
                *existing = step;
                return;
            }
        }
    }
    if let Some(last) = messages.last_mut()
        && last.role == MessageRole::Assistant
        && last.turn_id.as_deref() == Some(turn_id)
        && last.content.trim().is_empty()
    {
        last.steps.push(step);
        return;
    }
    messages.push(ChatMessage {
        id: format!("msg-a-{}", messages.len() + 1),
        role: MessageRole::Assistant,
        level: None,
        content: String::new(),
        thinking: None,
        thinking_duration_ms: None,
        bot_tag,
        turn_id: Some(turn_id.to_string()),
        steps: vec![step],
        attachments: Vec::new(),
        model_provenance,
        invoked_skills: Vec::new(),
        invoked_command: None,
        session_message: None,
        handoff_record: None,
    });
}

pub(crate) fn append_assistant_delta_in_messages(
    messages: &mut Vec<ChatMessage>,
    turn_id: &str,
    bot_tag: Option<String>,
    model_provenance: Option<ResolvedModelProvenance>,
    delta: &str,
) {
    if let Some(last) = messages.last_mut()
        && last.role == MessageRole::Assistant
        && last.turn_id.as_deref() == Some(turn_id)
    {
        last.content.push_str(delta);
        return;
    }
    messages.push(ChatMessage {
        id: format!("msg-a-{}", messages.len() + 1),
        role: MessageRole::Assistant,
        level: None,
        content: delta.to_string(),
        thinking: None,
        thinking_duration_ms: None,
        bot_tag,
        turn_id: Some(turn_id.to_string()),
        steps: Vec::new(),
        attachments: Vec::new(),
        model_provenance,
        invoked_skills: Vec::new(),
        invoked_command: None,
        session_message: None,
        handoff_record: None,
    });
}

pub(crate) fn append_assistant_thinking_in_messages(
    messages: &mut Vec<ChatMessage>,
    turn_id: &str,
    bot_tag: Option<String>,
    model_provenance: Option<ResolvedModelProvenance>,
    chunk: &str,
    duration_ms: Option<u64>,
) {
    if let Some(last) = messages.last_mut()
        && last.role == MessageRole::Assistant
        && last.turn_id.as_deref() == Some(turn_id)
        && last.content.trim().is_empty()
    {
        last.thinking.get_or_insert_with(String::new).push_str(chunk);
        if let Some(d) = duration_ms {
            last.thinking_duration_ms = Some(d);
        }
        return;
    }
    messages.push(ChatMessage {
        id: format!("msg-a-{}", messages.len() + 1),
        role: MessageRole::Assistant,
        level: None,
        content: String::new(),
        thinking: Some(chunk.to_string()),
        thinking_duration_ms: duration_ms,
        bot_tag,
        turn_id: Some(turn_id.to_string()),
        steps: Vec::new(),
        attachments: Vec::new(),
        model_provenance,
        invoked_skills: Vec::new(),
        invoked_command: None,
        session_message: None,
        handoff_record: None,
    });
}

pub(crate) fn turn_state_to_step_status(state: AgentTurnState) -> &'static str {
    match state {
        AgentTurnState::Running | AgentTurnState::Idle => "running",
        AgentTurnState::WaitingPermission => "blocked",
        AgentTurnState::Completed => "done",
        AgentTurnState::Cancelled => "cancelled",
        AgentTurnState::Interrupted | AgentTurnState::Failed | AgentTurnState::Unknown => "failed",
    }
}

pub(crate) fn truncate_resume_excerpt(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let mut chars = trimmed.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn write_snapshot_serialized(
    io_lock: &Mutex<u64>,
    seq: u64,
    path: &Path,
    items: &[Conversation],
) {
    let mut last_written = io_lock.lock().unwrap();
    if seq <= *last_written {
        return;
    }
    write_conversations_snapshot(path, items);
    *last_written = seq;
}

pub(crate) fn write_conversations_snapshot(path: &Path, items: &[Conversation]) {
    let file = ConversationsFileV2 {
        schema_version: CONVERSATIONS_SCHEMA_VERSION,
        conversations: items.to_vec(),
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&file)
        && let Err(err) = write_atomic(path, &bytes)
    {
        log::warn!("落盘历史会话文件 {} 失败: {err}", path.display());
    }
}

fn backup_legacy_conversations(path: &Path, old_version: Option<u32>) -> Option<PathBuf> {
    let filename = match old_version {
        Some(v) => format!("conversations.v{v}.bak.json"),
        None => "conversations.v1.bak.json".to_string(),
    };
    let backup = path.with_file_name(filename);
    if std::fs::rename(path, &backup).is_ok() {
        return Some(backup);
    }
    backup_corrupt_file(path)
}
