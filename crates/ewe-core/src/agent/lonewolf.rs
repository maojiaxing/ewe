//! `@lonewolf` 独狼模式领域模型、双阈值严格监测、交接单落盘校验与清理生命周期。
//!
//! 关键不变量：
//! - 上下文触发严格按 `policy.max_context_tokens`（默认 200,000）判定，不做小窗口比例降档；
//! - 轮次触发按当前 Epoch 内的 Assistant 推理输出段与独立 `tool_call_id` 精确累计，默认 50 轮；
//! - 双熔断：连续自动交接最多 5 次 + 连续两次无进展（`workspace_diff_hash` 与首条待办均无变化）暂停等用户；
//! - 默认落盘 `<state_dir>/handoffs/<conversation_id>/`（零污染 Git），仅远端/无 MCP 时降级到 `.ewe/handoffs/` 并在完结时立刻删净。

use super::{ChatMessage, Conversation, MessageRole, validate_conversation_id};
use crate::copy_store::write_atomic;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_LONEWOLF_MAX_CONTEXT_TOKENS: u64 = 200_000;
pub const DEFAULT_LONEWOLF_MAX_TURNS_PER_EPOCH: u32 = 50;
pub const DEFAULT_LONEWOLF_STEER_GRACE_STEPS: u32 = 6;
pub const DEFAULT_LONEWOLF_MAX_AUTO_HANDOFFS_PER_RUN: u8 = 5;
pub const DEFAULT_LONEWOLF_MAX_RETAINED_EPOCHS: usize = 10;
pub const DEFAULT_LONEWOLF_CONCLUDED_RETENTION_DAYS: u64 = 30;
pub const MAX_HANDOFF_MARKDOWN_BYTES: usize = 64 * 1024;
pub const MAX_HANDOFF_SUMMARY_CHARS: usize = 500;

fn default_lw_max_context_tokens() -> u64 {
    DEFAULT_LONEWOLF_MAX_CONTEXT_TOKENS
}

fn default_lw_max_turns() -> u32 {
    DEFAULT_LONEWOLF_MAX_TURNS_PER_EPOCH
}

fn default_lw_steer_grace_steps() -> u32 {
    DEFAULT_LONEWOLF_STEER_GRACE_STEPS
}

fn default_lw_max_auto_handoffs() -> u8 {
    DEFAULT_LONEWOLF_MAX_AUTO_HANDOFFS_PER_RUN
}

fn default_lw_max_retained_epochs() -> usize {
    DEFAULT_LONEWOLF_MAX_RETAINED_EPOCHS
}

/// 会话执行模式（`@lonewolf` 与 `@coordinator` 平级；任意自定义 Bot 可通过 `execution_mode: lonewolf` 复用本引擎）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentExecutionMode {
    #[default]
    Standard,
    #[serde(rename = "lonewolf", alias = "lone_wolf", alias = "lone-wolf")]
    LoneWolf,
}

impl AgentExecutionMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "standard" | "orchestrated" => Some(Self::Standard),
            "lonewolf" | "lone_wolf" | "lone-wolf" => Some(Self::LoneWolf),
            _ => None,
        }
    }

    pub fn is_lonewolf(self) -> bool {
        matches!(self, Self::LoneWolf)
    }

    pub fn is_standard(&self) -> bool {
        matches!(self, Self::Standard)
    }
}

/// 独狼模式双阈值与安全阀配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoneWolfPolicy {
    /// 上下文严格触发上限（默认 200,000 tokens）
    #[serde(default = "default_lw_max_context_tokens", alias = "max_context_tokens")]
    pub max_context_tokens: u64,
    /// 单周期最大轮次（含 assistant 推理输出段 + 独立工具调用，默认 50 轮）
    #[serde(default = "default_lw_max_turns", alias = "max_turns_per_epoch")]
    pub max_turns_per_epoch: u32,
    /// Mid-turn steer 软提醒后允许收尾的最大宽限步数（默认 6 步）
    #[serde(default = "default_lw_steer_grace_steps", alias = "steer_grace_steps")]
    pub steer_grace_steps: u32,
    /// 单次用户指令触发的连续自动 Handoff 上限（默认 5 次）
    #[serde(
        default = "default_lw_max_auto_handoffs",
        alias = "max_auto_handoffs_per_run"
    )]
    pub max_auto_handoffs_per_run: u8,
    /// 单会话保留的历史 handoff-epoch 归档上限（默认 10 份）
    #[serde(
        default = "default_lw_max_retained_epochs",
        alias = "max_retained_epochs"
    )]
    pub max_retained_epochs: usize,
}

impl Default for LoneWolfPolicy {
    fn default() -> Self {
        Self {
            max_context_tokens: DEFAULT_LONEWOLF_MAX_CONTEXT_TOKENS,
            max_turns_per_epoch: DEFAULT_LONEWOLF_MAX_TURNS_PER_EPOCH,
            steer_grace_steps: DEFAULT_LONEWOLF_STEER_GRACE_STEPS,
            max_auto_handoffs_per_run: DEFAULT_LONEWOLF_MAX_AUTO_HANDOFFS_PER_RUN,
            max_retained_epochs: DEFAULT_LONEWOLF_MAX_RETAINED_EPOCHS,
        }
    }
}

