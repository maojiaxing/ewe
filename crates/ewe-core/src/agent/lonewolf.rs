//! `@lonewolf` 独狼模式领域模型、软硬双阈值监测、结构化交接单落盘校验与防循环熔断生命周期。
//!
//! 关键不变量：
//! - 上下文硬上限严格按 `policy.max_context_tokens`（默认 200,000）判定；
//! - 轮次触发采用软硬分层：软上限 `max_turns_per_epoch`（默认 50 轮）需同时满足上下文达到 `min_context_tokens_for_turn_handoff`（默认 100,000 tokens）才交接，避免收集上下文不足就过早中断；绝对硬上限 `hard_max_turns_per_epoch`（默认 150 轮）兜底防低 token 空转；
//! - 轮次按真实 LLM 推理+工具批次累计（文本 + 并行工具批次合并为 1 轮），不虚高计数；
//! - 双熔断：连续自动交接最多 5 次 + 停滞/震荡熔断（连续两周期零代码推进、`A→B→A` 状态回退或连续多周期卡在相似待办）暂停等用户；
//! - 默认落盘 `<state_dir>/handoffs/<conversation_id>/`（零污染 Git），仅远端/无 MCP 时降级到 `.ewe/handoffs/` 并在完结时立刻删净。

use super::{ChatMessage, Conversation, MessageRole, validate_conversation_id};
use crate::copy_store::write_atomic;
use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_LONEWOLF_MAX_CONTEXT_TOKENS: u64 = 200_000;
pub const DEFAULT_LONEWOLF_MIN_CONTEXT_TOKENS_FOR_TURN_HANDOFF: u64 = 100_000;
pub const DEFAULT_LONEWOLF_MAX_TURNS_PER_EPOCH: u32 = 50;
pub const DEFAULT_LONEWOLF_HARD_MAX_TURNS_PER_EPOCH: u32 = 150;
pub const DEFAULT_LONEWOLF_STEER_GRACE_STEPS: u32 = 6;
pub const DEFAULT_LONEWOLF_MAX_AUTO_HANDOFFS_PER_RUN: u8 = 5;
pub const DEFAULT_LONEWOLF_MAX_RETAINED_EPOCHS: usize = 10;
pub const DEFAULT_LONEWOLF_CONCLUDED_RETENTION_DAYS: u64 = 30;
pub const MAX_HANDOFF_MARKDOWN_BYTES: usize = 64 * 1024;
pub const MAX_HANDOFF_SUMMARY_CHARS: usize = 500;

fn default_lw_max_context_tokens() -> u64 {
    DEFAULT_LONEWOLF_MAX_CONTEXT_TOKENS
}

fn default_lw_min_context_tokens_for_turn_handoff() -> u64 {
    DEFAULT_LONEWOLF_MIN_CONTEXT_TOKENS_FOR_TURN_HANDOFF
}

fn default_lw_max_turns() -> u32 {
    DEFAULT_LONEWOLF_MAX_TURNS_PER_EPOCH
}