impl LoneWolfPolicy {
    pub fn sanitized(mut self) -> Self {
        if self.max_context_tokens == 0 {
            self.max_context_tokens = DEFAULT_LONEWOLF_MAX_CONTEXT_TOKENS;
        }
        if self.max_turns_per_epoch == 0 {
            self.max_turns_per_epoch = DEFAULT_LONEWOLF_MAX_TURNS_PER_EPOCH;
        }
        if self.steer_grace_steps == 0 {
            self.steer_grace_steps = DEFAULT_LONEWOLF_STEER_GRACE_STEPS;
        }
        if self.max_auto_handoffs_per_run == 0 {
            self.max_auto_handoffs_per_run = DEFAULT_LONEWOLF_MAX_AUTO_HANDOFFS_PER_RUN;
        }
        if self.max_retained_epochs == 0 {
            self.max_retained_epochs = DEFAULT_LONEWOLF_MAX_RETAINED_EPOCHS;
        }
        self
    }
}

/// 独狼 Handoff 状态机阶段。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoneWolfHandoffPhase {
    /// 正常执行中
    #[default]
    Working,
    /// 已在单 Turn 中途下发 steer 软收尾指令，等待 `handoff_commit` 或回合结束
    HandoffRequested,
    /// 已启动专用交接轮，强制编写 `handoff.md`
    HandoffWriting,
    /// 正在关闭旧 backend_session 并开启新 backend_session
    Rotating,
    /// 新 Session 已就绪，正在自动发起续跑 `turn_start`
    Resuming,
    /// 已完成换底（或应急兜底），因 `waiting_user` / `completed` / 熔断暂停等用户确认
    PausedForUser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffTrigger {
    ContextLimit,
    TurnLimit,
    Manual,
}

impl HandoffTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ContextLimit => "context_limit",
            Self::TurnLimit => "turn_limit",
            Self::Manual => "manual",
        }
    }

    pub fn human_label(self) -> &'static str {
        match self {
            Self::ContextLimit => "上下文达到 200k tokens 上限",
            Self::TurnLimit => "对话轮次达到 50 轮上限",
            Self::Manual => "手动触发交接",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffTaskStatus {
    InProgress,
    WaitingUser,
    Completed,
}

impl HandoffTaskStatus {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "in_progress" | "in-progress" | "inprogress" => Some(Self::InProgress),
            "waiting_user" | "waiting-user" | "waiting" => Some(Self::WaitingUser),
            "completed" | "done" => Some(Self::Completed),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::WaitingUser => "waiting_user",
            Self::Completed => "completed",
        }
    }
}

/// 单次交接审计摘要（随 `v1.agent.changed` 轻量化广播，不含完整 markdown 正文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffRecord {
    pub epoch: u32,
    pub trigger: HandoffTrigger,
    pub status: HandoffTaskStatus,
    pub context_tokens_at_handoff: u64,
    pub steps_at_handoff: u32,
    pub summary: String,
    pub file_name: String,
    #[serde(default)]
    pub fallback_generated: bool,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_diff_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_next_step: Option<String>,
}

/// 独狼模式运行时状态（挂在 `Conversation` 上持久化）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoneWolfState {
    #[serde(default = "default_epoch_one")]
    pub epoch: u32,
    #[serde(default)]
    pub phase: LoneWolfHandoffPhase,
    #[serde(default)]
    pub steps_in_epoch: u32,
    #[serde(default)]
    pub steps_since_handoff_req: u32,
    #[serde(default)]
    pub auto_handoff_chain_count: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_trigger: Option<HandoffTrigger>,
    /// 本周期已经通过 `handoff_commit` 提交落盘的 Epoch 编号（用于识别交接是否已完成）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_epoch: Option<u32>,
    /// 待加载的交接单 Epoch（新周期跑通首个有效事件后置 `None`，防重复注入且保崩溃安全）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_handoff_epoch: Option<u32>,
    /// 无 MCP 降级路径下记录的工作区临时文件路径，便于任务完结或删除会话时立刻删净
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_fallback_file: Option<String>,
    /// 处于 `PausedForUser` 时的具体原因说明（供 UI 熔断/应急卡片展示）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    #[serde(default)]
    pub epoch_start_message_idx: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<HandoffRecord>,
    /// 仅驻留内存：当前周期已计数的独立 `tool_call_id`（重启可从当前周期 messages 恢复）
    #[serde(skip)]
    pub seen_tool_call_ids: HashSet<String>,
    /// 仅驻留内存：当前推理段是否已对 assistant 文本输出计过 1 轮
    #[serde(skip)]
    pub assistant_segment_counted: bool,
    /// 仅驻留内存：当前 `HandoffWriting` 轮次开始时间戳（毫秒，用于降级文件 mtime 校验）
    #[serde(skip)]
    pub handoff_started_at_ms: Option<u64>,
}

fn default_epoch_one() -> u32 {
    1
}

impl Default for LoneWolfState {
    fn default() -> Self {
        Self {
            epoch: 1,
            phase: LoneWolfHandoffPhase::Working,
            steps_in_epoch: 0,
            steps_since_handoff_req: 0,
            auto_handoff_chain_count: 0,
            pending_trigger: None,
            committed_epoch: None,
            pending_handoff_epoch: None,
            workspace_fallback_file: None,
            pause_reason: None,
            epoch_start_message_idx: 0,
            history: Vec::new(),
            seen_tool_call_ids: HashSet::new(),
            assistant_segment_counted: false,
            handoff_started_at_ms: None,
        }
    }
}

impl LoneWolfState {
    pub fn latest_record(&self) -> Option<&HandoffRecord> {
        self.history.last()
    }

    pub fn record_for_epoch(&self, epoch: u32) -> Option<&HandoffRecord> {
        self.history.iter().rev().find(|r| r.epoch == epoch)
    }

    /// 启动恢复时根据当前周期的消息重建 `seen_tool_call_ids`，避免重启后同一 `tool_call_id` 重复计数。
    pub fn rebuild_seen_tool_ids(&mut self, messages: &[ChatMessage]) {
        self.seen_tool_call_ids.clear();
        let start = self.epoch_start_message_idx.min(messages.len());
        let mut reconstructed_steps: u32 = 0;
        for msg in &messages[start..] {
            if msg.role == MessageRole::Assistant {
                if !msg.content.trim().is_empty() {
                    reconstructed_steps = reconstructed_steps.saturating_add(1);
                }
                for step in &msg.steps {
                    if let Some(ref id) = step.id
                        && !id.trim().is_empty()
                    {
                        if self.seen_tool_call_ids.insert(id.clone()) {
                            reconstructed_steps = reconstructed_steps.saturating_add(1);
                        }
                    } else {
                        reconstructed_steps = reconstructed_steps.saturating_add(1);
                    }
                }
            }
        }
        if self.steps_in_epoch < reconstructed_steps {
            self.steps_in_epoch = reconstructed_steps;
        }
    }
}

/// 估算当前 Epoch 内消息与工具输入输出的 Token 数（仅在后端从未上报 usage 时兜底）。
pub fn estimate_epoch_tokens(messages: &[ChatMessage]) -> u64 {
    messages
        .iter()
        .map(|m| {
            let mut chars = m.content.chars().count() as u64 + m.estimate_attachments_chars();
            for step in &m.steps {
                if let Some(ref cmd) = step.command {
                    chars = chars.saturating_add(cmd.chars().count() as u64);
                }
                if let Some(ref out) = step.output {
                    chars = chars.saturating_add(out.chars().count() as u64);
                }
            }
            (chars / 3).max(1)
        })
        .sum()
}

/// 计算当前周期有效上下文 Token 数（严格统一跨后端口径）。
pub fn effective_context_tokens(conv: &Conversation) -> u64 {
    let reported_sum = conv
        .input_tokens
        .saturating_add(conv.cache_read_tokens)
        .saturating_add(conv.cache_write_tokens);
    let reported = conv.context_tokens.max(reported_sum);
    if reported > 0 {
        return reported;
    }
    let start = conv
        .lone_wolf_state
        .as_ref()
        .map_or(0, |s| s.epoch_start_message_idx.min(conv.messages.len()));
    estimate_epoch_tokens(&conv.messages[start..])
}

/// 检查独狼会话是否命中双阈值（严格按 `max_context_tokens` [200k] 或 `max_turns_per_epoch` [50] 触发）。
pub fn check_lonewolf_threshold(conv: &Conversation) -> Option<HandoffTrigger> {
    if !conv.execution_mode.is_lonewolf() {
        return None;
    }
    let state = conv.lone_wolf_state.as_ref()?;
    if state.phase != LoneWolfHandoffPhase::Working {
        return None;
    }
    let policy = conv.effective_lone_wolf_policy();
    if effective_context_tokens(conv) >= policy.max_context_tokens {
        return Some(HandoffTrigger::ContextLimit);
    }
    if state.steps_in_epoch >= policy.max_turns_per_epoch {
        return Some(HandoffTrigger::TurnLimit);
    }
    None
}

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn handoff_epoch_file_name(epoch: u32) -> String {
    format!("handoff-epoch-{epoch:03}.md")
}

pub fn handoff_dir(state_dir: &Path, conversation_id: &str) -> Result<PathBuf> {
    validate_conversation_id(conversation_id)?;
    Ok(state_dir.join("handoffs").join(conversation_id))
}

/// 校验 `handoff_commit` 提交参数（status / summary / markdown）。
pub fn validate_handoff_payload(
    status_raw: &str,
    summary_raw: &str,
    markdown_raw: &str,
) -> Result<(HandoffTaskStatus, String, String)> {
    let status = HandoffTaskStatus::parse(status_raw).ok_or_else(|| {
        anyhow::anyhow!(
            "无效的 status `{status_raw}`，必须为 in_progress / waiting_user / completed"
        )
    })?;
    let summary = summary_raw.trim();
    if summary.is_empty() {
        bail!("summary 不能为空（请用 1–3 句话概括交接要点）");
    }
    let summary: String = summary.chars().take(MAX_HANDOFF_SUMMARY_CHARS).collect();
    let markdown = markdown_raw.trim();
    if markdown.is_empty() {
        bail!("markdown 不能为空");
    }
    if markdown.len() > MAX_HANDOFF_MARKDOWN_BYTES {
        bail!(
            "markdown 长度 ({} bytes) 超过上限 ({} bytes)，请精简并移除无关原始日志",
            markdown.len(),
            MAX_HANDOFF_MARKDOWN_BYTES
        );
    }
    // 至少包含一个二级标题与明确的任务/进展内容，避免交接单过于空洞
    if !markdown.contains("## ") && !markdown.contains("# ") {
        bail!("markdown 缺少章节标题（请按标准 5 节格式编写：目标与约束 / 已完成进展 / 工作区现场 / 未完成清单 / 风险与注意事项）");
    }
    Ok((status, summary, markdown.to_string()))
}