fn default_lw_hard_max_turns() -> u32 {
    DEFAULT_LONEWOLF_HARD_MAX_TURNS_PER_EPOCH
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
    /// 上下文严格触发硬上限（默认 200,000 tokens）
    #[serde(default = "default_lw_max_context_tokens", alias = "max_context_tokens")]
    pub max_context_tokens: u64,
    /// 按软轮次触发交接所需的最小上下文门槛（默认 100,000 tokens；显式设 0 可关闭该门槛）
    #[serde(
        default = "default_lw_min_context_tokens_for_turn_handoff",
        alias = "min_context_tokens_for_turn_handoff"
    )]
    pub min_context_tokens_for_turn_handoff: u64,
    /// 单周期软轮次上限（默认 50 轮；达到后需同时满足上下文达到 `min_context_tokens_for_turn_handoff` 才触发）
    #[serde(default = "default_lw_max_turns", alias = "max_turns_per_epoch")]
    pub max_turns_per_epoch: u32,
    /// 单周期绝对硬轮次兜底（默认 150 轮；即使上下文较低，超过后也强制交接防低 token 空转）
    #[serde(default = "default_lw_hard_max_turns", alias = "hard_max_turns_per_epoch")]
    pub hard_max_turns_per_epoch: u32,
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
            min_context_tokens_for_turn_handoff: DEFAULT_LONEWOLF_MIN_CONTEXT_TOKENS_FOR_TURN_HANDOFF,
            max_turns_per_epoch: DEFAULT_LONEWOLF_MAX_TURNS_PER_EPOCH,
            hard_max_turns_per_epoch: DEFAULT_LONEWOLF_HARD_MAX_TURNS_PER_EPOCH,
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
        if self.min_context_tokens_for_turn_handoff >= self.max_context_tokens {
            self.min_context_tokens_for_turn_handoff = self.max_context_tokens / 2;
        }
        if self.max_turns_per_epoch == 0 {
            self.max_turns_per_epoch = DEFAULT_LONEWOLF_MAX_TURNS_PER_EPOCH;
        }
        if self.hard_max_turns_per_epoch == 0 {
            self.hard_max_turns_per_epoch = self
                .max_turns_per_epoch
                .saturating_mul(3)
                .max(DEFAULT_LONEWOLF_HARD_MAX_TURNS_PER_EPOCH);
        }
        if self.hard_max_turns_per_epoch < self.max_turns_per_epoch {
            self.hard_max_turns_per_epoch = self.max_turns_per_epoch;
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
            Self::ContextLimit => "上下文达到交接上限",
            Self::TurnLimit => "对话轮次达到交接上限",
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
    pub git_head_sha: Option<String>,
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
    /// 仅驻留内存：当前正在运行中的 `tool_call_id` 集合（用于把并行工具调用合并为同一推理轮次）
    #[serde(skip)]
    pub active_tool_call_ids: HashSet<String>,
    /// 仅驻留内存：当前推理段是否已对 assistant 文本输出计过 1 轮
    #[serde(skip)]
    pub assistant_segment_counted: bool,
    /// 仅驻留内存：当前并发工具批次是否已计入本轮
    #[serde(skip)]
    pub tool_batch_counted: bool,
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
            active_tool_call_ids: HashSet::new(),
            assistant_segment_counted: false,
            tool_batch_counted: false,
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
        self.active_tool_call_ids.clear();
        self.assistant_segment_counted = false;
        self.tool_batch_counted = false;
        let start = self.epoch_start_message_idx.min(messages.len());
        let mut reconstructed_steps: u32 = 0;
        for msg in &messages[start..] {
            if msg.role == MessageRole::Assistant {
                let mut had_activity = !msg.content.trim().is_empty();
                for step in &msg.steps {
                    had_activity = true;
                    if let Some(ref id) = step.id
                        && !id.trim().is_empty()
                    {
                        self.seen_tool_call_ids.insert(id.clone());
                    }
                }
                if had_activity {
                    reconstructed_steps = reconstructed_steps.saturating_add(1);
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

/// 检查独狼会话是否命中交接阈值：
/// 1. 上下文达到硬上限 `max_context_tokens`（默认 200k）→ 立即交接；
/// 2. 轮次达到绝对硬兜底 `hard_max_turns_per_epoch`（默认 150 轮）→ 立即交接（防低 token 空转）；
/// 3. 轮次达到软上限 `max_turns_per_epoch`（默认 50 轮）且上下文至少达到 `min_context_tokens_for_turn_handoff`（默认 100k）→ 交接。
pub fn check_lonewolf_threshold(conv: &Conversation) -> Option<HandoffTrigger> {
    if !conv.execution_mode.is_lonewolf() {
        return None;
    }
    let state = conv.lone_wolf_state.as_ref()?;
    if state.phase != LoneWolfHandoffPhase::Working {
        return None;
    }
    let policy = conv.effective_lone_wolf_policy();
    let ctx = effective_context_tokens(conv);
    if ctx >= policy.max_context_tokens {
        return Some(HandoffTrigger::ContextLimit);
    }
    if state.steps_in_epoch >= policy.hard_max_turns_per_epoch {
        return Some(HandoffTrigger::TurnLimit);
    }
    if state.steps_in_epoch >= policy.max_turns_per_epoch
        && ctx >= policy.min_context_tokens_for_turn_handoff
    {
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

/// 结构化 `handoff_commit` 输入（优先使用，由宿主拼装为规范化防循环 `handoff.md`）。
#[derive(Debug, Clone, Default)]
pub struct StructuredHandoffInput {
    pub objective_and_constraints: Option<String>,
    pub done_criteria: Option<String>,
    pub completed_items: Vec<String>,
    pub failed_or_ruled_out: Vec<String>,
    pub next_steps: Vec<String>,
    pub suggested_skills: Vec<String>,
    pub reference_paths: Vec<String>,
    pub risks_and_notes: Option<String>,
    pub extra_markdown: Option<String>,
}

/// 宿主直接采集的客观 Git 工作区快照（不可伪造，用于新周期核实与防循环熔断）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitGroundTruth {
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub head_sha: Option<String>,
    pub status_short: String,
    pub diff_stat: String,
    pub diff_hash: Option<String>,
}

fn clean_list_items(raw: Vec<String>) -> Vec<String> {
    raw.into_iter()
        .map(|s| {
            s.trim()
                .trim_start_matches("- [ ]")
                .trim_start_matches("* [ ]")
                .trim_start_matches("- ")
                .trim_start_matches("* ")
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// 将毫秒 Unix 时间戳格式化为可读 UTC 时间（`YYYY-MM-DD HH:MM:SS UTC`）。
pub fn format_utc_timestamp(epoch_ms: u64) -> String {
    let total_secs = (epoch_ms / 1000) as i64;
    let secs_of_day = total_secs.rem_euclid(86_400);
    let days = total_secs.div_euclid(86_400);
    // Howard Hinnant civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{m:02}-{d:02} {hour:02}:{minute:02}:{second:02} UTC")
}

/// 脱敏交接文档中可能意外混入的 API Key / Token / 私钥 / 密码。
pub fn redact_sensitive_content(input: &str) -> String {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let rules = PATTERNS.get_or_init(|| {
        [
            (
                r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
                "[REDACTED_PRIVATE_KEY]",
            ),
            (r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}\b", "[REDACTED_API_KEY]"),
            (r"\bgh[pousr]_[A-Za-z0-9]{20,}\b", "[REDACTED_GH_TOKEN]"),
            (r"\bgithub_pat_[A-Za-z0-9_]{20,}\b", "[REDACTED_GH_TOKEN]"),
            (r"\bAKIA[0-9A-Z]{16}\b", "[REDACTED_AWS_KEY]"),
            (r"\bAIza[0-9A-Za-z_-]{30,}\b", "[REDACTED_GOOGLE_KEY]"),
            (r"\bxox[baprs]-[A-Za-z0-9-]{16,}\b", "[REDACTED_SLACK_TOKEN]"),
            (r"\bBearer\s+[A-Za-z0-9._~+/=-]{20,}", "Bearer [REDACTED_TOKEN]"),
            (
                r#"(?i)\b(api[_-]?key|secret[_-]?key|access[_-]?token|private[_-]?token|password|passwd)\b(\s*[:=]\s*["']?)([^\s"']{12,})(["']?)"#,
                "${1}${2}[REDACTED]${4}",
            ),
        ]
        .into_iter()
        .filter_map(|(pat, rep)| Regex::new(pat).ok().map(|re| (re, rep)))
        .collect()
    });
    let mut out = input.to_string();
    for (re, rep) in rules {
        out = re.replace_all(&out, *rep).into_owned();
    }
    out
}

/// 校验并渲染结构化 `handoff_commit` 参数，返回 `(status, summary, rendered_markdown, first_next_step)`。
pub fn validate_and_render_structured_handoff(
    status_raw: &str,
    summary_raw: &str,
    input: StructuredHandoffInput,
) -> Result<(HandoffTaskStatus, String, String, Option<String>)> {
    let status = HandoffTaskStatus::parse(status_raw).ok_or_else(|| {
        anyhow::anyhow!(
            "无效的 status `{status_raw}`，必须为 in_progress / waiting_user / completed"
        )
    })?;
    let summary = summary_raw.trim();
    if summary.is_empty() {
        bail!("summary 不能为空（请用 1–3 句话概括交接要点）");
    }
    let summary: String = redact_sensitive_content(summary)
        .chars()
        .take(MAX_HANDOFF_SUMMARY_CHARS)
        .collect();

    let objective = input
        .objective_and_constraints
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let done_criteria = input
        .done_criteria
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let completed_items = clean_list_items(input.completed_items);
    let failed_items = clean_list_items(input.failed_or_ruled_out);
    let next_steps = clean_list_items(input.next_steps);
    let suggested_skills = clean_list_items(input.suggested_skills);
    let reference_paths = clean_list_items(input.reference_paths);
    let risks_and_notes = input
        .risks_and_notes
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let extra_markdown = input
        .extra_markdown
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if status == HandoffTaskStatus::InProgress && next_steps.is_empty() {
        bail!(
            "status 为 in_progress 时，next_steps 必须至少包含 1 条具体可执行的下一步原子动作（严禁空待办续跑）"
        );
    }

    let first_next_step = next_steps
        .first()
        .map(|s| normalize_step_fingerprint(s))
        .filter(|s| !s.is_empty());

    if status == HandoffTaskStatus::InProgress
        && first_next_step.as_deref().is_none_or(|s| s.chars().count() < 4)
    {
        bail!("next_steps 首条待办过于简略，请写明具体目标文件、符号或验证命令");
    }

    let mut md = String::new();
    md.push_str("## 1. 原始目标、约束与完成判据\n");
    if let Some(obj) = objective {
        md.push_str(&format!("- **目标与约束**：{obj}\n"));
    } else {
        md.push_str(&format!("- **阶段摘要**：{summary}\n"));
    }
    if let Some(dod) = done_criteria {
        md.push_str(&format!("- **完成判据 (Definition of Done)**：{dod}\n"));
    }

    md.push_str("\n## 2. 已完成进展与客观证据（严禁重复执行）\n");
    if completed_items.is_empty() {
        md.push_str("- （本周期尚未形成已验证的完成项）\n");
    } else {
        for item in &completed_items {
            md.push_str(&format!("- [x] {item}\n"));
        }
    }

    md.push_str("\n## 3. 已尝试但失败 / 已排除的方案（严禁重复踩坑）\n");
    if failed_items.is_empty() {
        md.push_str("- （暂无已排除方案；若后续尝试失败，务必在此记录原因以免下一周期重复踩坑）\n");
    } else {
        for item in &failed_items {
            md.push_str(&format!("- {item}\n"));
        }
    }

    md.push_str("\n## 4. 未完成任务清单（按优先级排序）\n");
    if next_steps.is_empty() {
        md.push_str("- （无剩余待办）\n");
    } else {
        for item in &next_steps {
            md.push_str(&format!("- [ ] {item}\n"));
        }
    }

    md.push_str("\n## 5. 关键指针与建议加载的 Skills\n");
    if !suggested_skills.is_empty() {
        md.push_str("- **Suggested Skills / 必读规范**：\n");
        for sk in &suggested_skills {
            md.push_str(&format!("  - `{sk}`\n"));
        }
    }
    if !reference_paths.is_empty() {
        md.push_str("- **关键文件与产物指针**（仅引用路径/行号，不粘贴全文）：\n");
        for rp in &reference_paths {
            md.push_str(&format!("  - {rp}\n"));
        }
    }
    if suggested_skills.is_empty() && reference_paths.is_empty() {
        md.push_str("- （无额外指定 Skills 或外部文档指针）\n");
    }

    md.push_str("\n## 6. 风险、待验证项与注意事项\n");
    if let Some(notes) = risks_and_notes {
        md.push_str(&format!("{notes}\n"));
    } else {
        md.push_str("- （无额外风险备注）\n");
    }

    if let Some(extra) = extra_markdown {
        md.push_str("\n### 补充上下文\n");
        md.push_str(extra);
        md.push('\n');
    }

    if md.len() > MAX_HANDOFF_MARKDOWN_BYTES {
        bail!(
            "交接文档渲染后长度 ({} bytes) 超过上限 ({} bytes)，请改用路径指针并移除原始日志",
            md.len(),
            MAX_HANDOFF_MARKDOWN_BYTES
        );
    }

    Ok((status, summary, md, first_next_step))
}

/// 校验传统自由文本 `handoff_commit` 提交参数（status / summary / markdown）。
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
    let summary: String = redact_sensitive_content(summary)
        .chars()
        .take(MAX_HANDOFF_SUMMARY_CHARS)
        .collect();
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
    // 至少包含章节标题，避免交接单过于空洞
    if !markdown.contains("## ") && !markdown.contains("# ") {
        bail!(
            "markdown 缺少章节标题（请使用结构化字段或标准章节格式编写：目标与完成判据 / 已完成进展 / 已排除方案 / 未完成清单 / 关键指针与 Skills / 风险）"
        );
    }
    if status == HandoffTaskStatus::InProgress && extract_first_next_step(markdown).is_none() {
        bail!(
            "status 为 in_progress 时，交接文档必须包含至少一条 `- [ ]` 格式的具体未完成待办项（或在 handoff_commit 中填写 next_steps 数组）"
        );
    }
    Ok((status, summary, markdown.to_string()))
}

/// 剥离模型可能自带的前置 frontmatter，并由宿主统一写入规范化 YAML frontmatter、时效核实声明与脱敏。
pub fn normalize_handoff_markdown(
    epoch: u32,
    status: HandoffTaskStatus,
    trigger: HandoffTrigger,
    ctx_tokens: u64,
    steps: u32,
    created_at_ms: u64,
    raw_markdown: &str,
) -> String {
    normalize_handoff_markdown_with_ground_truth(
        epoch,
        status,
        trigger,
        ctx_tokens,
        steps,
        created_at_ms,
        raw_markdown,
        None,
    )
}

/// 规范化交接单并附加可读 UTC 时间戳、时效核实声明、敏感信息脱敏以及宿主实时采集的 Git 现场快照。
#[allow(clippy::too_many_arguments)]
pub fn normalize_handoff_markdown_with_ground_truth(
    epoch: u32,
    status: HandoffTaskStatus,
    trigger: HandoffTrigger,
    ctx_tokens: u64,
    steps: u32,
    created_at_ms: u64,
    raw_markdown: &str,
    ground_truth: Option<&GitGroundTruth>,
) -> String {
    let normalized = raw_markdown.replace("\r\n", "\n");
    let body = redact_sensitive_content(strip_frontmatter(&normalized).trim());
    let created_at_utc = format_utc_timestamp(created_at_ms);

    let mut ground_truth_section = String::new();
    if let Some(gt) = ground_truth
        && !body.contains("## 7. 宿主实时采集的工作区现场")
    {
        ground_truth_section = format_git_ground_truth_section(gt);
    }

    let head_sha_line = ground_truth
        .and_then(|gt| gt.head_sha.as_deref())
        .map(|sha| format!("git_head_sha: {sha}\n"))
        .unwrap_or_default();

    format!(
        "---\n\
epoch: {epoch}\n\
status: {}\n\
trigger: {}\n\
context_tokens: {ctx_tokens}\n\
steps: {steps}\n\
created_at_ms: {created_at_ms}\n\
created_at_utc: \"{created_at_utc}\"\n\
{head_sha_line}\
---\n\n\
> **交接时间**：{created_at_utc}（Epoch #{epoch} · {}）\n\
> **核实声明**：下文叙述基于交接时刻的认知，分支/改动/测试状态可能已变化；行动前请以文末宿主实时快照为准核实，**严禁重复已完成项或重踩已排除方案**。\n\n\
{body}{ground_truth_section}\n",
        status.as_str(),
        trigger.as_str(),
        trigger.human_label(),
    )
}

fn format_git_ground_truth_section(gt: &GitGroundTruth) -> String {
    let mut out = String::from("\n\n## 7. 宿主实时采集的工作区现场（客观快照）\n");
    out.push_str(&format!(
        "- **工作目录**：`{}`\n",
        gt.cwd.as_deref().unwrap_or("（未绑定）")
    ));
    if let Some(ref br) = gt.branch {
        out.push_str(&format!("- **Git 分支**：`{br}`\n"));
    }
    if let Some(ref sha) = gt.head_sha {
        out.push_str(&format!("- **Git HEAD**：`{sha}`\n"));
    }
    if let Some(ref hash) = gt.diff_hash {
        let short_hash: String = hash.chars().take(12).collect();
        out.push_str(&format!("- **工作区 Diff 指纹**：`{short_hash}`\n"));
    }
    if gt.status_short.is_empty() {
        out.push_str("- **git status --short**：工作区干净（无未提交变更）\n");
    } else {
        out.push_str("- **git status --short**：\n```text\n");
        out.push_str(&gt.status_short);
        out.push_str("\n```\n");
    }
    if !gt.diff_stat.is_empty() {
        out.push_str("- **git diff --stat**：\n```text\n");
        out.push_str(&gt.diff_stat);
        out.push_str("\n```\n");
    }
    out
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

/// 采集工作区实时 Git 客观状态（分支、HEAD SHA、status、diff --stat、diff hash）。
pub fn collect_git_ground_truth(cwd: Option<&str>) -> GitGroundTruth {
    let cwd_clean = cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let Some(ref dir) = cwd_clean else {
        return GitGroundTruth::default();
    };
    let path = Path::new(dir);
    if !path.is_dir() {
        return GitGroundTruth {
            cwd: cwd_clean,
            ..Default::default()
        };
    }
    let branch = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(path)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    let head_sha = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(path)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    let (status_short, diff_stat) = collect_git_snapshot(Some(dir));
    let diff_hash = compute_workspace_diff_hash(Some(dir));
    GitGroundTruth {
        cwd: cwd_clean,
        branch,
        head_sha,
        status_short,
        diff_stat,
        diff_hash,
    }
}

/// 计算两条归一化待办文本的相似度（融合空白分词与字符 2-gram Jaccard，兼容中英文改写）。
pub fn step_similarity(a: &str, b: &str) -> f64 {
    let na = normalize_step_fingerprint(a);
    let nb = normalize_step_fingerprint(b);
    if na.is_empty() || nb.is_empty() {
        return 0.0;
    }
    if na == nb {
        return 1.0;
    }
    fn features(s: &str) -> HashSet<String> {
        let mut set = HashSet::new();
        for tok in s.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '/') {
            if !tok.is_empty() {
                set.insert(format!("w:{tok}"));
            }
        }
        let chars: Vec<char> = s.chars().filter(|c| !c.is_whitespace()).collect();
        for win in chars.windows(2) {
            let mut g = String::from("g:");
            g.push(win[0]);
            g.push(win[1]);
            set.insert(g);
        }
        set
    }
    let fa = features(&na);
    let fb = features(&nb);
    if fa.is_empty() || fb.is_empty() {
        return 0.0;
    }
    let inter = fa.intersection(&fb).count() as f64;
    let union = fa.union(&fb).count() as f64;
    if union == 0.0 { 0.0 } else { inter / union }
}

/// 基于完整历史轨迹检测防死循环停滞/震荡：
/// 1. 连续两周期 Git 工作区 diff 与 HEAD 均零变化（即使待办换了措辞）→ 停滞；
/// 2. 当前工作区快照回退至更早周期（`A → B → A` 震荡）→ 停滞；
/// 3. 非 Git 目录连续两周期首条待办高度相似（>= 0.70），或 Git 目录连续 3 周期卡在相似首条待办（即使有轻微改动抖动）→ 停滞。
pub fn detect_handoff_stagnation(
    history: &[HandoffRecord],
    cur: &HandoffRecord,
) -> Option<String> {
    if cur.status != HandoffTaskStatus::InProgress {
        return None;
    }
    let prior: Vec<&HandoffRecord> = history
        .iter()
        .filter(|r| r.epoch < cur.epoch)
        .collect();
    let prev = prior.last().copied()?;

    // 规则 1：Git 仓库下连续两周期代码 diff 与 HEAD 均无任何推进
    if let (Some(prev_diff), Some(cur_diff)) = (
        prev.workspace_diff_hash.as_deref(),
        cur.workspace_diff_hash.as_deref(),
    ) && prev_diff == cur_diff
        && prev.git_head_sha == cur.git_head_sha
    {
        return Some(
            "检测到连续两个周期工作区改动与 Git HEAD 均无进展，已触发防死循环熔断暂停，请人工核对交接单与阻塞点后决定是否继续。"
                .to_string(),
        );
    }

    // 规则 2：跨周期状态震荡（A -> B -> A），当前工作区快照与更早周期完全一致
    if let Some(cur_diff) = cur.workspace_diff_hash.as_deref()
        && let Some(earlier) = prior.iter().rev().skip(1).find(|r| {
            r.workspace_diff_hash.as_deref() == Some(cur_diff)
                && r.git_head_sha == cur.git_head_sha
        })
    {
        return Some(format!(
            "检测到当前工作区状态回退至 Epoch #{} 的相同快照（A→B→A 震荡循环），已触发防死循环熔断暂停，请人工检查后决定是否继续。",
            earlier.epoch
        ));
    }

    // 规则 3：首条待办高度相似检测（兼容措辞改写）
    if let (Some(prev_step), Some(cur_step)) = (
        prev.first_next_step.as_deref(),
        cur.first_next_step.as_deref(),
    ) && step_similarity(prev_step, cur_step) >= 0.70
    {
        if prev.workspace_diff_hash.is_none() && cur.workspace_diff_hash.is_none() {
            return Some(
                "检测到连续两个周期的首条待办高度重复（非 Git 工作区），已触发防死循环熔断暂停，请人工检查后决定是否继续。"
                    .to_string(),
            );
        }
        // Git 目录下即便每次都有轻微改写，若连续 3 个周期仍卡在高度相似的首条待办，也触发熔断
        if let Some(prev2) = prior.iter().rev().nth(1)
            && let Some(prev2_step) = prev2.first_next_step.as_deref()
            && step_similarity(prev2_step, cur_step) >= 0.70
        {
            return Some(
                "检测到连续 3 个周期仍卡在高度相似的首条待办上，已触发防死循环熔断暂停，请人工检查阻塞原因后决定是否继续。"
                    .to_string(),
            );
        }
    }

    None
}

/// 判定连续两次交接是否停滞（保留两参兼容入口，底层委托给 `detect_handoff_stagnation`）。
pub fn is_stagnant_handoff(prev: &HandoffRecord, cur: &HandoffRecord) -> bool {
    detect_handoff_stagnation(std::slice::from_ref(prev), cur).is_some()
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

    let gt = collect_git_ground_truth(conv.cwd.as_deref());

    let mut body = String::new();
    body.push_str("## 1. 原始目标、约束与完成判据\n");
    body.push_str(&format!("- 初始目标：{first_user}\n"));
    if latest_user != first_user {
        body.push_str(&format!("- 最近一条用户指令：{latest_user}\n"));
    }
    body.push_str("\n## 2. 已完成进展与客观证据（严禁重复执行）\n");
    if recent_assistant.is_empty() {
        body.push_str("- （上一周期未产生可提取的 Assistant 文本摘要）\n");
    } else {
        for (i, item) in recent_assistant.iter().rev().enumerate() {
            body.push_str(&format!("- 最近输出 {}：{item}\n", i + 1));
        }
    }
    body.push_str("\n## 3. 已尝试但失败 / 已排除的方案（严禁重复踩坑）\n");
    body.push_str("- （应急兜底自动生成，请结合最新终端日志与 git diff 核实失败点）\n");
    body.push_str("\n## 4. 未完成任务清单（按优先级排序）\n");
    body.push_str("- [ ] 请核对文末宿主实时快照中的工作区改动，从中断处继续完成剩余任务\n");
    body.push_str("\n## 5. 关键指针与建议加载的 Skills\n");
    body.push_str("- （无额外指定 Skills）\n");
    body.push_str("\n## 6. 风险、待验证项与注意事项\n");
    body.push_str(&format!(
        "- **应急兜底说明**：上一周期（Epoch #{epoch}）未能正常提交 `handoff_commit`（原因：{reason}），本交接单由宿主自动采集现场生成；已暂停自动续跑，请人工确认后点击继续。\n"
    ));

    let full_md = normalize_handoff_markdown_with_ground_truth(
        epoch,
        HandoffTaskStatus::WaitingUser,
        trigger,
        ctx_tokens,
        steps,
        created_at_ms,
        &body,
        Some(&gt),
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
        workspace_diff_hash: gt.diff_hash,
        git_head_sha: gt.head_sha,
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
    let finish_hint = if trigger == HandoffTrigger::TurnLimit {
        "若整个任务只差最后 2～3 步即可彻底验证完工，允许在宽限步数内收尾后直接标 `status: completed`；否则"
    } else {
        ""
    };
    let commit_instr = match fallback_path {
        Some(path) => format!(
            "将包含 YAML frontmatter（`status: in_progress | waiting_user | completed`）的规范 6 节交接文档写入 `{path}`（含完成判据、已完成证据、已排除方案、`next_steps` `- [ ]` 列表、关键指针与 Suggested Skills，禁止粘贴源码/长日志与密钥）"
        ),
        None => "调用 `handoff_commit` 提交结构化交接单（必填 `status`、`summary`、`done_criteria`、`completed_items`、`failed_or_ruled_out`、`next_steps`，并按需填写 `objective_and_constraints`、`suggested_skills`、`reference_paths`、`risks_and_notes`；宿主会自动采集实时 Git 快照）".to_string(),
    };
    format!(
        "[系统交接指令 · Epoch #{epoch}]\n\
         当前 `@lonewolf` 周期已命中上限：{}（当前 context={} / {}，轮次={} / 软 {} · 硬 {}）。\n\
         请立即执行：\n\
         1. {finish_hint}仅完成当前正在进行的单个原子写盘操作，严禁开启新子任务或大范围搜索；\n\
         2. {commit_instr}；\n\
         3. 防循环红线：只引用文件路径/行号不贴全文，务必写清「已完成且严禁重做」和「已尝试但失败/已排除方案」，脱敏任何密钥/Token；\n\
         4. 准确标注 `status`：`in_progress`（有具体 `next_steps` 需换底续跑）、`waiting_user`（等用户决策/人工排障）、`completed`（全部交付并验证）；\n\
         5. 提交完成后**立即结束本回合**，不要再调用其他工具。",
        trigger.human_label(),
        ctx_tokens,
        policy.max_context_tokens,
        steps,
        policy.max_turns_per_epoch,
        policy.hard_max_turns_per_epoch,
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
            "请将包含 YAML frontmatter（`status: in_progress | waiting_user | completed`）的规范 6 节交接文档写入 `{path}` 后直接结束回合。"
        ),
        None => "请调用 `handoff_commit` 提交结构化交接单（必填 `status`、`summary`、`done_criteria`、`completed_items`、`failed_or_ruled_out`、`next_steps`，建议附 `objective_and_constraints`、`suggested_skills`、`reference_paths`、`risks_and_notes`），提交成功后立即结束回合。".to_string(),
    };
    format!(
        "[系统专用交接轮 · Epoch #{epoch}]\n\
         触发原因：{}。本轮仅用于编写 `handoff.md` 交接文档，**禁止修改任何业务代码文件**。\n\
         {commit_instr}{decision_hint}\n\n\
         交接单质量底线（宿主会自动追加实时 Git 快照与时间戳，无需手抄 git status）：\n\
         1. **原始目标、约束与完成判据 (done_criteria)**：写清做到什么标准算完成，避免下周期无休止打磨；\n\
         2. **已完成进展与客观证据 (completed_items)**：写明具体 `path:line`、已跑测试命令与退出码，明确告知下周期严禁重做；\n\
         3. **已尝试但失败 / 已排除的方案 (failed_or_ruled_out)**：写明踩过的坑、报错根因和已排除无关目录，防止下周期重踩同一坑；\n\
         4. **未完成任务清单 (next_steps)**：按优先级列出原子可执行步骤，第 1 项必须是下周期立刻动手的精确动作；\n\
         5. **关键指针与 Suggested Skills (reference_paths / suggested_skills)**：只引用 spec/plan/代码路径，不复制全文或大段日志，列出下周期需加载的 Skills；\n\
         6. **严禁包含密钥、API Key、Token 或敏感凭据**。",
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
    build_resume_handoff_section_with_history(
        from_epoch,
        to_epoch,
        record,
        &[],
        file_path,
        markdown,
    )
}

pub fn build_resume_handoff_section_with_history(
    from_epoch: u32,
    to_epoch: u32,
    record: Option<&HandoffRecord>,
    history: &[HandoffRecord],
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

    let mut trajectory_block = String::new();
    if !history.is_empty() {
        let recent_start = history.len().saturating_sub(5);
        trajectory_block.push_str("\n\n### 前序 Epoch 轨迹（防止重复劳动）\n");
        for r in &history[recent_start..] {
            let diff_tag = r
                .workspace_diff_hash
                .as_deref()
                .map(|h| h.chars().take(8).collect::<String>())
                .unwrap_or_else(|| "none".to_string());
            let next_tag = r
                .first_next_step
                .as_deref()
                .map(|s| truncate_text(s, 80))
                .unwrap_or_else(|| "（无）".to_string());
            trajectory_block.push_str(&format!(
                "- Epoch #{} [{} · {}k tokens · {} 轮 · diff={}] {} | 首条待办：{}\n",
                r.epoch,
                r.trigger.as_str(),
                r.context_tokens_at_handoff / 1000,
                r.steps_at_handoff,
                diff_tag,
                truncate_text(&r.summary, 120),
                next_tag
            ));
        }
    }

    format!(
        "[Handoff Context · Epoch #{from_epoch} -> #{to_epoch}]\n\
         上下文已清空并开启全新会话。{meta_line}{path_line}\n\
         **续跑硬纪律（防循环）**：\n\
         1. 先阅读文末「宿主实时采集的工作区现场」快照，按需精确核对 1–2 个目标文件，**严禁从头全仓重新扫描**；\n\
         2. **严禁重复**第 2 节「已完成进展」中的工作，**严禁重踩**第 3 节「已尝试但失败/已排除方案」；\n\
         3. 若第 5 节列出了 Suggested Skills，先按需加载对应 Skill 或规范文档；\n\
         4. 直接从第 4 节「未完成任务清单」第 1 项开始推进；若发现已无法无人工介入突破，请诚实将交接 `status` 设为 `waiting_user` 并说明阻塞点。{trajectory_block}\n\n\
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
    fn threshold_triggers_with_context_floor_soft_turns_and_hard_cap() {
        let mut conv = Conversation::new("session-lw-1");
        conv.ensure_lone_wolf_mode(None);
        conv.context_window = Some(200_000);

        // 1. 严格按 200k 触发上下文硬上限：199,999 不触发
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

        // 2. 软轮次（50 轮）在上下文未达到最小门槛（默认 100k）时不触发，避免调研未充分就过早交接
        conv.input_tokens = 60_000;
        conv.cache_read_tokens = 0;
        conv.lone_wolf_state.as_mut().unwrap().steps_in_epoch = 50;
        assert_eq!(check_lonewolf_threshold(&conv), None);

        // 轮次 49 且上下文 120k：未到软轮次，不触发
        conv.input_tokens = 120_000;
        conv.lone_wolf_state.as_mut().unwrap().steps_in_epoch = 49;
        assert_eq!(check_lonewolf_threshold(&conv), None);

        // 轮次 50 且上下文达到 100k 门槛：触发 TurnLimit
        conv.input_tokens = 100_000;
        conv.lone_wolf_state.as_mut().unwrap().steps_in_epoch = 50;
        assert_eq!(
            check_lonewolf_threshold(&conv),
            Some(HandoffTrigger::TurnLimit)
        );

        // 3. 绝对硬轮次兜底（默认 150 轮）：即使上下文很低也强制触发，防低 token 空转
        conv.input_tokens = 20_000;
        conv.lone_wolf_state.as_mut().unwrap().steps_in_epoch = 149;
        assert_eq!(check_lonewolf_threshold(&conv), None);
        conv.lone_wolf_state.as_mut().unwrap().steps_in_epoch = 150;
        assert_eq!(
            check_lonewolf_threshold(&conv),
            Some(HandoffTrigger::TurnLimit)
        );

        // 非 Working 态防重入
        conv.lone_wolf_state.as_mut().unwrap().phase = LoneWolfHandoffPhase::HandoffRequested;
        assert_eq!(check_lonewolf_threshold(&conv), None);
    }

    #[test]
    fn structured_handoff_validation_redaction_and_stagnation_detection() {
        // 1. status=in_progress 缺少 next_steps 必须拒绝
        let err = validate_and_render_structured_handoff(
            "in_progress",
            "summary",
            StructuredHandoffInput::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("next_steps"));

        // 2. 传统 markdown 在 in_progress 下缺少 `- [ ]` 必须拒绝
        let err_md = validate_handoff_payload(
            "in_progress",
            "summary",
            "## 1. 目标\n做点事\n## 4. 未完成任务清单\n继续干活",
        )
        .unwrap_err();
        assert!(err_md.to_string().contains("- [ ]"));

        // 3. 结构化渲染 + 敏感信息脱敏 + UTC 时间戳 + 宿主快照
        let (st, sum, rendered, first_step) = validate_and_render_structured_handoff(
            "in_progress",
            "完成了 parser 改造，使用 sk-proj-1234567890abcdefghijklmnop 测试",
            StructuredHandoffInput {
                objective_and_constraints: Some("完成 lonewolf 交接防循环重构".into()),
                done_criteria: Some("cargo test -p ewe-core 全部通过".into()),
                completed_items: vec!["修改 lonewolf.rs:371 新增软硬双轮次阈值".into()],
                failed_or_ruled_out: vec!["排除仅靠正则解析自由文本，模型易漏写待办".into()],
                next_steps: vec!["更新 streams.rs 的批次轮次计数并补全测试".into()],
                suggested_skills: vec!["ui-spec".into()],
                reference_paths: vec!["crates/ewe-core/src/agent/lonewolf.rs:371".into()],
                risks_and_notes: Some("Bearer super_secret_token_abcdef1234567890".into()),
                extra_markdown: None,
            },
        )
        .unwrap();
        assert_eq!(st, HandoffTaskStatus::InProgress);
        assert!(sum.contains("[REDACTED_API_KEY]"));
        assert!(!sum.contains("sk-proj-"));
        assert_eq!(
            first_step.as_deref(),
            Some("更新 streams.rs 的批次轮次计数并补全测试")
        );

        let gt = GitGroundTruth {
            cwd: Some("/tmp/repo".into()),
            branch: Some("main".into()),
            head_sha: Some("abc1234".into()),
            status_short: " M crates/ewe-core/src/agent/lonewolf.rs".into(),
            diff_stat: " 1 file changed, 10 insertions(+)".into(),
            diff_hash: Some("deadbeef12345678".into()),
        };
        let full = normalize_handoff_markdown_with_ground_truth(
            2,
            st,
            HandoffTrigger::TurnLimit,
            120_000,
            52,
            1_700_000_000_000,
            &rendered,
            Some(&gt),
        );
        assert!(full.contains("created_at_utc: \"2023-11-14 22:13:20 UTC\""));
        assert!(full.contains("git_head_sha: abc1234"));
        assert!(full.contains("Bearer [REDACTED_TOKEN]"));
        assert!(!full.contains("super_secret_token_"));
        assert!(full.contains("## 3. 已尝试但失败 / 已排除的方案"));
        assert!(full.contains("Suggested Skills"));
        assert!(full.contains("## 7. 宿主实时采集的工作区现场"));
        assert!(full.contains("abc1234"));

        // 4. 防循环停滞检测：零代码变更（即便换了待办措辞）
        let r1 = HandoffRecord {
            epoch: 1,
            trigger: HandoffTrigger::TurnLimit,
            status: HandoffTaskStatus::InProgress,
            context_tokens_at_handoff: 120_000,
            steps_at_handoff: 50,
            summary: "s1".into(),
            file_name: "handoff-epoch-001.md".into(),
            fallback_generated: false,
            created_at_ms: 1,
            workspace_diff_hash: Some("hash-a".into()),
            git_head_sha: Some("sha1".into()),
            first_next_step: Some("fix parser edge case".into()),
        };
        let r2_reworded = HandoffRecord {
            epoch: 2,
            first_next_step: Some("resolve completely different wording".into()),
            ..r1.clone()
        };
        assert!(detect_handoff_stagnation(&[r1.clone()], &r2_reworded).is_some());

        // 5. A -> B -> A 震荡检测
        let r2_b = HandoffRecord {
            epoch: 2,
            workspace_diff_hash: Some("hash-b".into()),
            first_next_step: Some("try approach b".into()),
            ..r1.clone()
        };
        let r3_back_to_a = HandoffRecord {
            epoch: 3,
            workspace_diff_hash: Some("hash-a".into()),
            first_next_step: Some("try approach a again".into()),
            ..r1.clone()
        };
        let osc = detect_handoff_stagnation(&[r1.clone(), r2_b.clone()], &r3_back_to_a);
        assert!(osc.as_deref().unwrap_or("").contains("A→B→A"));

        // 6. 连续 3 周期卡在相似首条待办（即便 diff 有轻微抖动）
        let r1_s = HandoffRecord {
            epoch: 1,
            workspace_diff_hash: Some("h1".into()),
            first_next_step: Some("修复 lonewolf 解析器边界测试失败".into()),
            ..r1.clone()
        };
        let r2_s = HandoffRecord {
            epoch: 2,
            workspace_diff_hash: Some("h2".into()),
            first_next_step: Some("修复 lonewolf 解析器边界测试报错".into()),
            ..r1.clone()
        };
        let r3_s = HandoffRecord {
            epoch: 3,
            workspace_diff_hash: Some("h3".into()),
            first_next_step: Some("修复 lonewolf 解析器边界测试问题".into()),
            ..r1.clone()
        };
        assert!(detect_handoff_stagnation(&[r1_s.clone()], &r2_s).is_none());
        let stuck3 = detect_handoff_stagnation(&[r1_s, r2_s], &r3_s);
        assert!(stuck3.as_deref().unwrap_or("").contains("连续 3 个周期"));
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
            git_head_sha: Some("abc1234".into()),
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