/// 剥离模型可能自带的前置 frontmatter，并由宿主统一写入规范化 YAML frontmatter。
pub fn normalize_handoff_markdown(
    epoch: u32,
    status: HandoffTaskStatus,
    trigger: HandoffTrigger,
    ctx_tokens: u64,
    steps: u32,
    created_at_ms: u64,
    raw_markdown: &str,
) -> String {
    let normalized = raw_markdown.replace("\r\n", "\n");
    let body = strip_frontmatter(&normalized).trim();
    format!(
        "---\n\
epoch: {epoch}\n\
status: {}\n\
trigger: {}\n\
context_tokens: {ctx_tokens}\n\
steps: {steps}\n\
created_at_ms: {created_at_ms}\n\
---\n\n\
{body}\n",
        status.as_str(),
        trigger.as_str()
    )
}

fn strip_frontmatter(input: &str) -> &str {
    let Some(rest) = input.strip_prefix("---\n") else {
        return input;
    };
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        if line.trim() == "---" {
            return &rest[offset + line.len()..];
        }
        offset += line.len();
    }
    input
}

/// 提取 `handoff.md` 中第 4 节（或全文首个）未勾选 `- [ ] ...` 待办并归一化，用于无进展检测。
pub fn extract_first_next_step(markdown: &str) -> Option<String> {
    let normalized = markdown.replace("\r\n", "\n");
    let mut in_next_section = false;
    let mut fallback_first: Option<String> = None;

    for raw_line in normalized.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("## ") {
            let lower = trimmed.to_ascii_lowercase();
            in_next_section = trimmed.contains("未完成")
                || lower.contains("next")
                || lower.contains("remaining")
                || lower.contains("todo");
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- [ ]")
            .or_else(|| trimmed.strip_prefix("* [ ]"))
        {
            let clean = normalize_step_fingerprint(rest);
            if clean.is_empty() {
                continue;
            }
            if in_next_section {
                return Some(clean);
            }
            if fallback_first.is_none() {
                fallback_first = Some(clean);
            }
        }
    }
    fallback_first
}

fn normalize_step_fingerprint(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|c: char| matches!(c, '.' | '。' | ';' | '；' | ',' | '，' | ':' | '：'))
        .to_lowercase()
}

/// 计算工作区 `git status --porcelain` + `git diff` 的 BLAKE3 哈希（非 Git 目录返回 `None`）。
pub fn compute_workspace_diff_hash(cwd: Option<&str>) -> Option<String> {
    let dir = cwd.map(str::trim).filter(|s| !s.is_empty())?;
    let path = Path::new(dir);
    if !path.is_dir() {
        return None;
    }
    let status_out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(path)
        .output()
        .ok()?;
    if !status_out.status.success() {
        return None;
    }
    let diff_out = Command::new("git")
        .args(["diff", "--no-ext-diff"])
        .current_dir(path)
        .output()
        .ok()?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&status_out.stdout);
    hasher.update(b"\n---DIFF---\n");
    if diff_out.status.success() {
        hasher.update(&diff_out.stdout);
    }
    Some(hasher.finalize().to_hex().to_string())
}

/// 判定连续两次交接是否停滞（`git diff` 与首条待办均无变化；非 Git 目录则仅比较首条待办）。
pub fn is_stagnant_handoff(prev: &HandoffRecord, cur: &HandoffRecord) -> bool {
    let same_step = match (
        prev.first_next_step.as_deref(),
        cur.first_next_step.as_deref(),
    ) {
        (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => a == b,
        _ => false,
    };
    if !same_step {
        return false;
    }
    match (
        prev.workspace_diff_hash.as_deref(),
        cur.workspace_diff_hash.as_deref(),
    ) {
        (Some(a), Some(b)) => a == b,
        (None, None) => true,
        _ => false,
    }
}

/// 原子写入 `handoff-epoch-NNN.md`（不可变归档）与 `handoff.md`（最新指针），并按滑动窗口淘汰旧归档。
pub fn write_handoff_files(
    state_dir: &Path,
    conversation_id: &str,
    epoch: u32,
    content: &str,
    max_retained: usize,
) -> Result<String> {
    let dir = handoff_dir(state_dir, conversation_id)?;
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("创建 handoff 目录失败: {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }

    let file_name = handoff_epoch_file_name(epoch);
    let epoch_path = dir.join(&file_name);
    let latest_path = dir.join("handoff.md");
    write_atomic(&epoch_path, content.as_bytes())
        .with_context(|| format!("写入归档交接单失败: {}", epoch_path.display()))?;
    write_atomic(&latest_path, content.as_bytes())
        .with_context(|| format!("写入最新交接单失败: {}", latest_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&epoch_path, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::set_permissions(&latest_path, std::fs::Permissions::from_mode(0o600));
    }

    prune_old_handoff_epochs(&dir, max_retained.max(1));
    Ok(file_name)
}

fn prune_old_handoff_epochs(dir: &Path, max_retained: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut epoch_files: Vec<(u32, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_str()?;
            let num = s
                .strip_prefix("handoff-epoch-")?
                .strip_suffix(".md")?
                .parse::<u32>()
                .ok()?;
            Some((num, e.path()))
        })
        .collect();
    if epoch_files.len() <= max_retained {
        return;
    }
    epoch_files.sort_by_key(|(num, _)| *num);
    let remove_count = epoch_files.len() - max_retained;
    for (_, path) in epoch_files.into_iter().take(remove_count) {
        let _ = std::fs::remove_file(path);
    }
}

/// 读取指定 Epoch（或最新）的 `handoff.md` 全文，返回 `(epoch, file_name, path, content)`。
pub fn read_handoff_file(
    state_dir: &Path,
    conversation_id: &str,
    epoch: Option<u32>,
) -> Result<(u32, String, PathBuf, String)> {
    let dir = handoff_dir(state_dir, conversation_id)?;
    if let Some(ep) = epoch {
        let fname = handoff_epoch_file_name(ep);
        let path = dir.join(&fname);
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("读取交接单失败: {}", path.display()))?;
        return Ok((ep, fname, path, content));
    }
    let latest_path = dir.join("handoff.md");
    if latest_path.is_file() {
        let content = std::fs::read_to_string(&latest_path)
            .with_context(|| format!("读取最新交接单失败: {}", latest_path.display()))?;
        let parsed_epoch = parse_frontmatter_u32(&content, "epoch").unwrap_or(1);
        return Ok((parsed_epoch, "handoff.md".to_string(), latest_path, content));
    }
    // 回退读编号最大的归档文件
    let mut latest_ep: Option<(u32, String, PathBuf)> = None;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let name = e.file_name();
            let Some(s) = name.to_str() else {
                continue;
            };
            let Some(num) = s
                .strip_prefix("handoff-epoch-")
                .and_then(|r| r.strip_suffix(".md"))
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if latest_ep.as_ref().is_none_or(|(cur, _, _)| num > *cur) {
                latest_ep = Some((num, s.to_string(), e.path()));
            }
        }
    }
    let (ep, fname, path) = latest_ep
        .with_context(|| format!("会话 {conversation_id} 尚无任何 handoff.md 归档"))?;
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("读取交接单失败: {}", path.display()))?;
    Ok((ep, fname, path, content))
}

fn parse_frontmatter_u32(content: &str, key: &str) -> Option<u32> {
    let normalized = content.replace("\r\n", "\n");
    let rest = normalized.strip_prefix("---\n")?;
    for line in rest.lines() {
        if line.trim() == "---" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim() == key
        {
            return v.trim().parse::<u32>().ok();
        }
    }
    None
}

/// 解析无 MCP 降级写入的交接文件（提取 frontmatter `status` 与摘要）。
pub fn parse_fallback_handoff_file(content: &str) -> (HandoffTaskStatus, String) {
    let normalized = content.replace("\r\n", "\n");
    let mut status = HandoffTaskStatus::InProgress;
    if let Some(rest) = normalized.strip_prefix("---\n") {
        for line in rest.lines() {
            if line.trim() == "---" {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("status")
                && let Some(parsed) = HandoffTaskStatus::parse(v)
            {
                status = parsed;
            }
        }
    }
    let body = strip_frontmatter(&normalized);
    let summary = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.trim_start_matches(['-', '*', ' ']))
        .unwrap_or("Workspace fallback handoff")
        .chars()
        .take(240)
        .collect();
    (status, summary)
}

/// 删除活跃指针 `handoff.md`（保留 `handoff-epoch-*.md` 供侧栏复盘）。
pub fn cleanup_active_handoff_pointer(state_dir: &Path, conversation_id: &str) {
    if let Ok(dir) = handoff_dir(state_dir, conversation_id) {
        let _ = std::fs::remove_file(dir.join("handoff.md"));
    }
}

/// 删除整个会话的私有 handoff 目录（在 `v1.agent.delete` / `forget_conversation` 调用）。
pub fn cleanup_conversation_handoffs(state_dir: &Path, conversation_id: &str) {
    if let Ok(dir) = handoff_dir(state_dir, conversation_id) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// 为无 MCP 降级路径计算 `.ewe/handoffs/<conv_id>/handoff.md` 并尝试写入 `.git/info/exclude`。
pub fn prepare_workspace_fallback_handoff_path(
    cwd: &str,
    conversation_id: &str,
) -> Result<PathBuf> {
    validate_conversation_id(conversation_id)?;
    let root = Path::new(cwd);
    let dir = root.join(".ewe").join("handoffs").join(conversation_id);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("创建工作区降级 handoff 目录失败: {}", dir.display()))?;
    ensure_git_info_exclude_handoffs(root);
    Ok(dir.join("handoff.md"))
}

fn ensure_git_info_exclude_handoffs(repo_root: &Path) {
    let git_dir = repo_root.join(".git");
    if !git_dir.is_dir() {
        return;
    }
    let exclude_path = git_dir.join("info").join("exclude");
    let entry = ".ewe/handoffs/";
    let existing = std::fs::read_to_string(&exclude_path).unwrap_or_default();
    if existing.lines().any(|l| l.trim() == entry) {
        return;
    }
    if let Some(parent) = exclude_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(entry);
    updated.push('\n');
    let _ = std::fs::write(exclude_path, updated);
}

/// 立即清理工作区降级 handoff 目录（在 `completed` / `concluded` / `delete` 时调用）。
pub fn cleanup_workspace_fallback_handoff(file_path: &str) {
    let path = Path::new(file_path);
    if let Some(conv_dir) = path.parent() {
        let _ = std::fs::remove_dir_all(conv_dir);
        if let Some(handoffs_root) = conv_dir.parent()
            && handoffs_root
                .file_name()
                .is_some_and(|n| n == "handoffs")
            && std::fs::read_dir(handoffs_root)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false)
        {
            let _ = std::fs::remove_dir(handoffs_root);
        }
    } else {
        let _ = std::fs::remove_file(path);
    }
}

/// 启动期 GC：删除孤儿会话目录与超过保留天数（默认 30 天）的已结案归档目录。
pub fn gc_stale_handoffs(
    state_dir: &Path,
    active_conv_ids: &HashSet<String>,
    concluded_updated_ms: &HashMap<String, u64>,
    retention_days: u64,
) -> usize {
    let root = state_dir.join("handoffs");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return 0;
    };
    let now_ms = now_epoch_ms();
    let ttl_ms = retention_days.saturating_mul(86_400_000);
    let mut removed = 0usize;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(conv_id) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let is_orphan = !active_conv_ids.contains(&conv_id);
        let is_expired_concluded = concluded_updated_ms
            .get(&conv_id)
            .is_some_and(|&ts| ts > 0 && now_ms.saturating_sub(ts) >= ttl_ms);
        if is_orphan || is_expired_concluded {
            if std::fs::remove_dir_all(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// 当专用交接轮失败/溢出时，宿主采集现场生成应急兜底交接单（强制 `WaitingUser` 暂停等用户确认）。
pub fn build_emergency_fallback_handoff(
    conv: &Conversation,
    epoch: u32,
    trigger: HandoffTrigger,
    reason: &str,
) -> (HandoffRecord, String) {
    let ctx_tokens = effective_context_tokens(conv);
    let steps = conv
        .lone_wolf_state
        .as_ref()
        .map_or(0, |s| s.steps_in_epoch);
    let created_at_ms = now_epoch_ms();

    let first_user = conv
        .messages
        .iter()
        .find(|m| m.role == MessageRole::User && !m.content.trim().is_empty())
        .map(|m| truncate_text(&m.content, 600))
        .unwrap_or_else(|| "（未找到初始用户需求）".to_string());
    let latest_user = conv
        .messages
        .iter()
        .rev()
        .find(|m| m.role == MessageRole::User && !m.content.trim().is_empty())
        .map(|m| truncate_text(&m.content, 600))
        .unwrap_or_else(|| first_user.clone());

    let recent_assistant: Vec<String> = conv
        .messages
        .iter()
        .rev()
        .filter(|m| m.role == MessageRole::Assistant && !m.content.trim().is_empty())
        .take(2)
        .map(|m| truncate_text(&m.content, 800))
        .collect();

    let (git_status_txt, git_diff_stat) = collect_git_snapshot(conv.cwd.as_deref());
    let diff_hash = compute_workspace_diff_hash(conv.cwd.as_deref());

    let mut body = String::new();
    body.push_str("## 1. 原始目标与已确认约束\n");
    body.push_str(&format!("- 初始目标：{first_user}\n"));
    if latest_user != first_user {
        body.push_str(&format!("- 最近一条用户指令：{latest_user}\n"));
    }
    body.push_str("\n## 2. 已完成进展与关键事实\n");
    if recent_assistant.is_empty() {
        body.push_str("- （上一周期未产生可提取的 Assistant 文本摘要）\n");
    } else {
        for (i, item) in recent_assistant.iter().rev().enumerate() {
            body.push_str(&format!("- 最近输出 {}：{item}\n", i + 1));
        }
    }
    body.push_str("\n## 3. 当前工作区现场\n");
    body.push_str(&format!(
        "- 工作目录：{}\n",
        conv.cwd.as_deref().unwrap_or("（未绑定）")
    ));
    if !git_status_txt.is_empty() {
        body.push_str("```text\n");
        body.push_str(&git_status_txt);
        body.push_str("\n```\n");
    }
    if !git_diff_stat.is_empty() {
        body.push_str("```text\n");
        body.push_str(&git_diff_stat);
        body.push_str("\n```\n");
    }
    body.push_str("\n## 4. 未完成任务清单\n");
    body.push_str("- [ ] 请核对上述工作区改动并从中断处继续完成剩余任务\n");
    body.push_str("\n## 5. 风险、待验证项与注意事项\n");
    body.push_str(&format!(
        "- **应急兜底说明**：上一周期（Epoch #{epoch}）未能正常提交 `handoff_commit`（原因：{reason}），本交接单由宿主自动采集现场生成；已暂停自动续跑，请人工确认后点击继续。\n"
    ));

    let full_md = normalize_handoff_markdown(
        epoch,
        HandoffTaskStatus::WaitingUser,
        trigger,
        ctx_tokens,
        steps,
        created_at_ms,
        &body,
    );
    let record = HandoffRecord {
        epoch,
        trigger,
        status: HandoffTaskStatus::WaitingUser,
        context_tokens_at_handoff: ctx_tokens,
        steps_at_handoff: steps,
        summary: format!("宿主应急兜底交接（原因：{reason}），已暂停等待确认"),
        file_name: handoff_epoch_file_name(epoch),
        fallback_generated: true,
        created_at_ms,
        workspace_diff_hash: diff_hash,
        first_next_step: extract_first_next_step(&full_md),
    };
    (record, full_md)
}

fn collect_git_snapshot(cwd: Option<&str>) -> (String, String) {
    let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) else {
        return (String::new(), String::new());
    };
    let path = Path::new(dir);
    if !path.is_dir() {
        return (String::new(), String::new());
    }
    let status = Command::new("git")
        .args(["status", "--short"])
        .current_dir(path)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| truncate_text(&String::from_utf8_lossy(&o.stdout), 1500))
        .unwrap_or_default();
    let diff_stat = Command::new("git")
        .args(["diff", "--stat"])
        .current_dir(path)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| truncate_text(&String::from_utf8_lossy(&o.stdout), 1500))
        .unwrap_or_default();
    (status, diff_stat)
}

fn truncate_text(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    let mut chars = trimmed.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

pub fn message_contains_decision_card(text: &str) -> bool {
    text.contains("```ewe-decision")
}

pub fn build_steer_handoff_prompt(
    trigger: HandoffTrigger,
    epoch: u32,
    ctx_tokens: u64,
    steps: u32,
    policy: &LoneWolfPolicy,
    fallback_path: Option<&str>,
) -> String {
    let commit_instr = match fallback_path {
        Some(path) => format!(
            "将完整 5 节交接文档（顶部带 YAML frontmatter `status: in_progress | waiting_user | completed`）写入 `{path}`"
        ),
        None => "调用 `handoff_commit` 工具提交结构化 5 节交接文档（必填 `status`、`summary`、`markdown`）".to_string(),
    };
    format!(
        "[系统交接指令 · Epoch #{epoch}]\n\
         当前 `@lonewolf` 周期已命中上限：{}（当前 context={} / {}，轮次={} / {}）。\n\
         请立即执行：\n\
         1. 仅完成当前正在进行的单个原子写盘操作，严禁开启新子任务或大范围搜索；\n\
         2. {commit_instr}；\n\
         3. 准确标注 `status`：`in_progress`（有未完成项需自动清空上下文继续）、`waiting_user`（正等待用户决策/确认）、`completed`（全部任务已交付）；\n\
         4. 提交完成后**立即结束本回合**，不要再调用其他工具。",
        trigger.human_label(),
        ctx_tokens,
        policy.max_context_tokens,
        steps,
        policy.max_turns_per_epoch,
    )
}

pub fn build_handoff_writing_prompt(
    trigger: HandoffTrigger,
    epoch: u32,
    has_decision_card: bool,
    fallback_path: Option<&str>,
) -> String {
    let decision_hint = if has_decision_card {
        "\n- 注意：你上一轮输出了 `ewe-decision` 决策卡片正在等待用户确认，请务必将 `status` 设为 `waiting_user`。"
    } else {
        ""
    };
    let commit_instr = match fallback_path {
        Some(path) => format!(
            "请将包含 YAML frontmatter（`status: in_progress | waiting_user | completed`）的 5 节交接文档写入 `{path}` 后直接结束回合。"
        ),
        None => "请调用 `handoff_commit(status, summary, markdown)` 提交标准 5 节交接文档，提交成功后立即结束回合。".to_string(),
    };
    format!(
        "[系统专用交接轮 · Epoch #{epoch}]\n\
         触发原因：{}。本轮仅用于编写 `handoff.md` 交接文档，**禁止修改任何业务代码文件**。\n\
         {commit_instr}{decision_hint}\n\n\
         必需章节：\n\
         ## 1. 原始目标与已确认约束\n\
         ## 2. 已完成进展与关键事实\n\
         ## 3. 当前工作区现场\n\
         ## 4. 未完成任务清单（按优先级列出 `- [ ] ...`）\n\
         ## 5. 风险、待验证项与注意事项",
        trigger.human_label(),
    )
}

pub fn build_resume_handoff_section(
    from_epoch: u32,
    to_epoch: u32,
    record: Option<&HandoffRecord>,
    file_path: Option<&Path>,
    markdown: &str,
) -> String {
    let meta_line = match record {
        Some(r) => format!(
            "上周期触发原因：{}（context={} tokens，轮次={}）",
            r.trigger.human_label(),
            r.context_tokens_at_handoff,
            r.steps_at_handoff
        ),
        None => "上周期已完成上下文交接".to_string(),
    };
    let path_line = file_path
        .map(|p| format!("\n归档路径：{}", p.display()))
        .unwrap_or_default();
    format!(
        "[Handoff Context · Epoch #{from_epoch} -> #{to_epoch}]\n\
         上下文已清空并开启全新会话。{meta_line}{path_line}\n\
         请先用最短路径核对 `git status` 或关键改动文件确认工作区现场一致，**不要重复已完成步骤**，直接从第 4 节「未完成任务清单」第 1 项继续推进：\n\n\
         {markdown}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ewe-{prefix}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn threshold_triggers_strictly_at_200k_tokens_and_50_turns() {
        let mut conv = Conversation::new("session-lw-1");
        conv.ensure_lone_wolf_mode(None);
        conv.context_window = Some(200_000);

        // 严格按 200k 触发：199,999 不触发（不做 88% 提前降档）
        conv.context_tokens = 199_999;
        assert_eq!(check_lonewolf_threshold(&conv), None);

        conv.context_tokens = 200_000;
        assert_eq!(
            check_lonewolf_threshold(&conv),
            Some(HandoffTrigger::ContextLimit)
        );

        // 仅上报 input + cache_read 同样严格按 200k 触发
        conv.context_tokens = 0;
        conv.input_tokens = 120_000;
        conv.cache_read_tokens = 80_000;
        assert_eq!(
            check_lonewolf_threshold(&conv),
            Some(HandoffTrigger::ContextLimit)
        );

        // 轮次达到 50 轮触发
        conv.input_tokens = 10_000;
        conv.cache_read_tokens = 0;
        conv.lone_wolf_state.as_mut().unwrap().steps_in_epoch = 49;
        assert_eq!(check_lonewolf_threshold(&conv), None);

        conv.lone_wolf_state.as_mut().unwrap().steps_in_epoch = 50;
        assert_eq!(
            check_lonewolf_threshold(&conv),
            Some(HandoffTrigger::TurnLimit)
        );

        // 非 Working 态防重入
        conv.lone_wolf_state.as_mut().unwrap().phase = LoneWolfHandoffPhase::HandoffRequested;
        assert_eq!(check_lonewolf_threshold(&conv), None);
    }

    #[test]
    fn handoff_files_sliding_window_stagnation_and_gc_lifecycle() {
        let state_dir = temp_dir("lw-state");
        let conv_id = "session-lw-gc";

        // 1. 写入 12 份归档，窗口上限 10 份 -> 淘汰 epoch 1 与 2
        for ep in 1..=12u32 {
            let md = normalize_handoff_markdown(
                ep,
                HandoffTaskStatus::InProgress,
                HandoffTrigger::TurnLimit,
                50_000,
                50,
                now_epoch_ms(),
                &format!("## 1. 目标\n- 阶段 {ep}\n\n## 4. 未完成任务清单\n- [ ] 执行步骤 {ep}\n"),
            );
            write_handoff_files(&state_dir, conv_id, ep, &md, 10).unwrap();
        }
        let dir = handoff_dir(&state_dir, conv_id).unwrap();
        assert!(!dir.join("handoff-epoch-001.md").exists());
        assert!(!dir.join("handoff-epoch-002.md").exists());
        assert!(dir.join("handoff-epoch-003.md").is_file());
        assert!(dir.join("handoff-epoch-012.md").is_file());
        assert!(dir.join("handoff.md").is_file());

        let (ep, _, _, latest) = read_handoff_file(&state_dir, conv_id, None).unwrap();
        assert_eq!(ep, 12);
        assert!(latest.contains("执行步骤 12"));
        assert_eq!(
            extract_first_next_step(&latest).as_deref(),
            Some("执行步骤 12")
        );

        // 2. 结案清理活跃指针但保留归档
        cleanup_active_handoff_pointer(&state_dir, conv_id);
        assert!(!dir.join("handoff.md").exists());
        assert!(dir.join("handoff-epoch-012.md").is_file());

        // 3. 停滞检测
        let r1 = HandoffRecord {
            epoch: 1,
            trigger: HandoffTrigger::TurnLimit,
            status: HandoffTaskStatus::InProgress,
            context_tokens_at_handoff: 100,
            steps_at_handoff: 50,
            summary: "s1".into(),
            file_name: "handoff-epoch-001.md".into(),
            fallback_generated: false,
            created_at_ms: 1,
            workspace_diff_hash: Some("hash-a".into()),
            first_next_step: Some("fix parser".into()),
        };
        let mut r2 = r1.clone();
        r2.epoch = 2;
        assert!(is_stagnant_handoff(&r1, &r2));
        r2.workspace_diff_hash = Some("hash-b".into());
        assert!(!is_stagnant_handoff(&r1, &r2));

        // 4. GC 清理孤儿目录与超 30 天已结案目录
        write_handoff_files(&state_dir, "session-orphan", 1, "## 1. 目标\nx\n", 10).unwrap();
        write_handoff_files(&state_dir, "session-old-concluded", 1, "## 1. 目标\nx\n", 10).unwrap();
        let active: HashSet<String> = [conv_id.to_string(), "session-old-concluded".to_string()]
            .into_iter()
            .collect();
        let mut concluded = HashMap::new();
        concluded.insert(
            "session-old-concluded".to_string(),
            now_epoch_ms().saturating_sub(35 * 86_400_000),
        );
        let removed = gc_stale_handoffs(&state_dir, &active, &concluded, 30);
        assert_eq!(removed, 2);
        assert!(handoff_dir(&state_dir, conv_id).unwrap().is_dir());
        assert!(!handoff_dir(&state_dir, "session-orphan").unwrap().exists());
        assert!(!handoff_dir(&state_dir, "session-old-concluded").unwrap().exists());

        // 5. 工作区降级路径自动写 .git/info/exclude 并可彻底清理
        let ws = temp_dir("lw-ws");
        std::fs::create_dir_all(ws.join(".git").join("info")).unwrap();
        let fb = prepare_workspace_fallback_handoff_path(ws.to_str().unwrap(), conv_id).unwrap();
        std::fs::write(&fb, "---\nstatus: completed\n---\n## 1. 目标\n完成\n").unwrap();
        let exclude = std::fs::read_to_string(ws.join(".git/info/exclude")).unwrap();
        assert!(exclude.contains(".ewe/handoffs/"));
        cleanup_workspace_fallback_handoff(fb.to_str().unwrap());
        assert!(!fb.exists());
        assert!(!ws.join(".ewe/handoffs").exists());

        let _ = std::fs::remove_dir_all(&state_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }
}
