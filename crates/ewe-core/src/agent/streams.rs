//! Agent 流消费、ACP 事件投影与断线续流（`streams`）：
//! - Thread 流（`spawn_turn_stream_consumer*`）：将根事件投影至 `Conversation`，将 ACP `subagent_updated` 与
//!   `scope_session_id`/`scope_tool_call_id` 拍平投影至本 Thread 的 `subagent_runs`（绝不伪造侧栏会话）；
//! - Hosted Subagent 流（`spawn_subagent_stream_consumer`）：将独立 Sheepcote Session 流投影至 `SubagentRun`，
//!   并在运行中被一键 Promote 时依据 `BackendSessionRoute` 原子切流至新 Thread，零丢帧；
//! - `handle_hosted_domain_event`：仅凭 `BackendSessionRoute` 精准分流，零依赖 Sheepcote 侧任何 ewe 字段。

use super::{
    AgentEffortOption, AgentManager, AgentModelOption, BackendSessionRoute, ChatMessage,
    ConversationDiskSnapshot, HandoffRecord, HandoffTaskStatus, HandoffTrigger,
    IdleParentResumePlan, LoneWolfHandoffPhase, MessageRole, PendingPermission, StepLink,
    SubagentCarrier, SystemNoticeLevel, ToolStep, build_emergency_fallback_handoff,
    build_handoff_writing_prompt, build_resume_handoff_section_with_history,
    build_steer_handoff_prompt, check_lonewolf_threshold, cleanup_active_handoff_pointer,
    cleanup_workspace_fallback_handoff, collect_git_ground_truth, detect_handoff_stagnation,
    effective_context_tokens, extract_first_next_step, message_contains_decision_card, module,
    normalize_handoff_markdown_with_ground_truth, now_epoch_ms, parse_fallback_handoff_file,
    prepare_workspace_fallback_handoff_path, read_handoff_file, turn_state_to_step_status,
    write_handoff_files,
};
use crate::{
    bridge::{
        AgentTurnState, Bridge, BridgeBusy, BridgeStream, BridgeStreamFrame, BridgeStreamOutgoing,
        DomainEvent, TurnControlDecision,
    },
    commands::AgentCommandOption,
    orchestrator::{
        OrchestratorEndpoint, SubagentWaitEvent, TurnTokenSpec, orchestrator_mcp_server_spec,
    },
    snapshot::LiveSnapshotStore,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

/// 流式 `text_delta` / `thought_delta` 合并推送时间窗（50–100ms 区间，兼顾跟手度与低 CPU 占用）。
const STREAM_PUBLISH_INTERVAL: Duration = Duration::from_millis(75);

pub type ActiveStreamMap = Arc<Mutex<HashMap<String, mpsc::UnboundedSender<BridgeStreamOutgoing>>>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MirroredDeltaKey {
    scope_sid: Option<String>,
    scope_tc: Option<String>,
    ev_type: String,
    text: String,
}

#[derive(Default)]
struct StreamDeduper {
    seen_from_turn: HashMap<MirroredDeltaKey, usize>,
    seen_from_session: HashMap<MirroredDeltaKey, usize>,
}

impl StreamDeduper {
    fn should_skip(&mut self, from_session_stream: bool, key: MirroredDeltaKey) -> bool {
        let (mine, other) = if from_session_stream {
            (&mut self.seen_from_session, &mut self.seen_from_turn)
        } else {
            (&mut self.seen_from_turn, &mut self.seen_from_session)
        };
        if let Some(count) = other.get_mut(&key) {
            if *count > 1 {
                *count -= 1;
            } else {
                other.remove(&key);
            }
            return true;
        }
        *mine.entry(key).or_insert(0) += 1;
        if mine.len() > 2048 {
            mine.clear();
        }
        false
    }

    fn clear_session_pending(&mut self) {
        self.seen_from_turn.clear();
        self.seen_from_session.clear();
    }
}

/// 持久化 `agent.session_attach` 流句柄表（与每轮 `ActiveStreamMap` 独立，支撑父回合 `idle` 后后台子代理续流）。
#[derive(Clone, Default)]
pub struct SessionStreamMap {
    senders: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<BridgeStreamOutgoing>>>>,
    dedupers: Arc<Mutex<HashMap<String, Arc<Mutex<StreamDeduper>>>>>,
    closed: Arc<Mutex<HashSet<String>>>,
}

impl SessionStreamMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_sender(&self, conversation_id: &str) -> Option<mpsc::UnboundedSender<BridgeStreamOutgoing>> {
        self.senders.lock().unwrap().get(conversation_id).cloned()
    }

    pub fn is_attached(&self, conversation_id: &str) -> bool {
        self.senders.lock().unwrap().contains_key(conversation_id)
    }

    fn insert_sender(
        &self,
        conversation_id: String,
        tx: mpsc::UnboundedSender<BridgeStreamOutgoing>,
    ) -> Option<mpsc::UnboundedSender<BridgeStreamOutgoing>> {
        self.closed.lock().unwrap().remove(&conversation_id);
        self.senders.lock().unwrap().insert(conversation_id, tx)
    }

    fn remove_if_same(
        &self,
        conversation_id: &str,
        tx: &mpsc::UnboundedSender<BridgeStreamOutgoing>,
    ) -> bool {
        let mut guard = self.senders.lock().unwrap();
        if guard
            .get(conversation_id)
            .is_some_and(|cur| cur.same_channel(tx))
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
        self.senders
            .lock()
            .unwrap()
            .get(conversation_id)
            .is_some_and(|cur| cur.same_channel(tx))
    }

    fn deduper_for(&self, conversation_id: &str) -> Arc<Mutex<StreamDeduper>> {
        let mut guard = self.dedupers.lock().unwrap();
        guard
            .entry(conversation_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(StreamDeduper::default())))
            .clone()
    }

    pub fn is_closed(&self, conversation_id: &str) -> bool {
        self.closed.lock().unwrap().contains(conversation_id)
    }

    pub fn reopen(&self, conversation_id: &str) {
        self.closed.lock().unwrap().remove(conversation_id);
    }

    pub fn close(&self, conversation_id: &str) {
        self.closed.lock().unwrap().insert(conversation_id.to_string());
        if let Some(tx) = self.senders.lock().unwrap().remove(conversation_id) {
            let _ = tx.send(BridgeStreamOutgoing::Close);
        }
        self.dedupers.lock().unwrap().remove(conversation_id);
    }
}

struct StreamProjectState {
    thinking_started_at: Option<std::time::Instant>,
    scoped_text_seen: HashSet<String>,
    chunked_subagents: HashSet<String>,
}

impl StreamProjectState {
    fn new() -> Self {
        Self {
            thinking_started_at: None,
            scoped_text_seen: HashSet::new(),
            chunked_subagents: HashSet::new(),
        }
    }
}

enum LoneWolfStreamAction {
    SendSteer {
        backend_session_id: String,
        prompt: String,
    },
    GraceCancel {
        backend_session_id: String,
        turn_id: String,
    },
    CancelForbiddenSubagent {
        backend_session_id: String,
    },
}

enum LoneWolfPostTurnPlan {
    StartHandoffWriting {
        conversation_id: String,
        backend_session_id: String,
        trigger: HandoffTrigger,
        epoch: u32,
        has_decision_card: bool,
        fallback_path: Option<String>,
        model: Option<String>,
        effort: Option<String>,
    },
    RotateAndMaybeResume {
        conversation_id: String,
        record: HandoffRecord,
    },
    EmergencyFallbackAndRotate {
        conversation_id: String,
        trigger: HandoffTrigger,
        epoch: u32,
        reason: String,
    },
}

struct ProjectedOutcome {
    changed: bool,
    saw_terminal: bool,
    should_notify_now: bool,
    saw_subagent_activity: bool,
    resume_plan: Option<IdleParentResumePlan>,
    lonewolf_action: Option<LoneWolfStreamAction>,
}

fn map_subagent_state(
    raw_state: Option<&str>,
    stop_reason: Option<&str>,
    error_message: Option<&str>,
) -> Option<AgentTurnState> {
    if let Some(err) = error_message
        && !err.trim().is_empty()
    {
        return Some(AgentTurnState::Failed);
    }
    match raw_state.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("running" | "working" | "busy" | "in_progress") => Some(AgentTurnState::Running),
        Some("waiting_permission" | "waiting" | "blocked") => {
            Some(AgentTurnState::WaitingPermission)
        }
        Some("completed" | "done" | "finished" | "idle") => match stop_reason
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("cancelled" | "canceled" | "aborted") => Some(AgentTurnState::Cancelled),
            Some("error" | "failed") => Some(AgentTurnState::Failed),
            _ => Some(AgentTurnState::Completed),
        },
        Some("cancelled" | "canceled" | "aborted") => Some(AgentTurnState::Cancelled),
        Some("interrupted") => Some(AgentTurnState::Interrupted),
        Some("failed" | "error") => Some(AgentTurnState::Failed),
        _ => None,
    }
}

pub(crate) fn normalize_tool_kind(raw: Option<&str>) -> String {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("bash" | "shell" | "exec" | "command" | "execute") => "command".into(),
        Some("read" | "read_file" | "view") => "read".into(),
        Some("edit" | "write" | "patch" | "delete" | "move") => "edit".into(),
        Some("search" | "grep" | "search_text") => "search_text".into(),
        Some("glob" | "find" | "search_files") => "search_files".into(),
        Some("web_search" | "search_web") => "search_web".into(),
        Some("fetch" | "web_fetch") => "fetch".into(),
        Some("skill") => "skill".into(),
        Some("subagent" | "agent" | "task") => "subagent".into(),
        Some(other) if !other.is_empty() => other.to_string(),
        _ => "other".into(),
    }
}

pub(crate) fn normalize_tool_status(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "completed" | "done" | "ok" | "success" => "done".into(),
        "failed" | "error" => "failed".into(),
        "cancelled" | "canceled" | "aborted" => "cancelled".into(),
        "waiting_permission" | "blocked" => "blocked".into(),
        _ => "running".into(),
    }
}

fn tool_status_to_turn_state(status: &str) -> AgentTurnState {
    match status.trim().to_ascii_lowercase().as_str() {
        "done" | "completed" => AgentTurnState::Completed,
        "failed" | "error" => AgentTurnState::Failed,
        "cancelled" | "canceled" => AgentTurnState::Cancelled,
        "blocked" | "waiting_permission" => AgentTurnState::WaitingPermission,
        _ => AgentTurnState::Running,
    }
}

pub(crate) fn is_orchestrator_mcp_tool(title: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();
    lower.contains("ewe-orchestrator")
        || lower.contains("thread_spawn")
        || lower.contains("subagent_run")
        || lower.contains("subagent_wait")
        || lower.contains("subagent_message")
        || lower.contains("subagent_cancel")
        || lower.contains("thread_message")
        || lower.contains("thread_cancel")
        || lower.contains("thread_status")
        || lower.contains("handoff_commit")
}

fn is_handoff_commit_tool(title: &str) -> bool {
    title.trim().to_ascii_lowercase().contains("handoff_commit")
}

fn resolve_lonewolf_fallback_path(
    guard: &mut AgentManager,
    conversation_id: &str,
) -> Option<String> {
    let has_orch_mcp = guard
        .session_orchestrator_mcp_entry(conversation_id)
        .and_then(Option::as_ref)
        .is_some();
    if has_orch_mcp {
        return None;
    }
    let cwd = guard
        .conversations
        .get(conversation_id)
        .and_then(|c| c.cwd.clone())?;
    let path = prepare_workspace_fallback_handoff_path(&cwd, conversation_id).ok()?;
    let path_str = path.to_string_lossy().into_owned();
    if let Some(conv) = guard.conversations.get_mut(conversation_id)
        && let Some(ref mut lw) = conv.lone_wolf_state
    {
        lw.workspace_fallback_file = Some(path_str.clone());
    }
    Some(path_str)
}

fn maybe_trigger_lonewolf_midturn(
    guard: &mut AgentManager,
    conversation_id: &str,
    turn_id: &str,
) -> Option<LoneWolfStreamAction> {
    let (is_lw, phase, backend_sid, trigger_opt, grace_exceeded, epoch, ctx_tokens, steps, policy) = {
        let conv = guard.conversations.get(conversation_id)?;
        let Some(ref lw) = conv.lone_wolf_state else {
            return None;
        };
        let policy = conv.effective_lone_wolf_policy();
        let trigger = check_lonewolf_threshold(conv);
        let grace_exceeded = lw.phase == LoneWolfHandoffPhase::HandoffRequested
            && lw.committed_epoch != Some(lw.epoch)
            && lw.steps_since_handoff_req >= policy.steer_grace_steps;
        (
            conv.execution_mode.is_lonewolf(),
            lw.phase,
            conv.backend_session_id.clone(),
            trigger,
            grace_exceeded,
            lw.epoch,
            effective_context_tokens(conv),
            lw.steps_in_epoch,
            policy,
        )
    };
    if !is_lw {
        return None;
    }
    let backend_sid = backend_sid?;
    if phase == LoneWolfHandoffPhase::Working
        && let Some(trigger) = trigger_opt
    {
        let fallback_path = resolve_lonewolf_fallback_path(guard, conversation_id);
        if let Some(conv) = guard.conversations.get_mut(conversation_id)
            && let Some(ref mut lw) = conv.lone_wolf_state
        {
            lw.phase = LoneWolfHandoffPhase::HandoffRequested;
            lw.pending_trigger = Some(trigger);
            lw.steps_since_handoff_req = 0;
            lw.handoff_started_at_ms = Some(now_epoch_ms());
        }
        guard.push_system_notice(
            conversation_id,
            Some(turn_id),
            SystemNoticeLevel::Info,
            &format!(
                "已触发 @lonewolf Handoff（{} · {} tokens / {} 轮），正在引导当前回合收尾并编写 handoff.md…",
                trigger.human_label(),
                ctx_tokens,
                steps
            ),
        );
        let prompt = build_steer_handoff_prompt(
            trigger,
            epoch,
            ctx_tokens,
            steps,
            &policy,
            fallback_path.as_deref(),
        );
        return Some(LoneWolfStreamAction::SendSteer {
            backend_session_id: backend_sid,
            prompt,
        });
    }
    if grace_exceeded {
        guard.mark_internal_handoff_cancel(conversation_id, turn_id);
        return Some(LoneWolfStreamAction::GraceCancel {
            backend_session_id: backend_sid,
            turn_id: turn_id.to_string(),
        });
    }
    None
}

fn mark_lonewolf_pending_handoff_consumed(guard: &mut AgentManager, conversation_id: &str) {
    if let Some(conv) = guard.conversations.get_mut(conversation_id)
        && conv.execution_mode.is_lonewolf()
        && let Some(ref mut lw) = conv.lone_wolf_state
    {
        if lw.phase == LoneWolfHandoffPhase::Resuming {
            lw.phase = LoneWolfHandoffPhase::Working;
            lw.pause_reason = None;
        }
        if lw.phase == LoneWolfHandoffPhase::Working && lw.pending_handoff_epoch.is_some() {
            lw.pending_handoff_epoch = None;
        }
    }
}

fn is_embedded_subagent_tool_call(kind: &str, title: &str, input_summary: Option<&str>) -> bool {
    if is_orchestrator_mcp_tool(title) {
        return false;
    }
    if kind == "subagent" {
        return true;
    }
    let lower = title.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "agent" | "task" | "subagent")
        || lower.starts_with("agent:")
        || lower.starts_with("task:")
        || lower.starts_with("subagent:")
    {
        return true;
    }
    if let Some(input) = input_summary
        && let Ok(val) = serde_json::from_str::<Value>(input)
        && val.get("subagent_type").and_then(Value::as_str).is_some()
    {
        return true;
    }
    false
}

fn parse_subagent_input(
    title: &str,
    input_summary: Option<&str>,
) -> (String, Option<String>, Option<String>) {
    if let Some(raw) = input_summary
        && let Ok(val) = serde_json::from_str::<Value>(raw)
    {
        let desc = val
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let role = val
            .get("subagent_type")
            .or_else(|| val.get("role"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let prompt = val
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let final_title = desc.unwrap_or_else(|| title.to_string());
        return (final_title, role, prompt);
    }
    (title.to_string(), None, None)
}

pub(crate) fn pick_ready_profile(profiles_resp: &Value) -> Option<(String, Option<String>)> {
    let items = profiles_resp.get("items")?.as_array()?;
    let pick = items
        .iter()
        .find(|p| {
            p.get("available").and_then(Value::as_bool) == Some(true)
                && p.get("auth_status").and_then(Value::as_str) != Some("unauthenticated")
        })
        .or_else(|| {
            items
                .iter()
                .find(|p| p.get("available").and_then(Value::as_bool) == Some(true))
        })?;
    let pid = pick.get("profile_id")?.as_str()?.to_string();
    let mid = pick
        .get("machine_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some((pid, mid))
}

fn extract_models_from_event(event: &Value) -> (Option<String>, Vec<AgentModelOption>) {
    let current = event
        .get("current_model_id")
        .or_else(|| event.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut models = Vec::new();
    if let Some(arr) = event.get("available_models").and_then(Value::as_array) {
        for item in arr {
            let Some(id) = item
                .get("model_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_string();
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string);
            models.push(AgentModelOption {
                model_id: id.to_string(),
                name,
                description,
            });
        }
    }
    if let Some(opts) = event.get("config_options").and_then(Value::as_array) {
        for opt in opts {
            if opt.get("category").and_then(Value::as_str) != Some("model")
                && opt.get("id").and_then(Value::as_str) != Some("model")
            {
                continue;
            }
            if let Some(values) = opt.get("options").and_then(Value::as_array) {
                for item in values {
                    let Some(id) = item
                        .get("value")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    if models.iter().any(|m| m.model_id == id) {
                        continue;
                    }
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(id)
                        .to_string();
                    let description = item
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    models.push(AgentModelOption {
                        model_id: id.to_string(),
                        name,
                        description,
                    });
                }
            }
        }
    }
    (current, models)
}

fn extract_efforts_from_event(event: &Value) -> (Option<String>, Vec<AgentEffortOption>) {
    let mut current = event
        .get("current_effort")
        .or_else(|| event.get("effort"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut efforts = Vec::new();
    if let Some(arr) = event.get("available_efforts").and_then(Value::as_array) {
        for item in arr {
            let Some(val) = item
                .get("value")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(val)
                .to_string();
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string);
            efforts.push(AgentEffortOption {
                value: val.to_string(),
                name,
                description,
            });
        }
    }
    if let Some(opts) = event.get("config_options").and_then(Value::as_array) {
        for opt in opts {
            let cat = opt.get("category").and_then(Value::as_str).unwrap_or("");
            let oid = opt.get("id").and_then(Value::as_str).unwrap_or("");
            if !matches!(
                cat,
                "thought_level" | "reasoning_effort" | "effort" | "thinking"
            ) && !matches!(oid, "thought_level" | "reasoning_effort" | "effort" | "thinking")
            {
                continue;
            }
            if current.is_none() {
                current = opt
                    .get("current_value")
                    .or_else(|| opt.get("currentValue"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            if let Some(values) = opt.get("options").and_then(Value::as_array) {
                for item in values {
                    let Some(val) = item
                        .get("value")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    if efforts.iter().any(|e| e.value == val) {
                        continue;
                    }
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(val)
                        .to_string();
                    let description = item
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    efforts.push(AgentEffortOption {
                        value: val.to_string(),
                        name,
                        description,
                    });
                }
            }
        }
    }
    (current, efforts)
}

fn extract_commands_from_event(event: &Value) -> Vec<AgentCommandOption> {
    let Some(arr) = event
        .get("available_commands")
        .or_else(|| event.get("commands"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut commands = Vec::new();
    for item in arr {
        let Some(name) = item
            .get("name")
            .and_then(Value::as_str)
            .map(|s| s.trim().trim_start_matches('/'))
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if commands
            .iter()
            .any(|c: &AgentCommandOption| c.name.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let input_hint = item
            .get("input_hint")
            .or_else(|| item.get("inputHint"))
            .or_else(|| item.get("input").and_then(|i| i.get("hint")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let kind = item
            .get("kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let source = item
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| Some("agent".to_string()));
        let path = item
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        commands.push(AgentCommandOption {
            name: name.to_string(),
            description,
            input_hint,
            kind,
            source,
            path,
        });
    }
    commands
}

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
        lonewolf_action: None,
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

    if let Some(dedup) = deduper {
        let is_mirrored_delta = matches!(
            ev_type,
            "text_delta"
                | "thought_delta"
                | "thinking_delta"
                | "tool_call_content_chunk"
                | "user_message_chunk"
        ) && is_scoped;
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

    // 1. ACP `subagent_updated`：无论单层还是嵌套孙代理，显式拍平归入根 Thread 的 `subagent_runs`
    if ev_type == "subagent_updated" {
        if let Some(child_sid) = event
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let meta_tc = event
                .get("meta")
                .and_then(|m| {
                    m.get("parentToolCallId")
                        .or_else(|| m.get("parent_tool_call_id"))
                })
                .and_then(Value::as_str)
                .or(scope_tc_id.as_deref());
            let title = event.get("title").and_then(Value::as_str);
            let role_label = event.get("description").and_then(Value::as_str);
            let cwd = event.get("cwd").and_then(Value::as_str);
            let can_cancel = event.get("can_cancel").and_then(Value::as_bool);
            let sub_state = map_subagent_state(
                event.get("state").and_then(Value::as_str),
                event.get("stop_reason").and_then(Value::as_str),
                event.get("error_message").and_then(Value::as_str),
            );
            let error_message = event.get("error_message").and_then(Value::as_str);
            let bg = event.get("background").and_then(Value::as_bool);
            let run_id = guard.upsert_embedded_subagent_run(
                root_conv_id,
                turn_id,
                Some(child_sid),
                meta_tc,
                title,
                role_label,
                cwd,
                can_cancel,
                sub_state,
                error_message,
                bg,
                None,
            );
            if let Some(tc_id) = meta_tc {
                guard.link_tool_step(
                    root_conv_id,
                    turn_id,
                    tc_id,
                    StepLink::Subagent { run_id },
                );
                if let Some(st) = sub_state {
                    guard.set_latest_tool_step_status(
                        root_conv_id,
                        tc_id,
                        turn_state_to_step_status(st),
                    );
                }
            }
            outcome.changed = true;
            outcome.saw_subagent_activity = true;
            if guard
                .conversations
                .get(root_conv_id)
                .is_some_and(|c| c.execution_mode.is_lonewolf())
                && can_cancel == Some(true)
                && matches!(
                    sub_state,
                    None | Some(AgentTurnState::Running | AgentTurnState::WaitingPermission)
                )
            {
                let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                    TurnControlDecision::CancelSubagent {
                        session_id: child_sid.to_string(),
                        reason: Some("lonewolf_subagent_forbidden".to_string()),
                    },
                ));
                if let Some(ref bsid) = root_backend_sid {
                    outcome.lonewolf_action = Some(LoneWolfStreamAction::CancelForbiddenSubagent {
                        backend_session_id: bsid.clone(),
                    });
                }
            }
        }
        return outcome;
    }

    // 2. Scoped ACP 事件路由至对应的 Embedded SubagentRun
    let scoped_run_id: Option<String> = if let Some(ref child_sid) = scope_sid {
        let rid = guard.upsert_embedded_subagent_run(
            root_conv_id,
            turn_id,
            Some(child_sid),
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
            guard.link_tool_step(
                root_conv_id,
                turn_id,
                ptc,
                StepLink::Subagent {
                    run_id: rid.clone(),
                },
            );
        }
        Some(rid)
    } else if let Some(ref ptc) = scope_tc_id {
        let rid = guard.upsert_embedded_subagent_run(
            root_conv_id,
            turn_id,
            None,
            Some(ptc),
            Some(ptc),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        guard.link_tool_step(
            root_conv_id,
            turn_id,
            ptc,
            StepLink::Subagent {
                run_id: rid.clone(),
            },
        );
        Some(rid)
    } else {
        None
    };

    match ev_type {
        "session_bound" | "config_updated" if scoped_run_id.is_none() => {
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
            let available_commands = extract_commands_from_event(event);
            if !available_commands.is_empty() {
                guard.set_session_commands(root_conv_id, available_commands);
                outcome.changed = true;
            }
        }
        "available_commands_updated" if scoped_run_id.is_none() => {
            let available_commands = extract_commands_from_event(event);
            if !available_commands.is_empty() {
                guard.set_session_commands(root_conv_id, available_commands);
                outcome.changed = true;
            }
        }
        "user_message" if scoped_run_id.is_some() => {
            if let (Some(rid), Some(text)) = (
                scoped_run_id.as_deref(),
                event.get("text").and_then(Value::as_str),
            ) && let Some(run) = guard.get_subagent_run_mut(root_conv_id, rid)
            {
                let msg_id = event
                    .get("message_id")
                    .and_then(Value::as_str)
                    .map(|id| format!("msg-u-{id}"))
                    .unwrap_or_else(|| format!("msg-u-{}", run.transcript.len() + 1));
                if let Some(existing) = run.transcript.iter_mut().find(|m| m.id == msg_id) {
                    existing.content = text.to_string();
                } else {
                    run.transcript.push(ChatMessage {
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
                        invoked_skills: Vec::new(),
                        invoked_command: None,
                        model_provenance: None,
                        session_message: None,
                        handoff_record: None,
                    });
                }
                outcome.changed = true;
            }
        }
        "thought_delta" | "thinking_delta" => {
            let text = event
                .get("text")
                .or_else(|| event.get("thinking"))
                .and_then(Value::as_str);
            if let Some(text) = text {
                if let Some(ref rid) = scoped_run_id {
                    guard.append_subagent_thinking(root_conv_id, rid, turn_id, text);
                } else {
                    let duration = if !from_session_stream {
                        let started = state
                            .thinking_started_at
                            .get_or_insert_with(std::time::Instant::now);
                        Some(started.elapsed().as_millis() as u64)
                    } else {
                        None
                    };
                    guard.append_assistant_thinking(root_conv_id, turn_id, text, duration);
                }
                outcome.changed = true;
            }
        }
        "thought_replaced" => {
            if let Some(text) = event.get("text").and_then(Value::as_str) {
                if let Some(ref rid) = scoped_run_id {
                    guard.append_subagent_thinking(root_conv_id, rid, turn_id, text);
                } else {
                    guard.replace_assistant_thinking(root_conv_id, turn_id, text);
                }
                outcome.changed = true;
            }
        }
        "text_delta" => {
            if let Some(ref rid) = scoped_run_id {
                state.scoped_text_seen.insert(rid.clone());
                if let Some(ref ptc) = scope_tc_id {
                    state.scoped_text_seen.insert(ptc.clone());
                }
                if let Some(text) = event.get("text").and_then(Value::as_str) {
                    guard.append_subagent_delta(root_conv_id, rid, turn_id, text);
                    outcome.changed = true;
                }
            } else {
                if let Some(started) = state.thinking_started_at.take() {
                    guard.set_thinking_duration(
                        root_conv_id,
                        turn_id,
                        started.elapsed().as_millis() as u64,
                    );
                }
                if let Some(text) = event.get("text").and_then(Value::as_str) {
                    guard.append_assistant_delta(root_conv_id, turn_id, text);
                    if !text.trim().is_empty() {
                        mark_lonewolf_pending_handoff_consumed(guard, root_conv_id);
                        if let Some(conv) = guard.conversations.get_mut(root_conv_id)
                            && conv.execution_mode.is_lonewolf()
                            && let Some(ref mut lw) = conv.lone_wolf_state
                            && lw.phase == LoneWolfHandoffPhase::Working
                            && !lw.assistant_segment_counted
                        {
                            lw.steps_in_epoch = lw.steps_in_epoch.saturating_add(1);
                            lw.assistant_segment_counted = true;
                            lw.tool_batch_counted = false;
                        }
                        if outcome.lonewolf_action.is_none() {
                            outcome.lonewolf_action =
                                maybe_trigger_lonewolf_midturn(guard, root_conv_id, turn_id);
                        }
                    }
                    outcome.changed = true;
                }
            }
        }
        "text_replaced" => {
            if let Some(text) = event.get("text").and_then(Value::as_str) {
                if let Some(ref rid) = scoped_run_id {
                    state.scoped_text_seen.insert(rid.clone());
                    guard.replace_subagent_text(root_conv_id, rid, turn_id, text);
                } else {
                    guard.replace_assistant_text(root_conv_id, turn_id, text);
                    if !text.trim().is_empty() {
                        mark_lonewolf_pending_handoff_consumed(guard, root_conv_id);
                        if let Some(conv) = guard.conversations.get_mut(root_conv_id)
                            && conv.execution_mode.is_lonewolf()
                            && let Some(ref mut lw) = conv.lone_wolf_state
                            && lw.phase == LoneWolfHandoffPhase::Working
                            && !lw.assistant_segment_counted
                        {
                            lw.steps_in_epoch = lw.steps_in_epoch.saturating_add(1);
                            lw.assistant_segment_counted = true;
                            lw.tool_batch_counted = false;
                        }
                        if outcome.lonewolf_action.is_none() {
                            outcome.lonewolf_action =
                                maybe_trigger_lonewolf_midturn(guard, root_conv_id, turn_id);
                        }
                    }
                }
                outcome.changed = true;
            }
        }
        "tool_call_content_chunk" => {
            if let (Some(tc_id), Some(text)) = (
                event.get("tool_call_id").and_then(Value::as_str),
                event.get("text").and_then(Value::as_str),
            ) {
                if let Some(ref rid) = scoped_run_id {
                    guard.append_subagent_tool_output(root_conv_id, rid, turn_id, tc_id, text);
                    outcome.changed = true;
                } else if let Some((step_kind, link)) =
                    guard.append_tool_step_output(root_conv_id, turn_id, tc_id, text)
                {
                    if step_kind == "subagent"
                        && !state.scoped_text_seen.contains(tc_id)
                        && let Some(StepLink::Subagent { run_id }) = link
                        && !state.scoped_text_seen.contains(&run_id)
                    {
                        state.chunked_subagents.insert(tc_id.to_string());
                        guard.append_subagent_delta(root_conv_id, &run_id, turn_id, text);
                    }
                    outcome.changed = true;
                }
            }
        }
        "tool_call" => {
            if scoped_run_id.is_none()
                && let Some(started) = state.thinking_started_at.take()
            {
                guard.set_thinking_duration(
                    root_conv_id,
                    turn_id,
                    started.elapsed().as_millis() as u64,
                );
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
            let status = normalize_tool_status(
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

            if let Some(ref rid) = scoped_run_id {
                guard.upsert_subagent_tool_step(
                    root_conv_id,
                    rid,
                    turn_id,
                    ToolStep {
                        id: tool_id,
                        kind,
                        label: title,
                        target,
                        command,
                        output,
                        status,
                        ..Default::default()
                    },
                );
                outcome.changed = true;
                return outcome;
            }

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

            let mut link = None;
            if let Some(ref_sid) = session_refs.first() {
                kind = "subagent".into();
                let rid = guard.upsert_embedded_subagent_run(
                    root_conv_id,
                    turn_id,
                    Some(ref_sid),
                    tool_id.as_deref(),
                    Some(&title),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                );
                link = Some(StepLink::Subagent { run_id: rid });
                outcome.saw_subagent_activity = true;
            } else if is_embedded_subagent_tool_call(&kind, &title, command.as_deref()) {
                kind = "subagent".into();
                if let Some(ref tc_id) = tool_id {
                    let (parsed_title, role_label, prompt) =
                        parse_subagent_input(&title, command.as_deref());
                    let mapped_state = tool_status_to_turn_state(&status);
                    let rid = guard.upsert_embedded_subagent_run(
                        root_conv_id,
                        turn_id,
                        None,
                        Some(tc_id),
                        Some(&parsed_title),
                        role_label.as_deref(),
                        None,
                        None,
                        Some(mapped_state),
                        None,
                        None,
                        prompt.as_deref(),
                    );
                    if let Some(ref out) = output
                        && !out.trim().is_empty()
                        && !state.scoped_text_seen.contains(tc_id)
                        && !state.chunked_subagents.contains(tc_id)
                    {
                        guard.replace_subagent_text(root_conv_id, &rid, turn_id, out);
                    }
                    link = Some(StepLink::Subagent { run_id: rid });
                    outcome.saw_subagent_activity = true;
                }
            }

            guard.upsert_tool_step(
                root_conv_id,
                turn_id,
                ToolStep {
                    id: tool_id.clone(),
                    kind,
                    label: title.clone(),
                    target,
                    command,
                    output,
                    status: status.clone(),
                    link,
                    ..Default::default()
                },
            );
            mark_lonewolf_pending_handoff_consumed(guard, root_conv_id);
            if let Some(conv) = guard.conversations.get_mut(root_conv_id)
                && conv.execution_mode.is_lonewolf()
                && let Some(ref mut lw) = conv.lone_wolf_state
            {
                let clean_tool_id = tool_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
                let is_terminal_status = matches!(
                    status.as_str(),
                    "completed" | "done" | "failed" | "error" | "cancelled"
                );
                let is_new_call = match clean_tool_id {
                    Some(id) => lw.seen_tool_call_ids.insert(id.to_string()),
                    None => status == "running",
                };
                if is_new_call {
                    match lw.phase {
                        LoneWolfHandoffPhase::Working => {
                            // 同一推理轮次的「文本 + 并行工具批次」合并为 1 轮，仅在无前导文本且无活跃批次时 +1
                            if !lw.assistant_segment_counted && !lw.tool_batch_counted {
                                lw.steps_in_epoch = lw.steps_in_epoch.saturating_add(1);
                            }
                            lw.assistant_segment_counted = false;
                            if !is_terminal_status {
                                lw.tool_batch_counted = true;
                                if let Some(id) = clean_tool_id {
                                    lw.active_tool_call_ids.insert(id.to_string());
                                }
                            }
                        }
                        LoneWolfHandoffPhase::HandoffRequested
                            if !is_handoff_commit_tool(&title) =>
                        {
                            lw.steps_since_handoff_req =
                                lw.steps_since_handoff_req.saturating_add(1);
                        }
                        _ => {}
                    }
                }
                if is_terminal_status {
                    if let Some(id) = clean_tool_id {
                        lw.active_tool_call_ids.remove(id);
                    }
                    if lw.active_tool_call_ids.is_empty() {
                        lw.tool_batch_counted = false;
                    }
                }
            }
            if outcome.lonewolf_action.is_none() {
                outcome.lonewolf_action =
                    maybe_trigger_lonewolf_midturn(guard, root_conv_id, turn_id);
            }
            outcome.changed = true;
        }
        "state_updated" => {
            if let Some(ref rid) = scoped_run_id {
                let raw_state = event.get("state").and_then(Value::as_str);
                let stop_reason = event.get("stop_reason").and_then(Value::as_str);
                let error_message = event
                    .get("error_message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let Some(mapped) =
                    map_subagent_state(raw_state, stop_reason, error_message.as_deref())
                {
                    guard.set_subagent_state(root_conv_id, rid, mapped, error_message);
                    outcome.changed = true;
                    outcome.should_notify_now = true;
                }
            }
        }
        "usage" | "token_usage" if scoped_run_id.is_none() => {
            if let Some(conv) = guard.conversations.get_mut(root_conv_id) {
                if let Some(v) = event.get("input_tokens").and_then(Value::as_u64) {
                    conv.input_tokens = v;
                }
                if let Some(v) = event.get("output_tokens").and_then(Value::as_u64) {
                    conv.output_tokens = v;
                }
                if let Some(v) = event.get("cache_read_tokens").and_then(Value::as_u64) {
                    conv.cache_read_tokens = v;
                }
                if let Some(v) = event.get("cache_write_tokens").and_then(Value::as_u64) {
                    conv.cache_write_tokens = v;
                }
                if let Some(v) = event.get("context_tokens").and_then(Value::as_u64) {
                    conv.context_tokens = v;
                }
                if let Some(v) = event.get("context_window").and_then(Value::as_u64) {
                    conv.context_window = Some(v);
                }
                outcome.changed = true;
            }
            if outcome.lonewolf_action.is_none() {
                outcome.lonewolf_action =
                    maybe_trigger_lonewolf_midturn(guard, root_conv_id, turn_id);
            }
        }
        "permission_requested" => {
            let request_id = event
                .get("request_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let title = event
                .get("title")
                .or_else(|| event.get("summary"))
                .and_then(Value::as_str)
                .unwrap_or("Tool permission")
                .to_string();
            let kind = event.get("kind").and_then(Value::as_str);
            let options: Vec<String> = event
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|o| {
                            o.as_str()
                                .or_else(|| o.get("name").and_then(Value::as_str))
                                .or_else(|| o.get("option_id").and_then(Value::as_str))
                                .map(str::to_string)
                        })
                        .collect()
                })
                .unwrap_or_default();

            // 硬拦截 1：只读 Bot 禁写工具直接自动拒绝
            let disallowed = guard.disallowed_tools(root_conv_id).to_vec();
            if scoped_run_id.is_none() && module::is_tool_disallowed(&disallowed, kind, &title) {
                let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                    TurnControlDecision::PermissionResponse {
                        request_id,
                        allow: false,
                        option_id: None,
                        remember: Some(false),
                    },
                ));
                guard.push_system_notice(
                    root_conv_id,
                    Some(turn_id),
                    SystemNoticeLevel::Warning,
                    &format!("已按只读 Bot 约束自动拦截写入类工具请求：{title}"),
                );
                outcome.changed = true;
                outcome.should_notify_now = true;
                return outcome;
            }

            // 硬拦截 2：不可绕过的高危命令黑名单（Auto / Accept Edits 均拒绝自动放行）
            if module::is_hard_denied_dangerous_command(&title) {
                let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                    TurnControlDecision::PermissionResponse {
                        request_id,
                        allow: false,
                        option_id: None,
                        remember: Some(false),
                    },
                ));
                guard.push_system_notice(
                    root_conv_id,
                    Some(turn_id),
                    SystemNoticeLevel::Warning,
                    &format!("已按安全黑名单拦截高危命令请求：{title}"),
                );
                outcome.changed = true;
                outcome.should_notify_now = true;
                return outcome;
            }

            // Accept Edits 挡位：仅对校验通过的工作区内编辑/安全测试命令自动放行，其余 fail-closed 保留待审批
            if scoped_run_id.is_none()
                && let Some(conv) = guard.get(root_conv_id)
                && module::PermissionTier::resolve(conv.scope, &conv.permission_mode)
                    == module::PermissionTier::AcceptEdits
                && module::should_auto_approve_for_accept_edits(&title, conv.cwd.as_deref())
            {
                let _ = tx.send(BridgeStreamOutgoing::TurnDecision(
                    TurnControlDecision::PermissionResponse {
                        request_id,
                        allow: true,
                        option_id: None,
                        remember: Some(false),
                    },
                ));
                outcome.changed = true;
                return outcome;
            }

            if !request_id.is_empty() {
                let perm = PendingPermission {
                    request_id,
                    conversation_id: root_conv_id.to_string(),
                    turn_id: turn_id.to_string(),
                    channel,
                    summary: title,
                    options,
                    subagent_run_id: scoped_run_id.clone(),
                };
                if let Some(ref rid) = scoped_run_id {
                    guard.push_subagent_permission(root_conv_id, rid, perm);
                } else {
                    guard.push_pending_permission(root_conv_id, perm);
                }
                outcome.changed = true;
                outcome.should_notify_now = true;
            }
        }
        "permission_resolved" => {
            if let Some(req_id) = event.get("request_id").and_then(Value::as_str) {
                if let Some(ref rid) = scoped_run_id {
                    guard.resolve_subagent_permission(root_conv_id, rid, req_id);
                } else {
                    guard.resolve_permission(root_conv_id, req_id);
                }
                outcome.changed = true;
                outcome.should_notify_now = true;
            }
        }
        "extension_ui_notify" | "notice" | "system_notice" if scoped_run_id.is_none() => {
            if let Some(msg) = event
                .get("message")
                .or_else(|| event.get("text"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let level = SystemNoticeLevel::from_str_lossy(
                    event.get("level").and_then(Value::as_str),
                );
                guard.push_system_notice(root_conv_id, Some(turn_id), level, msg);
                outcome.changed = true;
                outcome.should_notify_now = true;
            }
        }
        "events_truncated" | "replay_truncated" if scoped_run_id.is_none() => {
            if guard.get(root_conv_id).is_some_and(|c| !c.history_incomplete) {
                guard.mark_history_incomplete(root_conv_id, true);
                guard.push_system_notice(
                    root_conv_id,
                    Some(turn_id),
                    SystemNoticeLevel::Warning,
                    "部分历史已过期，仅恢复仍可回放的输出。",
                );
                outcome.changed = true;
                outcome.should_notify_now = true;
            }
        }
        "turn_completed" | "completed" if scoped_run_id.is_none() => {
            guard.converge_embedded_subagents(root_conv_id, turn_id, AgentTurnState::Completed);
            mark_lonewolf_pending_handoff_consumed(guard, root_conv_id);
            if let Some(conv) = guard.conversations.get_mut(root_conv_id)
                && conv.execution_mode.is_lonewolf()
                && let Some(ref mut lw) = conv.lone_wolf_state
            {
                if lw.phase == LoneWolfHandoffPhase::Working
                    && !lw.assistant_segment_counted
                    && conv.messages.iter().rev().any(|m| {
                        m.role == MessageRole::Assistant
                            && m.turn_id.as_deref() == Some(turn_id)
                            && !m.content.trim().is_empty()
                    })
                {
                    lw.steps_in_epoch = lw.steps_in_epoch.saturating_add(1);
                }
                lw.assistant_segment_counted = false;
                lw.tool_batch_counted = false;
                lw.active_tool_call_ids.clear();
            }
            guard.set_turn_state(root_conv_id, AgentTurnState::Completed);
            outcome.changed = true;
            outcome.saw_terminal = true;
            outcome.should_notify_now = true;
        }
        "turn_cancelled" | "cancelled" if scoped_run_id.is_none() => {
            let resolved = guard.resolve_turn_cancelled_state(root_conv_id, turn_id);
            guard.set_turn_state(root_conv_id, resolved);
            outcome.changed = true;
            outcome.saw_terminal = true;
            outcome.should_notify_now = true;
        }
        "turn_failed" | "failed" | "error" if scoped_run_id.is_none() => {
            let msg = event
                .get("message")
                .or_else(|| event.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("Agent turn failed");
            guard.converge_embedded_subagents(root_conv_id, turn_id, AgentTurnState::Failed);
            guard.push_system_notice(
                root_conv_id,
                Some(turn_id),
                SystemNoticeLevel::Error,
                msg,
            );
            guard.set_turn_state(root_conv_id, AgentTurnState::Failed);
            outcome.changed = true;
            outcome.saw_terminal = true;
            outcome.should_notify_now = true;
        }
        _ => {}
    }

    outcome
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
    orchestrator: Option<Arc<OrchestratorEndpoint>>,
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
        let mut last_publish: Option<tokio::time::Instant> = None;
        let mut dirty_publish = false;
        let mut flush_timer = Box::pin(tokio::time::sleep(STREAM_PUBLISH_INTERVAL));
        let mut pending_save: Option<tokio::sync::oneshot::Receiver<()>> = None;
        let mut proj_state = StreamProjectState::new();
        let mut session_attach_requested = false;
        loop {
            let frame = tokio::select! {
                biased;
                _ = &mut flush_timer, if dirty_publish => {
                    let flushed = {
                        let guard = manager.lock().unwrap();
                        if !active_streams
                            .lock()
                            .unwrap()
                            .get(&conversation_id)
                            .is_some_and(|current| current.same_channel(&tx))
                        {
                            return;
                        }
                        guard.sync_snapshot(&mut snapshots.lock().unwrap());
                        true
                    };
                    dirty_publish = false;
                    last_publish = Some(tokio::time::Instant::now());
                    if flushed {
                        on_changed();
                    }
                    continue;
                }
                maybe_frame = rx.recv() => {
                    match maybe_frame {
                        Some(f) => f,
                        None => break,
                    }
                }
            };
            match frame {
                BridgeStreamFrame::Data(bytes) => {
                    let Ok(env) = serde_json::from_slice::<Value>(&bytes) else {
                        continue;
                    };
                    let event = env.get("event").unwrap_or(&env);
                    let Some(ev_type) = event.get("type").and_then(Value::as_str) else {
                        continue;
                    };
                    let mut disk_snapshot: Option<ConversationDiskSnapshot> = None;
                    let saw_terminal;
                    let mut should_notify_now;
                    let saw_subagent_activity;
                    let mut resume_plan: Option<IdleParentResumePlan>;
                    let mut lw_action: Option<LoneWolfStreamAction>;
                    {
                        let mut guard = manager.lock().unwrap();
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
                        lw_action = outcome.lonewolf_action;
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
                            let now = tokio::time::Instant::now();
                            let within_window = is_delta
                                && !saw_terminal
                                && !should_notify_now
                                && last_publish
                                    .is_some_and(|t| now.saturating_duration_since(t) < STREAM_PUBLISH_INTERVAL);
                            if within_window {
                                if !dirty_publish {
                                    let elapsed = now.saturating_duration_since(last_publish.unwrap());
                                    let remaining = STREAM_PUBLISH_INTERVAL.saturating_sub(elapsed);
                                    flush_timer.as_mut().reset(now + remaining);
                                    dirty_publish = true;
                                }
                            } else {
                                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                dirty_publish = false;
                                last_publish = Some(now);
                                should_notify_now = true;
                            }
                        }
                    }
                    if let Some(snapshot) = disk_snapshot {
                        let done_rx = snapshot.persist_async();
                        if ev_type.starts_with("permission_") {
                            let _ = done_rx.await;
                            pending_save = None;
                        } else {
                            pending_save = Some(done_rx);
                        }
                    }
                    if saw_subagent_activity
                        && !session_attach_requested
                        && let (Some(br), Some(sstreams)) =
                            (bridge.as_ref(), session_streams.as_ref())
                        && !sstreams.is_attached(&conversation_id)
                    {
                        session_attach_requested = true;
                        let cid = conversation_id.clone();
                        let br_clone = Arc::clone(br);
                        let mgr = Arc::clone(&manager);
                        let snaps = Arc::clone(&snapshots);
                        let sm = sstreams.clone();
                        let notify = Arc::clone(&on_changed);
                        tokio::spawn(async move {
                            let _ = ensure_session_stream(cid, br_clone, mgr, snaps, sm, notify).await;
                        });
                    }
                    if should_notify_now {
                        on_changed();
                    }
                    if let (Some(plan), Some(br)) = (resume_plan.take(), bridge.as_ref()) {
                        let br = Arc::clone(br);
                        let mgr = Arc::clone(&manager);
                        let snaps = Arc::clone(&snapshots);
                        let streams = Arc::clone(&active_streams);
                        let orch = orchestrator.clone();
                        let notify = Arc::clone(&on_changed);
                        tokio::spawn(async move {
                            execute_idle_parent_auto_resume(
                                plan, br, mgr, snaps, streams, orch, notify,
                            )
                            .await;
                        });
                    }
                    if let (Some(action), Some(br)) = (lw_action.take(), bridge.as_ref()) {
                        let br = Arc::clone(br);
                        tokio::spawn(async move {
                            match action {
                                LoneWolfStreamAction::SendSteer {
                                    backend_session_id,
                                    prompt,
                                } => {
                                    if let Err(err) = br
                                        .rpc(
                                            "agent.turn_steer",
                                            json!({
                                                "session_id": backend_session_id,
                                                "delivery": "steer",
                                                "prompt": [{ "type": "text", "text": prompt }],
                                            }),
                                        )
                                        .await
                                    {
                                        log::warn!(
                                            "[lonewolf] agent.turn_steer 软收尾失败（将由宽限安全阀或回合边界接管）: {err}"
                                        );
                                    }
                                }
                                LoneWolfStreamAction::GraceCancel {
                                    backend_session_id,
                                    turn_id,
                                } => {
                                    let _ = br
                                        .rpc(
                                            "agent.turn_cancel",
                                            json!({
                                                "session_id": backend_session_id,
                                                "turn_id": turn_id,
                                                "reason": "lonewolf_handoff_grace_exceeded",
                                            }),
                                        )
                                        .await;
                                }
                                LoneWolfStreamAction::CancelForbiddenSubagent {
                                    backend_session_id,
                                    ..
                                } => {
                                    let _ = br
                                        .rpc(
                                            "agent.turn_steer",
                                            json!({
                                                "session_id": backend_session_id,
                                                "delivery": "steer",
                                                "prompt": [{
                                                    "type": "text",
                                                    "text": "[系统纠正] 当前为 @lonewolf 独狼模式，严禁派发任何 Subagent。已取消刚才的子代理调用，请由你本人直接完成该步骤。",
                                                }],
                                            }),
                                        )
                                        .await;
                                }
                            }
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
        // Turn 结束立即吊销对应 Orchestrator Turn Token 并清空句柄文件
        if let Some(ref orch) = orchestrator {
            orch.revoke_turn_token(&conversation_id, Some(&turn_id));
        }
        let mut should_notify = false;
        let post_close_resume: Option<IdleParentResumePlan>;
        let post_turn_lonewolf: Option<LoneWolfPostTurnPlan>;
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
                    .is_some_and(|c| c.awaiting_subagents_resume)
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
            post_turn_lonewolf =
                plan_lonewolf_post_turn(&mut guard, &conversation_id, &turn_id, orchestrator.as_deref());
            if post_turn_lonewolf.is_some() {
                guard.save_to_disk();
                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                should_notify = true;
            }
        }
        if should_notify {
            on_changed();
        }
        if let (Some(plan), Some(br)) = (post_close_resume, bridge.clone()) {
            let mgr = Arc::clone(&manager);
            let snaps = Arc::clone(&snapshots);
            let streams = Arc::clone(&active_streams);
            let orch = orchestrator.clone();
            let notify = Arc::clone(&on_changed);
            tokio::spawn(async move {
                execute_idle_parent_auto_resume(
                    plan, br, mgr, snaps, streams, orch, notify,
                )
                .await;
            });
        }
        if let (Some(lw_plan), Some(br)) = (post_turn_lonewolf, bridge) {
            tokio::spawn(async move {
                execute_lonewolf_post_turn_plan(
                    lw_plan,
                    br,
                    manager,
                    snapshots,
                    active_streams,
                    session_streams,
                    orchestrator,
                    on_changed,
                )
                .await;
            });
        }
    });
}

/// 启动 Hosted Subagent 专属流消费任务：
/// - 将流事件实时投影到父 Thread 的 `subagent_runs[run_id]`；
/// - 若运行期间被用户一键 Promote，每帧按 `BackendSessionRoute` 动态解析目标，无缝原子切流到新 Thread，零丢帧；
/// - 终态或待审批时通过 `orchestrator` 唤醒同步等待器，并在全部 Hosted Subagent 终态后唤醒待命父 Thread。
#[allow(clippy::too_many_arguments)]
pub fn spawn_subagent_stream_consumer(
    parent_conversation_id: String,
    run_id: String,
    backend_session_id: String,
    turn_id: String,
    stream: BridgeStream,
    bridge: Option<Arc<dyn Bridge>>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    active_streams: ActiveStreamMap,
    orchestrator: Option<Arc<OrchestratorEndpoint>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) {
    let stream_key = subagent_stream_key(&run_id);
    let (channel, tx, mut rx) = stream.into_split();
    {
        let mut guard = manager.lock().unwrap();
        if let Some(old_tx) = active_streams
            .lock()
            .unwrap()
            .insert(stream_key.clone(), tx.clone())
        {
            let _ = old_tx.send(BridgeStreamOutgoing::Close);
        }
        if let Some(run) = guard.get_subagent_run_mut(&parent_conversation_id, &run_id)
            && let SubagentCarrier::Hosted {
                ref mut active_turn_id,
                ref mut active_channel,
                ..
            } = run.carrier
        {
            *active_turn_id = Some(turn_id.clone());
            *active_channel = Some(channel);
        }
        guard.sync_snapshot(&mut snapshots.lock().unwrap());
    }
    on_changed();

    tokio::spawn(async move {
        let mut last_publish: Option<std::time::Instant> = None;
        let mut thread_proj_state = StreamProjectState::new();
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
                    let mut saw_terminal = false;
                    let mut should_notify = false;
                    let mut wait_notify: Option<SubagentWaitEvent> = None;
                    let mut resume_plan: Option<IdleParentResumePlan> = None;
                    {
                        let mut guard = manager.lock().unwrap();
                        let route = guard.find_route_by_backend_session_id(&backend_session_id);
                        match route {
                            // 已被一键 Promote：无缝原子续投到新 Thread！
                            Some(BackendSessionRoute::Thread {
                                conversation_id: promoted_cid,
                            }) => {
                                if let Some(conv) = guard.conversations.get_mut(&promoted_cid) {
                                    if let Some(seq) =
                                        env.get("seq").and_then(Value::as_u64).filter(|s| *s > 0)
                                    {
                                        if seq < conv.projected_seq
                                            || (seq == conv.projected_seq
                                                && ev_type != "permission_requested")
                                        {
                                            continue;
                                        }
                                        conv.projected_seq = seq;
                                    }
                                    let outcome = project_stream_envelope(
                                        &mut guard,
                                        &promoted_cid,
                                        &turn_id,
                                        channel,
                                        &tx,
                                        &env,
                                        false,
                                        None,
                                        &mut thread_proj_state,
                                    );
                                    saw_terminal = outcome.saw_terminal;
                                    if outcome.changed {
                                        guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                        should_notify = true;
                                    }
                                } else {
                                    break;
                                }
                            }
                            // 仍归属 SubagentRun
                            Some(BackendSessionRoute::Subagent {
                                conversation_id: cid,
                                run_id: rid,
                            }) => {
                                if let Some(run) = guard.get_subagent_run_mut(&cid, &rid) {
                                    if let SubagentCarrier::Hosted {
                                        ref mut projected_seq,
                                        ..
                                    } = run.carrier
                                        && let Some(seq) = env
                                            .get("seq")
                                            .and_then(Value::as_u64)
                                            .filter(|s| *s > 0)
                                    {
                                        if seq < *projected_seq
                                            || (seq == *projected_seq
                                                && ev_type != "permission_requested")
                                        {
                                            continue;
                                        }
                                        *projected_seq = seq;
                                    }
                                } else {
                                    break;
                                }

                                let mut changed = false;
                                match ev_type {
                                    "text_delta" => {
                                        if let Some(t) = event.get("text").and_then(Value::as_str) {
                                            guard.append_subagent_delta(&cid, &rid, &turn_id, t);
                                            changed = true;
                                        }
                                    }
                                    "text_replaced" => {
                                        if let Some(t) = event.get("text").and_then(Value::as_str) {
                                            guard.replace_subagent_text(&cid, &rid, &turn_id, t);
                                            changed = true;
                                        }
                                    }
                                    "thought_delta" | "thinking_delta" => {
                                        let t = event
                                            .get("text")
                                            .or_else(|| event.get("thinking"))
                                            .and_then(Value::as_str);
                                        if let Some(t) = t {
                                            guard.append_subagent_thinking(&cid, &rid, &turn_id, t);
                                            changed = true;
                                        }
                                    }
                                    "tool_call" => {
                                        let step = ToolStep {
                                            id: event
                                                .get("tool_call_id")
                                                .and_then(Value::as_str)
                                                .map(str::to_string),
                                            kind: normalize_tool_kind(
                                                event.get("kind").and_then(Value::as_str),
                                            ),
                                            label: event
                                                .get("title")
                                                .and_then(Value::as_str)
                                                .unwrap_or("Tool call")
                                                .to_string(),
                                            target: event
                                                .get("locations")
                                                .and_then(Value::as_array)
                                                .and_then(|a| a.first())
                                                .and_then(|l| l.get("path"))
                                                .and_then(Value::as_str)
                                                .map(str::to_string),
                                            command: event
                                                .get("input_summary")
                                                .and_then(Value::as_str)
                                                .map(str::to_string),
                                            output: event
                                                .get("output_summary")
                                                .and_then(Value::as_str)
                                                .map(str::to_string),
                                            status: normalize_tool_status(
                                                event
                                                    .get("status")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("running"),
                                            ),
                                            ..Default::default()
                                        };
                                        guard.upsert_subagent_tool_step(&cid, &rid, &turn_id, step);
                                        changed = true;
                                    }
                                    "tool_call_content_chunk" => {
                                        if let (Some(tc), Some(t)) = (
                                            event.get("tool_call_id").and_then(Value::as_str),
                                            event.get("text").and_then(Value::as_str),
                                        ) {
                                            guard.append_subagent_tool_output(
                                                &cid, &rid, &turn_id, tc, t,
                                            );
                                            changed = true;
                                        }
                                    }
                                    "usage" | "token_usage" => {
                                        if let Some(run) = guard.get_subagent_run_mut(&cid, &rid) {
                                            if let Some(v) =
                                                event.get("input_tokens").and_then(Value::as_u64)
                                            {
                                                run.usage.input_tokens = v;
                                            }
                                            if let Some(v) =
                                                event.get("output_tokens").and_then(Value::as_u64)
                                            {
                                                run.usage.output_tokens = v;
                                            }
                                            if let Some(v) = event
                                                .get("cache_read_tokens")
                                                .and_then(Value::as_u64)
                                            {
                                                run.usage.cache_read_tokens = v;
                                            }
                                            if let Some(v) = event
                                                .get("cache_write_tokens")
                                                .and_then(Value::as_u64)
                                            {
                                                run.usage.cache_write_tokens = v;
                                            }
                                            changed = true;
                                        }
                                    }
                                    "permission_requested" => {
                                        let req_id = event
                                            .get("request_id")
                                            .and_then(Value::as_str)
                                            .unwrap_or("")
                                            .to_string();
                                        if !req_id.is_empty() {
                                            let summary = event
                                                .get("title")
                                                .or_else(|| event.get("summary"))
                                                .and_then(Value::as_str)
                                                .unwrap_or("Tool permission")
                                                .to_string();
                                            let options: Vec<String> = event
                                                .get("options")
                                                .and_then(Value::as_array)
                                                .map(|arr| {
                                                    arr.iter()
                                                        .filter_map(|o| {
                                                            o.as_str()
                                                                .or_else(|| {
                                                                    o.get("name")
                                                                        .and_then(Value::as_str)
                                                                })
                                                                .map(str::to_string)
                                                        })
                                                        .collect()
                                                })
                                                .unwrap_or_default();
                                            guard.push_subagent_permission(
                                                &cid,
                                                &rid,
                                                PendingPermission {
                                                    request_id: req_id,
                                                    conversation_id: cid.clone(),
                                                    turn_id: turn_id.clone(),
                                                    channel,
                                                    summary,
                                                    options,
                                                    subagent_run_id: Some(rid.clone()),
                                                },
                                            );
                                            changed = true;
                                            should_notify = true;
                                        }
                                    }
                                    "permission_resolved" => {
                                        if let Some(req_id) =
                                            event.get("request_id").and_then(Value::as_str)
                                        {
                                            guard.resolve_subagent_permission(&cid, &rid, req_id);
                                            changed = true;
                                            should_notify = true;
                                        }
                                    }
                                    "turn_completed" | "completed" => {
                                        guard.set_subagent_state(
                                            &cid,
                                            &rid,
                                            AgentTurnState::Completed,
                                            None,
                                        );
                                        let summary = guard
                                            .get_subagent_run(&cid, &rid)
                                            .and_then(|r| r.summary);
                                        wait_notify = Some(SubagentWaitEvent::Terminal {
                                            state: AgentTurnState::Completed,
                                            summary,
                                            error: None,
                                        });
                                        resume_plan = guard
                                            .claim_idle_parent_auto_resume_for_parent(&cid)
                                            .0;
                                        changed = true;
                                        saw_terminal = true;
                                        should_notify = true;
                                    }
                                    "turn_cancelled" | "cancelled" => {
                                        guard.set_subagent_state(
                                            &cid,
                                            &rid,
                                            AgentTurnState::Cancelled,
                                            None,
                                        );
                                        wait_notify = Some(SubagentWaitEvent::Terminal {
                                            state: AgentTurnState::Cancelled,
                                            summary: None,
                                            error: None,
                                        });
                                        resume_plan = guard
                                            .claim_idle_parent_auto_resume_for_parent(&cid)
                                            .0;
                                        changed = true;
                                        saw_terminal = true;
                                        should_notify = true;
                                    }
                                    "turn_failed" | "failed" | "error" => {
                                        let err_msg = event
                                            .get("message")
                                            .or_else(|| event.get("error"))
                                            .and_then(Value::as_str)
                                            .unwrap_or("Subagent failed")
                                            .to_string();
                                        guard.set_subagent_state(
                                            &cid,
                                            &rid,
                                            AgentTurnState::Failed,
                                            Some(err_msg.clone()),
                                        );
                                        wait_notify = Some(SubagentWaitEvent::Terminal {
                                            state: AgentTurnState::Failed,
                                            summary: None,
                                            error: Some(err_msg),
                                        });
                                        resume_plan = guard
                                            .claim_idle_parent_auto_resume_for_parent(&cid)
                                            .0;
                                        changed = true;
                                        saw_terminal = true;
                                        should_notify = true;
                                    }
                                    _ => {}
                                }
                                if changed {
                                    let is_delta = matches!(
                                        ev_type,
                                        "text_delta" | "thought_delta" | "thinking_delta"
                                    );
                                    let burst_pending = is_delta
                                        && !saw_terminal
                                        && !rx.is_empty()
                                        && last_publish
                                            .is_some_and(|t| t.elapsed().as_millis() < 50);
                                    if !burst_pending || should_notify {
                                        guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                        last_publish = Some(std::time::Instant::now());
                                        should_notify = true;
                                    }
                                }
                            }
                            None => break,
                        }
                    }
                    if let (Some(ev), Some(orch)) = (wait_notify, orchestrator.as_ref()) {
                        orch.notify_subagent_waiter(&run_id, ev);
                    }
                    if should_notify {
                        on_changed();
                    }
                    if let (Some(plan), Some(br)) = (resume_plan, bridge.as_ref()) {
                        let br = Arc::clone(br);
                        let mgr = Arc::clone(&manager);
                        let snaps = Arc::clone(&snapshots);
                        let streams = Arc::clone(&active_streams);
                        let orch = orchestrator.clone();
                        let notify = Arc::clone(&on_changed);
                        tokio::spawn(async move {
                            execute_idle_parent_auto_resume(
                                plan, br, mgr, snaps, streams, orch, notify,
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
        // 流关闭清理
        {
            let mut streams = active_streams.lock().unwrap();
            if streams
                .get(&stream_key)
                .is_some_and(|cur| cur.same_channel(&tx))
            {
                streams.remove(&stream_key);
            }
        }
        let mut guard = manager.lock().unwrap();
        if let Some(run) = guard.get_subagent_run_mut(&parent_conversation_id, &run_id)
            && let SubagentCarrier::Hosted {
                ref mut active_channel,
                ..
            } = run.carrier
            && *active_channel == Some(channel)
        {
            *active_channel = None;
        }
    });
}

pub(crate) fn subagent_stream_key(run_id: &str) -> String {
    format!("subagent:{run_id}")
}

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
        let mut last_publish: Option<tokio::time::Instant> = None;
        let mut dirty_publish = false;
        let mut flush_timer = Box::pin(tokio::time::sleep(STREAM_PUBLISH_INTERVAL));
        let mut pending_save: Option<tokio::sync::oneshot::Receiver<()>> = None;
        let mut proj_state = StreamProjectState::new();
        loop {
            let frame = tokio::select! {
                biased;
                _ = &mut flush_timer, if dirty_publish => {
                    {
                        let guard = manager.lock().unwrap();
                        if !session_streams.is_current(&conversation_id, &tx) {
                            return;
                        }
                        guard.sync_snapshot(&mut snapshots.lock().unwrap());
                    }
                    dirty_publish = false;
                    last_publish = Some(tokio::time::Instant::now());
                    on_changed();
                    continue;
                }
                maybe_frame = rx.recv() => {
                    match maybe_frame {
                        Some(f) => f,
                        None => break,
                    }
                }
            };
            match frame {
                BridgeStreamFrame::Data(bytes) => {
                    let Ok(env) = serde_json::from_slice::<Value>(&bytes) else {
                        continue;
                    };
                    let event = env.get("event").unwrap_or(&env);
                    let Some(ev_type) = event.get("type").and_then(Value::as_str) else {
                        continue;
                    };
                    let mut disk_snapshot: Option<ConversationDiskSnapshot> = None;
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
                            let now = tokio::time::Instant::now();
                            let within_window = is_delta
                                && !should_notify_now
                                && last_publish
                                    .is_some_and(|t| now.saturating_duration_since(t) < STREAM_PUBLISH_INTERVAL);
                            if within_window {
                                if !dirty_publish {
                                    let elapsed = now.saturating_duration_since(last_publish.unwrap());
                                    let remaining = STREAM_PUBLISH_INTERVAL.saturating_sub(elapsed);
                                    flush_timer.as_mut().reset(now + remaining);
                                    dirty_publish = true;
                                }
                            } else {
                                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                dirty_publish = false;
                                last_publish = Some(now);
                                should_notify_now = true;
                            }
                        }
                    }
                    if let Some(snapshot) = disk_snapshot {
                        let done_rx = snapshot.persist_async();
                        if ev_type.starts_with("permission_") {
                            let _ = done_rx.await;
                            pending_save = None;
                        } else {
                            pending_save = Some(done_rx);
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
            if let Some(conv) = guard.conversations.get_mut(&conversation_id)
                && conv.session_channel == Some(channel)
            {
                conv.session_channel = None;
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

#[allow(clippy::too_many_arguments)]
pub async fn ensure_session_stream(
    conversation_id: String,
    bridge: Arc<dyn Bridge>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    session_streams: SessionStreamMap,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) -> bool {
    let (backend_sid, after_seq) = {
        let guard = manager.lock().unwrap();
        if session_streams.is_attached(&conversation_id)
            || session_streams.is_closed(&conversation_id)
        {
            return false;
        }
        let Some(conv) = guard.conversations.get(&conversation_id) else {
            return false;
        };
        let Some(sid) = conv.backend_session_id.clone() else {
            return false;
        };
        (sid, conv.session_projected_seq)
    };
    let mut params = json!({ "session_id": backend_sid });
    if after_seq > 0 {
        params["after_seq"] = json!(after_seq);
    }
    match bridge.open_stream("agent.session_attach", params).await {
        Ok(stream) => {
            spawn_session_stream_consumer(
                conversation_id,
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
            log::debug!("[agent-session-attach] conv={conversation_id} skipped: {err}");
            false
        }
    }
}

/// 后台异步执行 `Idle` 父 Thread 的自动唤醒：先签发新 Orchestrator Turn Token，再发送 `agent.turn_start` 并挂载 `agent.turn_attach`。
#[allow(clippy::too_many_arguments)]
pub async fn execute_idle_parent_auto_resume(
    mut plan: IdleParentResumePlan,
    bridge: Arc<dyn Bridge>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    active_streams: ActiveStreamMap,
    orchestrator: Option<Arc<OrchestratorEndpoint>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) {
    for sub in &mut plan.subagents {
        if sub.text_excerpt.is_some() {
            continue;
        }
        let (Some(sid), Some(tid)) = (
            sub.backend_session_id.as_deref(),
            sub.active_turn_id.as_deref(),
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
                sub.text_excerpt = Some(super::truncate_resume_excerpt(text, 500));
            } else if let Some(err) = info
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                sub.text_excerpt = Some(super::truncate_resume_excerpt(err, 300));
            }
        }
    }

    let mut prompt = String::from(
        "[系统自动唤醒] 你上一轮回合因被动中断或等待审批超时挂起而转入待命，现在所有后台托管 Subagent 均已结束。请基于以下 Subagent 终态完成验收与最终总结，不要重复派发已完成的任务。\n\nSubagent 结果汇总：",
    );
    for (idx, sub) in plan.subagents.iter().enumerate() {
        let state_str = format!("{:?}", sub.state).to_ascii_lowercase();
        prompt.push_str(&format!(
            "\n{}. [{}] {}（run={}，state={}）",
            idx + 1,
            sub.role_label,
            sub.title,
            sub.run_id,
            state_str
        ));
        if let Some(excerpt) = sub.text_excerpt.as_deref() {
            prompt.push_str(&format!("\n   摘要：{excerpt}"));
        }
    }

    // 唤醒前先基于持久保留的编排策略重新签发一次性 Orchestrator Turn Token
    let mut issued_resume_token = false;
    if let Some(ref orch) = orchestrator {
        match orch.refresh_turn_token_for_resume(&plan.parent_conversation_id, "auto-resume") {
            Ok(Some(_)) => {
                issued_resume_token = true;
            }
            Ok(None) => {}
            Err(err) => {
                log::warn!(
                    "[agent-auto-resume] conv={} 唤醒前签发编排令牌失败: {err}",
                    plan.parent_conversation_id
                );
            }
        }
    }

    let mut start_params = json!({
        "session_id": plan.backend_session_id,
        "prompt": [{ "type": "text", "text": prompt }],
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

    let new_turn_id = match bridge.rpc("agent.turn_start", start_params).await {
        Ok(val) => val
            .get("turn_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        Err(err) => {
            if issued_resume_token && let Some(ref orch) = orchestrator {
                orch.revoke_turn_token(&plan.parent_conversation_id, Some("auto-resume"));
            }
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
                &format!("后台 Subagent 已全部结束，但自动唤醒失败（{err}）；请手动发送消息继续验收。"),
            );
            guard.save_to_disk();
            guard.sync_snapshot(&mut snapshots.lock().unwrap());
            drop(guard);
            on_changed();
            return;
        }
    };

    let Some(new_turn_id) = new_turn_id else {
        if issued_resume_token && let Some(ref orch) = orchestrator {
            orch.revoke_turn_token(&plan.parent_conversation_id, Some("auto-resume"));
        }
        return;
    };

    if let Some(ref orch) = orchestrator {
        let sync_res = if issued_resume_token {
            orch.update_token_turn_id(&plan.parent_conversation_id, &new_turn_id)
        } else {
            orch.refresh_turn_token_for_resume(&plan.parent_conversation_id, &new_turn_id)
                .map(|_| ())
        };
        if let Err(err) = sync_res {
            log::warn!(
                "[agent-auto-resume] conv={} turn={} 同步编排令牌失败: {err}",
                plan.parent_conversation_id,
                new_turn_id
            );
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
            spawn_turn_stream_consumer_with_session_streams(
                plan.parent_conversation_id,
                new_turn_id,
                stream,
                Some(bridge),
                manager,
                snapshots,
                active_streams,
                None,
                orchestrator,
                on_changed,
            );
        }
        Err(err) => {
            log::warn!(
                "[agent-auto-resume] conv={} turn={} attach 失败: {err}",
                plan.parent_conversation_id,
                new_turn_id
            );
        }
    }
}

fn resolve_lonewolf_state_dir(
    guard: &AgentManager,
    orchestrator: Option<&OrchestratorEndpoint>,
) -> Option<std::path::PathBuf> {
    guard
        .state_dir()
        .map(std::path::Path::to_path_buf)
        .or_else(|| orchestrator.map(|o| o.state_dir().to_path_buf()))
}

fn try_ingest_workspace_fallback_handoff(
    guard: &mut AgentManager,
    conversation_id: &str,
    orchestrator: Option<&OrchestratorEndpoint>,
) -> Option<HandoffRecord> {
    let state_dir = resolve_lonewolf_state_dir(guard, orchestrator)?;
    let (fb_path, epoch, trigger, ctx_tokens, steps, cwd, max_retained, started_at_ms) = {
        let conv = guard.conversations.get(conversation_id)?;
        let lw = conv.lone_wolf_state.as_ref()?;
        if lw.committed_epoch == Some(lw.epoch) {
            return lw.record_for_epoch(lw.epoch).cloned();
        }
        let fb = lw.workspace_fallback_file.clone()?;
        let policy = conv.effective_lone_wolf_policy();
        (
            fb,
            lw.epoch,
            lw.pending_trigger.unwrap_or(HandoffTrigger::Manual),
            effective_context_tokens(conv),
            lw.steps_in_epoch,
            conv.cwd.clone(),
            policy.max_retained_epochs,
            lw.handoff_started_at_ms,
        )
    };

    let path = std::path::Path::new(&fb_path);
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    if let Some(started) = started_at_ms
        && let Ok(modified) = meta.modified()
        && let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH)
        && (dur.as_millis() as u64).saturating_add(1_000) < started
    {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    if raw.trim().is_empty() {
        return None;
    }

    let (status, summary) = parse_fallback_handoff_file(&raw);
    let created_at_ms = now_epoch_ms();
    let gt = collect_git_ground_truth(cwd.as_deref());
    let full_md = normalize_handoff_markdown_with_ground_truth(
        epoch,
        status,
        trigger,
        ctx_tokens,
        steps,
        created_at_ms,
        &raw,
        Some(&gt),
    );
    let file_name =
        write_handoff_files(&state_dir, conversation_id, epoch, &full_md, max_retained).ok()?;
    let record = HandoffRecord {
        epoch,
        trigger,
        status,
        context_tokens_at_handoff: ctx_tokens,
        steps_at_handoff: steps,
        summary,
        file_name,
        fallback_generated: false,
        created_at_ms,
        workspace_diff_hash: gt.diff_hash,
        git_head_sha: gt.head_sha,
        first_next_step: extract_first_next_step(&full_md),
    };
    if let Some(conv) = guard.conversations.get_mut(conversation_id)
        && let Some(ref mut lw) = conv.lone_wolf_state
    {
        if let Some(existing) = lw.history.iter_mut().find(|r| r.epoch == epoch) {
            *existing = record.clone();
        } else {
            lw.history.push(record.clone());
        }
        lw.committed_epoch = Some(epoch);
        lw.pending_handoff_epoch = Some(epoch);
    }
    Some(record)
}

fn plan_lonewolf_post_turn(
    guard: &mut AgentManager,
    conversation_id: &str,
    turn_id: &str,
    orchestrator: Option<&OrchestratorEndpoint>,
) -> Option<LoneWolfPostTurnPlan> {
    let was_internal_cancel = guard.take_internal_handoff_cancel(conversation_id, turn_id);
    let (is_lw, turn_state, phase, epoch, committed_epoch, trigger_opt, backend_sid, model, effort, has_decision_card) = {
        let conv = guard.conversations.get(conversation_id)?;
        if !conv.execution_mode.is_lonewolf() {
            return None;
        }
        let lw = conv.lone_wolf_state.as_ref()?;
        let has_decision = conv
            .messages
            .iter()
            .rev()
            .find(|m| m.role == MessageRole::Assistant && m.turn_id.as_deref() == Some(turn_id))
            .is_some_and(|m| message_contains_decision_card(&m.content));
        (
            true,
            conv.turn_state,
            lw.phase,
            lw.epoch,
            lw.committed_epoch,
            lw.pending_trigger,
            conv.backend_session_id.clone(),
            conv.model.clone(),
            conv.effort.clone(),
            has_decision,
        )
    };
    if !is_lw {
        return None;
    }

    // 用户主动取消：彻底中止自动交接链，绝不强行续跑
    if !was_internal_cancel && turn_state == Some(AgentTurnState::Cancelled) {
        if let Some(conv) = guard.conversations.get_mut(conversation_id)
            && let Some(ref mut lw) = conv.lone_wolf_state
        {
            lw.auto_handoff_chain_count = 0;
            if matches!(
                lw.phase,
                LoneWolfHandoffPhase::HandoffRequested
                    | LoneWolfHandoffPhase::HandoffWriting
                    | LoneWolfHandoffPhase::Rotating
                    | LoneWolfHandoffPhase::Resuming
            ) {
                lw.phase = LoneWolfHandoffPhase::PausedForUser;
                lw.pause_reason = Some("已按用户取消操作中止自动交接。".to_string());
            }
        }
        return None;
    }

    match phase {
        LoneWolfHandoffPhase::Working => {
            if turn_state != Some(AgentTurnState::Completed) {
                return None;
            }
            let trigger = guard
                .conversations
                .get(conversation_id)
                .and_then(check_lonewolf_threshold)?;
            let bsid = backend_sid?;
            let fallback_path = resolve_lonewolf_fallback_path(guard, conversation_id);
            if let Some(conv) = guard.conversations.get_mut(conversation_id)
                && let Some(ref mut lw) = conv.lone_wolf_state
            {
                lw.phase = LoneWolfHandoffPhase::HandoffWriting;
                lw.pending_trigger = Some(trigger);
                lw.handoff_started_at_ms = Some(now_epoch_ms());
            }
            Some(LoneWolfPostTurnPlan::StartHandoffWriting {
                conversation_id: conversation_id.to_string(),
                backend_session_id: bsid,
                trigger,
                epoch,
                has_decision_card,
                fallback_path,
                model,
                effort,
            })
        }
        LoneWolfHandoffPhase::HandoffRequested => {
            let committed_record = if committed_epoch == Some(epoch) {
                guard
                    .conversations
                    .get(conversation_id)
                    .and_then(|c| c.lone_wolf_state.as_ref())
                    .and_then(|lw| lw.record_for_epoch(epoch))
                    .cloned()
            } else {
                try_ingest_workspace_fallback_handoff(guard, conversation_id, orchestrator)
            };
            if let Some(record) = committed_record {
                return Some(LoneWolfPostTurnPlan::RotateAndMaybeResume {
                    conversation_id: conversation_id.to_string(),
                    record,
                });
            }
            let trigger = trigger_opt.unwrap_or(HandoffTrigger::Manual);
            let Some(bsid) = backend_sid else {
                return Some(LoneWolfPostTurnPlan::EmergencyFallbackAndRotate {
                    conversation_id: conversation_id.to_string(),
                    trigger,
                    epoch,
                    reason: "缺少后端会话标识，无法发起专用交接轮".to_string(),
                });
            };
            let fallback_path = resolve_lonewolf_fallback_path(guard, conversation_id);
            if let Some(conv) = guard.conversations.get_mut(conversation_id)
                && let Some(ref mut lw) = conv.lone_wolf_state
            {
                lw.phase = LoneWolfHandoffPhase::HandoffWriting;
                lw.handoff_started_at_ms = Some(now_epoch_ms());
            }
            Some(LoneWolfPostTurnPlan::StartHandoffWriting {
                conversation_id: conversation_id.to_string(),
                backend_session_id: bsid,
                trigger,
                epoch,
                has_decision_card,
                fallback_path,
                model,
                effort,
            })
        }
        LoneWolfHandoffPhase::HandoffWriting => {
            let committed_record = if committed_epoch == Some(epoch) {
                guard
                    .conversations
                    .get(conversation_id)
                    .and_then(|c| c.lone_wolf_state.as_ref())
                    .and_then(|lw| lw.record_for_epoch(epoch))
                    .cloned()
            } else {
                try_ingest_workspace_fallback_handoff(guard, conversation_id, orchestrator)
            };
            if let Some(record) = committed_record {
                return Some(LoneWolfPostTurnPlan::RotateAndMaybeResume {
                    conversation_id: conversation_id.to_string(),
                    record,
                });
            }
            let trigger = trigger_opt.unwrap_or(HandoffTrigger::Manual);
            let reason = match turn_state {
                Some(AgentTurnState::Failed) => "专用交接轮执行失败（可能触发上下文窗口溢出）",
                _ => "专用交接轮结束但未调用 handoff_commit 或写入交接单",
            };
            Some(LoneWolfPostTurnPlan::EmergencyFallbackAndRotate {
                conversation_id: conversation_id.to_string(),
                trigger,
                epoch,
                reason: reason.to_string(),
            })
        }
        LoneWolfHandoffPhase::Rotating
        | LoneWolfHandoffPhase::Resuming
        | LoneWolfHandoffPhase::PausedForUser => None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_lonewolf_post_turn_plan(
    plan: LoneWolfPostTurnPlan,
    bridge: Arc<dyn Bridge>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    active_streams: ActiveStreamMap,
    session_streams: Option<SessionStreamMap>,
    orchestrator: Option<Arc<OrchestratorEndpoint>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) {
    match plan {
        LoneWolfPostTurnPlan::StartHandoffWriting {
            conversation_id,
            backend_session_id,
            trigger,
            epoch,
            has_decision_card,
            fallback_path,
            model,
            effort,
        } => {
            execute_lonewolf_handoff_writing(
                conversation_id,
                backend_session_id,
                trigger,
                epoch,
                has_decision_card,
                fallback_path,
                model,
                effort,
                bridge,
                manager,
                snapshots,
                active_streams,
                session_streams,
                orchestrator,
                on_changed,
            )
            .await;
        }
        LoneWolfPostTurnPlan::RotateAndMaybeResume {
            conversation_id,
            record,
        } => {
            execute_lonewolf_rotation(
                conversation_id,
                record,
                bridge,
                manager,
                snapshots,
                active_streams,
                session_streams,
                orchestrator,
                on_changed,
            )
            .await;
        }
        LoneWolfPostTurnPlan::EmergencyFallbackAndRotate {
            conversation_id,
            trigger,
            epoch,
            reason,
        } => {
            execute_lonewolf_emergency_fallback_and_rotate(
                conversation_id,
                trigger,
                epoch,
                reason,
                bridge,
                manager,
                snapshots,
                active_streams,
                session_streams,
                orchestrator,
                on_changed,
            )
            .await;
        }
    }
}

fn build_lonewolf_turn_token_spec(
    guard: &AgentManager,
    conversation_id: &str,
    turn_id: &str,
) -> Option<TurnTokenSpec> {
    let conv = guard.conversations.get(conversation_id)?;
    let dev_ctx = guard.dev_session_context(conversation_id);
    Some(TurnTokenSpec {
        parent_conversation_id: conversation_id.to_string(),
        turn_id: turn_id.to_string(),
        caller_depth: conv.orchestration_depth,
        caller_bot_tag: conv.active_bot_tag.clone(),
        caller_read_only: false,
        allow_thread_tools: false,
        allow_subagent_tools: false,
        allow_handoff_tools: true,
        require_allowlisted_bot_tag_for_thread_spawn: false,
        child_max_access: "read_only".to_string(),
        allowed_bots: Vec::new(),
        default_profile_id: conv.profile_id.clone(),
        default_cwd: conv.cwd.clone(),
        default_machine_id: conv.machine_id.clone(),
        dev_mcp_spec: dev_ctx.and_then(|c| c.mcp_server_spec()),
        dev_prompt_section: dev_ctx.map(|c| c.format_prompt_section()),
    })
}

/// 发起专用 `HandoffWriting` 交接轮（供自动触发与 `v1.agent.handoff.rotate` 共用）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_lonewolf_handoff_writing(
    conversation_id: String,
    backend_session_id: String,
    trigger: HandoffTrigger,
    epoch: u32,
    has_decision_card: bool,
    fallback_path: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    bridge: Arc<dyn Bridge>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    active_streams: ActiveStreamMap,
    session_streams: Option<SessionStreamMap>,
    orchestrator: Option<Arc<OrchestratorEndpoint>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) {
    let issued_token = if let Some(ref orch) = orchestrator {
        let spec_opt = {
            let guard = manager.lock().unwrap();
            build_lonewolf_turn_token_spec(&guard, &conversation_id, "handoff-write")
        };
        if let Some(spec) = spec_opt {
            orch.issue_turn_token(spec).is_ok()
        } else {
            false
        }
    } else {
        false
    };

    let prompt = build_handoff_writing_prompt(
        trigger,
        epoch,
        has_decision_card,
        fallback_path.as_deref(),
    );
    // 有 MCP 时临时收紧为 read_only 防止交接轮乱改代码；无 MCP 降级时保留 workspace 以写 .ewe/handoffs/
    let write_access = if fallback_path.is_some() {
        "workspace"
    } else {
        "read_only"
    };
    let mut start_params = json!({
        "session_id": backend_session_id,
        "prompt": [{ "type": "text", "text": prompt }],
        "access": write_access,
        "approval_mode": "policy",
    });
    if let Some(ref m) = model
        && !m.trim().is_empty()
    {
        start_params["model"] = json!(m);
    }
    if let Some(ref e) = effort
        && !e.trim().is_empty()
    {
        start_params["effort"] = json!(e);
    }

    let new_turn_id = match bridge.rpc("agent.turn_start", start_params).await {
        Ok(val) => val
            .get("turn_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        Err(err) => {
            if issued_token && let Some(ref orch) = orchestrator {
                orch.revoke_turn_token(&conversation_id, Some("handoff-write"));
            }
            // Busy is not a failed handoff: rotation would close the occupied Session.
            if err.is::<BridgeBusy>() {
                let mut guard = manager.lock().unwrap();
                let notice = format!("交接轮未启动，已暂停自动换底。{err}");
                if let Some(conv) = guard.conversations.get_mut(&conversation_id)
                    && let Some(lw) = &mut conv.lone_wolf_state
                {
                    lw.phase = LoneWolfHandoffPhase::PausedForUser;
                    lw.pause_reason = Some(notice.clone());
                }
                guard.push_system_notice(
                    &conversation_id,
                    None,
                    SystemNoticeLevel::Warning,
                    &notice,
                );
                guard.save_to_disk();
                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                drop(guard);
                on_changed();
                return;
            }
            execute_lonewolf_emergency_fallback_and_rotate(
                conversation_id,
                trigger,
                epoch,
                format!("启动专用交接轮失败: {err}"),
                bridge,
                manager,
                snapshots,
                active_streams,
                session_streams,
                orchestrator,
                on_changed,
            )
            .await;
            return;
        }
    };

    let Some(new_turn_id) = new_turn_id else {
        if issued_token && let Some(ref orch) = orchestrator {
            orch.revoke_turn_token(&conversation_id, Some("handoff-write"));
        }
        execute_lonewolf_emergency_fallback_and_rotate(
            conversation_id,
            trigger,
            epoch,
            "专用交接轮响应缺少 turn_id".to_string(),
            bridge,
            manager,
            snapshots,
            active_streams,
            session_streams,
            orchestrator,
            on_changed,
        )
        .await;
        return;
    };

    if issued_token && let Some(ref orch) = orchestrator {
        let _ = orch.update_token_turn_id(&conversation_id, &new_turn_id);
    }
    {
        let mut guard = manager.lock().unwrap();
        guard.set_turn_state(&conversation_id, AgentTurnState::Running);
        guard.sync_snapshot(&mut snapshots.lock().unwrap());
    }
    on_changed();

    match bridge
        .open_stream(
            "agent.turn_attach",
            json!({
                "session_id": backend_session_id,
                "turn_id": new_turn_id,
            }),
        )
        .await
    {
        Ok(stream) => {
            spawn_turn_stream_consumer_with_session_streams(
                conversation_id,
                new_turn_id,
                stream,
                Some(bridge),
                manager,
                snapshots,
                active_streams,
                session_streams,
                orchestrator,
                on_changed,
            );
        }
        Err(err) => {
            if issued_token && let Some(ref orch) = orchestrator {
                orch.revoke_turn_token(&conversation_id, Some(&new_turn_id));
            }
            execute_lonewolf_emergency_fallback_and_rotate(
                conversation_id,
                trigger,
                epoch,
                format!("挂载专用交接轮流失败: {err}"),
                bridge,
                manager,
                snapshots,
                active_streams,
                session_streams,
                orchestrator,
                on_changed,
            )
            .await;
        }
    }
}

/// 专用交接轮失败时的应急兜底：采集现场生成 `fallback_generated = true` 交接单，换底后暂停等待用户确认。
#[allow(clippy::too_many_arguments)]
async fn execute_lonewolf_emergency_fallback_and_rotate(
    conversation_id: String,
    trigger: HandoffTrigger,
    epoch: u32,
    reason: String,
    bridge: Arc<dyn Bridge>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    active_streams: ActiveStreamMap,
    session_streams: Option<SessionStreamMap>,
    orchestrator: Option<Arc<OrchestratorEndpoint>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) {
    let (record, full_md, state_dir_opt, max_retained) = {
        let guard = manager.lock().unwrap();
        let Some(conv) = guard.conversations.get(&conversation_id) else {
            return;
        };
        let policy = conv.effective_lone_wolf_policy();
        let (rec, md) = build_emergency_fallback_handoff(conv, epoch, trigger, &reason);
        (
            rec,
            md,
            resolve_lonewolf_state_dir(&guard, orchestrator.as_deref()),
            policy.max_retained_epochs,
        )
    };

    if let Some(ref sd) = state_dir_opt
        && let Err(err) =
            write_handoff_files(sd, &conversation_id, epoch, &full_md, max_retained)
    {
        log::warn!("[lonewolf] 写入应急交接单失败 conv={conversation_id}: {err}");
    }

    {
        let mut guard = manager.lock().unwrap();
        if let Some(conv) = guard.conversations.get_mut(&conversation_id)
            && let Some(ref mut lw) = conv.lone_wolf_state
        {
            if let Some(existing) = lw.history.iter_mut().find(|r| r.epoch == epoch) {
                *existing = record.clone();
            } else {
                lw.history.push(record.clone());
            }
            lw.committed_epoch = Some(epoch);
            lw.pending_handoff_epoch = Some(epoch);
        }
        guard.save_to_disk();
        guard.sync_snapshot(&mut snapshots.lock().unwrap());
    }
    on_changed();

    execute_lonewolf_rotation(
        conversation_id,
        record,
        bridge,
        manager,
        snapshots,
        active_streams,
        session_streams,
        orchestrator,
        on_changed,
    )
    .await;
}

/// 原子执行同 Thread 换底（Backend Session Rotation）并按三道闸门决定自动续跑或 `PausedForUser`。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_lonewolf_rotation(
    conversation_id: String,
    record: HandoffRecord,
    bridge: Arc<dyn Bridge>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    active_streams: ActiveStreamMap,
    session_streams: Option<SessionStreamMap>,
    orchestrator: Option<Arc<OrchestratorEndpoint>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) {
    // 1. 锁定 Rotating 状态并提取会话上下文
    let snap = {
        let mut guard = manager.lock().unwrap();
        let Some(conv) = guard.conversations.get_mut(&conversation_id) else {
            return;
        };
        if !conv.execution_mode.is_lonewolf() {
            return;
        }
        if let Some(ref mut lw) = conv.lone_wolf_state {
            lw.phase = LoneWolfHandoffPhase::Rotating;
        }
        let old_sid = conv.backend_session_id.clone();
        let profile_id = conv.profile_id.clone();
        let machine_id = conv.machine_id.clone();
        let cwd = conv.cwd.clone();
        let model = conv.model.clone();
        let effort = conv.effort.clone();
        let scope = conv.scope;
        let permission_mode = conv.permission_mode.clone();
        let active_bot_tag = conv.active_bot_tag.clone();
        let policy = conv.effective_lone_wolf_policy();
        let history_snapshot: Vec<HandoffRecord> = conv
            .lone_wolf_state
            .as_ref()
            .map(|lw| lw.history.clone())
            .unwrap_or_default();
        let chain_count = conv
            .lone_wolf_state
            .as_ref()
            .map_or(0, |lw| lw.auto_handoff_chain_count);
        let dev_ctx = guard.dev_session_context(&conversation_id).cloned();
        let skills_catalog = guard
            .session_l1_skills_catalog(&conversation_id)
            .map(str::to_string);
        let state_dir = resolve_lonewolf_state_dir(&guard, orchestrator.as_deref());
        let bot_prompt = active_bot_tag
            .as_deref()
            .and_then(|t| guard.cached_bot_prompt(t))
            .map(str::to_string);
        guard.save_to_disk();
        guard.sync_snapshot(&mut snapshots.lock().unwrap());
        (
            old_sid,
            profile_id,
            machine_id,
            cwd,
            model,
            effort,
            scope,
            permission_mode,
            active_bot_tag,
            policy,
            dev_ctx,
            skills_catalog,
            history_snapshot,
            chain_count,
            state_dir,
            bot_prompt,
        )
    };
    on_changed();

    let (
        old_sid,
        profile_id,
        machine_id,
        cwd,
        model,
        effort,
        scope,
        permission_mode,
        active_bot_tag,
        policy,
        dev_ctx,
        skills_catalog,
        history_snapshot,
        chain_count,
        state_dir,
        bot_prompt,
    ) = snap;

    // 2. 吊销旧令牌、关闭旧流与旧 Sheepcote Session
    if let Some(ref orch) = orchestrator {
        orch.revoke_turn_token(&conversation_id, None);
    }
    if let Some(ref sstreams) = session_streams {
        sstreams.close(&conversation_id);
    }
    if let Some(ref sid) = old_sid {
        let _ = bridge
            .rpc("agent.session_close", json!({ "session_id": sid }))
            .await;
    }

    let perm_tier = module::PermissionTier::resolve(scope, &permission_mode);
    let desired_access = if perm_tier == module::PermissionTier::Plan {
        "read_only"
    } else {
        "workspace"
    };
    let is_remote = machine_id
        .as_deref()
        .is_some_and(|m| !m.trim().is_empty() && m != "local" && bridge.machine_id().as_deref() != Some(m));

    // 3. 签发新周期编排句柄（仅暴露 handoff_commit）
    let new_orch_handle = if !is_remote
        && let Some(ref orch) = orchestrator
    {
        let spec_opt = {
            let guard = manager.lock().unwrap();
            build_lonewolf_turn_token_spec(&guard, &conversation_id, "handoff-resume")
        };
        spec_opt.and_then(|spec| orch.issue_turn_token(spec).ok())
    } else {
        None
    };

    // 4. 开启全新空上下文 Sheepcote Session（完整继承 DevTools MCP 与环境配置）
    let mut open_params = json!({
        "access": desired_access,
    });
    if let Some(ref pid) = profile_id {
        open_params["profile_id"] = json!(pid);
    }
    if let Some(ref m) = machine_id
        && m != "local"
    {
        open_params["machine"] = json!(m);
    }
    if let Some(ref c) = cwd {
        open_params["cwd"] = json!(c);
    }
    if let Some(ref m) = model {
        open_params["model"] = json!(m);
    }
    let mut mcp_specs = Vec::new();
    if let Some(ref dctx) = dev_ctx
        && let Some(mspec) = dctx.mcp_server_spec()
    {
        mcp_specs.push(mspec);
    }
    if let Some(ref hpath) = new_orch_handle
        && let Some(mspec) = orchestrator_mcp_server_spec(hpath)
    {
        mcp_specs.push(mspec);
    }
    let mut open_with_mcp = open_params.clone();
    let attached_mcp = if !mcp_specs.is_empty() {
        open_with_mcp["mcp_servers"] = json!(mcp_specs);
        true
    } else {
        false
    };
    let (open_res, mcp_fallback) = match bridge.rpc("agent.session_open", open_with_mcp).await {
        Ok(val) => (Ok(val), false),
        Err(err) if attached_mcp && !err.is::<BridgeBusy>() => {
            log::warn!(
                "[lonewolf] conv={} 换底重开 session 附带 MCP 失败，降级无 MCP 重试: {err}",
                conversation_id
            );
            (bridge.rpc("agent.session_open", open_params).await, true)
        }
        Err(err) => (Err(err), false),
    };

    let new_sid = match open_res.ok().and_then(|v| {
        v.get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string)
    }) {
        Some(sid) => sid,
        None => {
            if new_orch_handle.is_some()
                && let Some(ref orch) = orchestrator
            {
                orch.revoke_turn_token(&conversation_id, Some("handoff-resume"));
            }
            let mut guard = manager.lock().unwrap();
            if let Some(conv) = guard.conversations.get_mut(&conversation_id) {
                conv.backend_session_id = None;
                if let Some(ref mut lw) = conv.lone_wolf_state {
                    lw.phase = LoneWolfHandoffPhase::PausedForUser;
                    lw.pause_reason = Some(
                        "开启新上下文 Session 失败，已保留 handoff.md；请检查连接后点击继续。"
                            .to_string(),
                    );
                }
            }
            guard.set_turn_state(&conversation_id, AgentTurnState::Failed);
            guard.push_system_notice(
                &conversation_id,
                None,
                SystemNoticeLevel::Error,
                "独狼换底开启新上下文失败，已保留交接单，请稍后重试继续。",
            );
            guard.save_to_disk();
            guard.sync_snapshot(&mut snapshots.lock().unwrap());
            drop(guard);
            on_changed();
            return;
        }
    };

    // 5. 原子更新 Conversation：切换 backend_session_id、归零计数器、递增 Epoch、写入分割线消息
    let next_epoch = record.epoch.saturating_add(1);
    let stagnation_reason = detect_handoff_stagnation(&history_snapshot, &record);
    let stagnant = stagnation_reason.is_some();
    let pause_reason_opt: Option<String> = if record.fallback_generated {
        Some(record.summary.clone())
    } else if record.status == HandoffTaskStatus::Completed {
        Some("任务已完成并归档本周期交接单。".to_string())
    } else if record.status == HandoffTaskStatus::WaitingUser {
        Some("模型正在等待你的确认或决策，已清空上下文待命。".to_string())
    } else if chain_count >= policy.max_auto_handoffs_per_run {
        Some(format!(
            "已达到连续自动交接上限（{} 次），已暂停等待你确认后继续。",
            policy.max_auto_handoffs_per_run
        ))
    } else if let Some(reason) = stagnation_reason {
        Some(reason)
    } else {
        None
    };

    let will_auto_resume = pause_reason_opt.is_none();

    {
        let mut guard = manager.lock().unwrap();
        guard.set_backend_binding(
            &conversation_id,
            new_sid.clone(),
            machine_id.clone(),
            profile_id.clone(),
            cwd.clone(),
        );
        guard.set_session_access(&conversation_id, desired_access);
        if mcp_fallback {
            guard.set_session_mcp_handle(&conversation_id, None);
            guard.set_session_orchestrator_mcp(&conversation_id, None);
        } else {
            guard.set_session_mcp_handle(
                &conversation_id,
                dev_ctx.as_ref().and_then(|c| c.handle_path.clone()),
            );
            guard.set_session_orchestrator_mcp(&conversation_id, new_orch_handle.clone());
        }
        guard.push_handoff_divider_message(&conversation_id, record.clone(), next_epoch);
        if let Some(conv) = guard.conversations.get_mut(&conversation_id) {
            conv.context_tokens = 0;
            conv.input_tokens = 0;
            conv.output_tokens = 0;
            conv.cache_read_tokens = 0;
            conv.cache_write_tokens = 0;
            conv.projected_seq = 0;
            conv.session_projected_seq = 0;
            conv.last_delta_msg_chars = None;
            let msg_len = conv.messages.len();
            if let Some(ref mut lw) = conv.lone_wolf_state {
                lw.epoch = next_epoch;
                lw.steps_in_epoch = 0;
                lw.steps_since_handoff_req = 0;
                lw.committed_epoch = None;
                lw.pending_trigger = None;
                lw.handoff_started_at_ms = None;
                lw.seen_tool_call_ids.clear();
                lw.active_tool_call_ids.clear();
                lw.assistant_segment_counted = false;
                lw.tool_batch_counted = false;
                lw.epoch_start_message_idx = msg_len;
                if record.status == HandoffTaskStatus::Completed {
                    lw.pending_handoff_epoch = None;
                    if let Some(ref sd) = state_dir {
                        cleanup_active_handoff_pointer(sd, &conversation_id);
                    }
                    if let Some(fb) = lw.workspace_fallback_file.take() {
                        cleanup_workspace_fallback_handoff(&fb);
                    }
                } else {
                    lw.pending_handoff_epoch = Some(record.epoch);
                }
                if will_auto_resume {
                    lw.phase = LoneWolfHandoffPhase::Resuming;
                    lw.auto_handoff_chain_count = lw.auto_handoff_chain_count.saturating_add(1);
                    lw.pause_reason = None;
                } else {
                    lw.phase = LoneWolfHandoffPhase::PausedForUser;
                    lw.pause_reason = pause_reason_opt.clone();
                }
            }
        }
        if !will_auto_resume {
            if let Some(ref reason) = pause_reason_opt
                && (record.fallback_generated
                    || chain_count >= policy.max_auto_handoffs_per_run
                    || stagnant)
            {
                guard.push_system_notice(
                    &conversation_id,
                    None,
                    SystemNoticeLevel::Warning,
                    reason,
                );
            }
            guard.set_turn_state(&conversation_id, AgentTurnState::Completed);
        } else {
            guard.set_turn_state(&conversation_id, AgentTurnState::Running);
        }
        guard.save_to_disk();
        guard.sync_snapshot(&mut snapshots.lock().unwrap());
    }
    on_changed();

    if !will_auto_resume {
        if new_orch_handle.is_some()
            && let Some(ref orch) = orchestrator
        {
            orch.revoke_turn_token(&conversation_id, Some("handoff-resume"));
        }
        return;
    }

    // 6. 读取 handoff.md 正文，内联注入并发起新周期第一轮 turn_start
    let handoff_loaded = state_dir
        .as_deref()
        .and_then(|sd| read_handoff_file(sd, &conversation_id, Some(record.epoch)).ok());
    let (file_path_opt, handoff_md) = match handoff_loaded {
        Some((_, _, p, content)) => (Some(p), content),
        None => (None, record.summary.clone()),
    };

    let mut sections = Vec::new();
    if let (Some(tag), Some(prompt)) = (active_bot_tag.as_deref(), bot_prompt.as_deref()) {
        sections.push(format!("[Bot: @{tag}]\n{prompt}"));
    }
    if let Some(ref dctx) = dev_ctx {
        sections.push(dctx.format_prompt_section());
    }
    if let Some(ref catalog) = skills_catalog {
        sections.push(catalog.clone());
    }
    sections.push(build_resume_handoff_section_with_history(
        record.epoch,
        next_epoch,
        Some(&record),
        &history_snapshot,
        file_path_opt.as_deref(),
        &handoff_md,
    ));

    let mut start_params = json!({
        "session_id": new_sid,
        "prompt": [{ "type": "text", "text": sections.join("\n\n") }],
        "access": desired_access,
        "approval_mode": perm_tier.approval_mode(),
    });
    if let Some(ref m) = model
        && !m.trim().is_empty()
    {
        start_params["model"] = json!(m);
    }
    if let Some(ref e) = effort
        && !e.trim().is_empty()
    {
        start_params["effort"] = json!(e);
    }

    let new_turn_id = match bridge.rpc("agent.turn_start", start_params).await {
        Ok(val) => val
            .get("turn_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        Err(err) => {
            if new_orch_handle.is_some()
                && let Some(ref orch) = orchestrator
            {
                orch.revoke_turn_token(&conversation_id, Some("handoff-resume"));
            }
            let mut guard = manager.lock().unwrap();
            if let Some(conv) = guard.conversations.get_mut(&conversation_id)
                && let Some(ref mut lw) = conv.lone_wolf_state
            {
                lw.phase = LoneWolfHandoffPhase::PausedForUser;
                lw.pause_reason = Some(format!("新周期自动启动失败（{err}），点击继续重试。"));
            }
            guard.set_turn_state(&conversation_id, AgentTurnState::Failed);
            guard.push_system_notice(
                &conversation_id,
                None,
                SystemNoticeLevel::Warning,
                &format!("新上下文已就绪但自动续跑失败（{err}）；交接单已保留，请点击继续或手动发送消息。"),
            );
            guard.save_to_disk();
            guard.sync_snapshot(&mut snapshots.lock().unwrap());
            drop(guard);
            on_changed();
            return;
        }
    };

    let Some(new_turn_id) = new_turn_id else {
        if new_orch_handle.is_some()
            && let Some(ref orch) = orchestrator
        {
            orch.revoke_turn_token(&conversation_id, Some("handoff-resume"));
        }
        return;
    };

    if new_orch_handle.is_some()
        && let Some(ref orch) = orchestrator
    {
        let _ = orch.update_token_turn_id(&conversation_id, &new_turn_id);
    }
    if let Some(ref sstreams) = session_streams {
        sstreams.reopen(&conversation_id);
    }

    match bridge
        .open_stream(
            "agent.turn_attach",
            json!({
                "session_id": new_sid,
                "turn_id": new_turn_id,
            }),
        )
        .await
    {
        Ok(stream) => {
            spawn_turn_stream_consumer_with_session_streams(
                conversation_id,
                new_turn_id,
                stream,
                Some(bridge),
                manager,
                snapshots,
                active_streams,
                session_streams,
                orchestrator,
                on_changed,
            );
        }
        Err(err) => {
            log::warn!(
                "[lonewolf] conv={} turn={} attach 失败: {err}",
                conversation_id,
                new_turn_id
            );
            let mut guard = manager.lock().unwrap();
            if let Some(conv) = guard.conversations.get_mut(&conversation_id)
                && let Some(ref mut lw) = conv.lone_wolf_state
            {
                lw.phase = LoneWolfHandoffPhase::PausedForUser;
                lw.pause_reason = Some(format!("挂载新周期流失败（{err}），交接单已保留。"));
            }
            guard.set_turn_state(&conversation_id, AgentTurnState::Failed);
            guard.save_to_disk();
            guard.sync_snapshot(&mut snapshots.lock().unwrap());
            drop(guard);
            on_changed();
        }
    }
}

/// 供 `v1.agent.handoff.resume` 调用：用户确认后清零连续交接计数并加载 `handoff.md` 继续执行。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_lonewolf_manual_resume(
    conversation_id: String,
    bridge: Arc<dyn Bridge>,
    manager: Arc<Mutex<AgentManager>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    active_streams: ActiveStreamMap,
    session_streams: Option<SessionStreamMap>,
    orchestrator: Option<Arc<OrchestratorEndpoint>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
) -> anyhow::Result<Value> {
    let (
        backend_sid_opt,
        profile_id,
        machine_id,
        cwd,
        model,
        effort,
        scope,
        permission_mode,
        active_bot_tag,
        dev_ctx,
        skills_catalog,
        history_snapshot,
        state_dir,
        bot_prompt,
        pending_epoch,
        current_epoch,
        record_opt,
    ) = {
        let mut guard = manager.lock().unwrap();
        let conv = guard
            .conversations
            .get_mut(&conversation_id)
            .ok_or_else(|| anyhow::anyhow!("会话不存在: {conversation_id}"))?;
        if !conv.execution_mode.is_lonewolf() {
            anyhow::bail!("仅 @lonewolf 独狼会话支持 handoff.resume");
        }
        let lw = conv
            .lone_wolf_state
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("缺少独狼状态"))?;
        lw.auto_handoff_chain_count = 0;
        lw.pause_reason = None;
        let pending_ep = lw
            .pending_handoff_epoch
            .or_else(|| lw.history.last().map(|r| r.epoch))
            .ok_or_else(|| anyhow::anyhow!("当前会话没有可恢复的 handoff.md"))?;
        let cur_ep = lw.epoch;
        let rec = lw.record_for_epoch(pending_ep).cloned();
        let hist = lw.history.clone();
        let bsid = conv.backend_session_id.clone();
        let pid = conv.profile_id.clone();
        let mid = conv.machine_id.clone();
        let c = conv.cwd.clone();
        let m = conv.model.clone();
        let e = conv.effort.clone();
        let sc = conv.scope;
        let pm = conv.permission_mode.clone();
        let tag = conv.active_bot_tag.clone();
        let dctx = guard.dev_session_context(&conversation_id).cloned();
        let sk_cat = guard
            .session_l1_skills_catalog(&conversation_id)
            .map(str::to_string);
        let sd = resolve_lonewolf_state_dir(&guard, orchestrator.as_deref());
        let bp = tag
            .as_deref()
            .and_then(|t| guard.cached_bot_prompt(t))
            .map(str::to_string);
        (
            bsid, pid, mid, c, m, e, sc, pm, tag, dctx, sk_cat, hist, sd, bp, pending_ep, cur_ep,
            rec,
        )
    };

    let perm_tier = module::PermissionTier::resolve(scope, &permission_mode);
    let desired_access = if perm_tier == module::PermissionTier::Plan {
        "read_only"
    } else {
        "workspace"
    };
    let is_remote = machine_id
        .as_deref()
        .is_some_and(|m| !m.trim().is_empty() && m != "local" && bridge.machine_id().as_deref() != Some(m));

    let orch_handle = if !is_remote
        && let Some(ref orch) = orchestrator
    {
        let spec_opt = {
            let guard = manager.lock().unwrap();
            build_lonewolf_turn_token_spec(&guard, &conversation_id, "handoff-manual-resume")
        };
        spec_opt.and_then(|spec| orch.issue_turn_token(spec).ok())
    } else {
        None
    };

    // 若崩溃发生在 Rotating 导致 backend_session_id 为空，先补开全新 Session
    let backend_sid = if let Some(sid) = backend_sid_opt {
        sid
    } else {
        let mut open_params = json!({ "access": desired_access });
        if let Some(ref pid) = profile_id {
            open_params["profile_id"] = json!(pid);
        }
        if let Some(ref m) = machine_id
            && m != "local"
        {
            open_params["machine"] = json!(m);
        }
        if let Some(ref c) = cwd {
            open_params["cwd"] = json!(c);
        }
        if let Some(ref m) = model {
            open_params["model"] = json!(m);
        }
        let mut mcp_specs = Vec::new();
        if let Some(ref dctx) = dev_ctx
            && let Some(mspec) = dctx.mcp_server_spec()
        {
            mcp_specs.push(mspec);
        }
        if let Some(ref hpath) = orch_handle
            && let Some(mspec) = orchestrator_mcp_server_spec(hpath)
        {
            mcp_specs.push(mspec);
        }
        if !mcp_specs.is_empty() {
            open_params["mcp_servers"] = json!(mcp_specs);
        }
        let val = bridge.rpc("agent.session_open", open_params).await?;
        let sid = val
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("session_open 响应缺少 session_id"))?
            .to_string();
        let mut guard = manager.lock().unwrap();
        guard.set_backend_binding(
            &conversation_id,
            sid.clone(),
            machine_id.clone(),
            profile_id.clone(),
            cwd.clone(),
        );
        guard.set_session_access(&conversation_id, desired_access);
        guard.set_session_orchestrator_mcp(&conversation_id, orch_handle.clone());
        sid
    };

    let (file_path_opt, handoff_md) = match state_dir
        .as_deref()
        .and_then(|sd| read_handoff_file(sd, &conversation_id, Some(pending_epoch)).ok())
    {
        Some((_, _, p, content)) => (Some(p), content),
        None => anyhow::bail!("未能读取 Epoch #{pending_epoch} 的 handoff.md"),
    };

    let mut sections = Vec::new();
    if let (Some(tag), Some(prompt)) = (active_bot_tag.as_deref(), bot_prompt.as_deref()) {
        sections.push(format!("[Bot: @{tag}]\n{prompt}"));
    }
    if let Some(ref dctx) = dev_ctx {
        sections.push(dctx.format_prompt_section());
    }
    if let Some(ref catalog) = skills_catalog {
        sections.push(catalog.clone());
    }
    sections.push(build_resume_handoff_section_with_history(
        pending_epoch,
        current_epoch,
        record_opt.as_ref(),
        &history_snapshot,
        file_path_opt.as_deref(),
        &handoff_md,
    ));

    let mut start_params = json!({
        "session_id": backend_sid,
        "prompt": [{ "type": "text", "text": sections.join("\n\n") }],
        "access": desired_access,
        "approval_mode": perm_tier.approval_mode(),
    });
    if let Some(ref m) = model
        && !m.trim().is_empty()
    {
        start_params["model"] = json!(m);
    }
    if let Some(ref e) = effort
        && !e.trim().is_empty()
    {
        start_params["effort"] = json!(e);
    }

    let val = bridge
        .rpc("agent.turn_start", start_params)
        .await
        .inspect_err(|_| {
            if orch_handle.is_some()
                && let Some(orch) = &orchestrator
            {
                orch.revoke_turn_token(&conversation_id, Some("handoff-manual-resume"));
            }
        })?;
    let turn_id = val
        .get("turn_id")
        .and_then(Value::as_str)
        .unwrap_or("turn-lw-resume")
        .to_string();
    if orch_handle.is_some()
        && let Some(ref orch) = orchestrator
    {
        let _ = orch.update_token_turn_id(&conversation_id, &turn_id);
    }
    let conv_json = {
        let mut guard = manager.lock().unwrap();
        if let Some(conv) = guard.conversations.get_mut(&conversation_id)
            && let Some(ref mut lw) = conv.lone_wolf_state
        {
            lw.phase = LoneWolfHandoffPhase::Resuming;
            lw.pending_handoff_epoch = Some(pending_epoch);
        }
        guard.set_turn_state(&conversation_id, AgentTurnState::Running);
        guard.save_to_disk();
        guard.sync_snapshot(&mut snapshots.lock().unwrap());
        guard
            .get(&conversation_id)
            .map(|c| c.to_broadcast_json())
            .unwrap_or(Value::Null)
    };
    on_changed();

    if let Some(ref sstreams) = session_streams {
        sstreams.reopen(&conversation_id);
    }
    if let Ok(stream) = bridge
        .open_stream(
            "agent.turn_attach",
            json!({ "session_id": backend_sid, "turn_id": turn_id }),
        )
        .await
    {
        spawn_turn_stream_consumer_with_session_streams(
            conversation_id,
            turn_id.clone(),
            stream,
            Some(bridge),
            manager,
            snapshots,
            active_streams,
            session_streams,
            orchestrator,
            on_changed,
        );
    }

    Ok(json!({
        "ok": true,
        "turnId": turn_id,
        "conversation": conv_json,
    }))
}

/// 消费 Bridge 广播的通用事件：仅凭 `BackendSessionRoute` 按 `backend_session_id` 精准分流至 Thread 或 SubagentRun，
/// 零依赖 Sheepcote 侧任何 ewe 产品语义字段。
#[allow(clippy::too_many_arguments)]
pub fn handle_hosted_domain_event(
    event: &DomainEvent,
    bridge: Option<Arc<dyn Bridge>>,
    manager: &Arc<Mutex<AgentManager>>,
    snapshots: &Arc<Mutex<LiveSnapshotStore>>,
    active_streams: &ActiveStreamMap,
    orchestrator: Option<&Arc<OrchestratorEndpoint>>,
    on_changed: &Arc<dyn Fn() + Send + Sync>,
) -> bool {
    let DomainEvent::AgentTurnUpdated {
        conversation_id: session_id,
        turn_id,
        state,
        delta,
        ..
    } = event
    else {
        return false;
    };

    let route = manager
        .lock()
        .unwrap()
        .find_route_by_backend_session_id(session_id);
    match route {
        Some(BackendSessionRoute::Thread { conversation_id }) => {
            let should_update = {
                let mut guard = manager.lock().unwrap();
                if guard.get(&conversation_id).is_some_and(|c| {
                    c.active_channel.is_some()
                        || c.active_turn_id
                            .as_deref()
                            .is_some_and(|cur| cur != turn_id)
                }) {
                    return false;
                }
                if let Some(chunk) = delta {
                    guard.append_assistant_delta(&conversation_id, turn_id, chunk);
                }
                let resolved_state = match state {
                    AgentTurnState::Cancelled => {
                        guard.resolve_turn_cancelled_state(&conversation_id, turn_id)
                    }
                    AgentTurnState::Completed
                    | AgentTurnState::Failed
                    | AgentTurnState::Interrupted
                    | AgentTurnState::Unknown => {
                        guard.converge_embedded_subagents(&conversation_id, turn_id, *state);
                        *state
                    }
                    AgentTurnState::Idle
                    | AgentTurnState::Running
                    | AgentTurnState::WaitingPermission => *state,
                };
                guard.set_turn_state(&conversation_id, resolved_state);
                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                true
            };
            if should_update {
                on_changed();
            }
            should_update
        }
        Some(BackendSessionRoute::Subagent {
            conversation_id,
            run_id,
        }) => {
            let (resume_plan, wait_event) = {
                let mut guard = manager.lock().unwrap();
                let already_streamed = guard.get_subagent_run(&conversation_id, &run_id).is_some_and(
                    |r| {
                        matches!(
                            r.carrier,
                            SubagentCarrier::Hosted {
                                active_channel: Some(_),
                                ..
                            }
                        )
                    },
                );
                if already_streamed {
                    return false;
                }
                if let Some(chunk) = delta {
                    guard.append_subagent_delta(&conversation_id, &run_id, turn_id, chunk);
                }
                guard.set_subagent_state(&conversation_id, &run_id, *state, None);
                let wait_ev = if matches!(
                    state,
                    AgentTurnState::Completed
                        | AgentTurnState::Cancelled
                        | AgentTurnState::Interrupted
                        | AgentTurnState::Failed
                        | AgentTurnState::Unknown
                ) {
                    let summary = guard
                        .get_subagent_run(&conversation_id, &run_id)
                        .and_then(|r| r.summary);
                    Some(SubagentWaitEvent::Terminal {
                        state: *state,
                        summary,
                        error: None,
                    })
                } else {
                    None
                };
                let plan = if wait_ev.is_some() {
                    guard
                        .claim_idle_parent_auto_resume_for_parent(&conversation_id)
                        .0
                } else {
                    None
                };
                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                (plan, wait_ev)
            };
            if let (Some(ev), Some(orch)) = (wait_event, orchestrator) {
                orch.notify_subagent_waiter(&run_id, ev);
            }
            on_changed();
            if let (Some(plan), Some(br)) = (resume_plan, bridge) {
                let mgr = Arc::clone(manager);
                let snaps = Arc::clone(snapshots);
                let streams = Arc::clone(active_streams);
                let orch = orchestrator.cloned();
                let notify = Arc::clone(on_changed);
                tokio::spawn(async move {
                    execute_idle_parent_auto_resume(plan, br, mgr, snaps, streams, orch, notify)
                        .await;
                });
            }
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::BotStore;
    use crate::orchestrator::TurnTokenSpec;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn stream_deduper_dedups_mirrored_deltas_in_either_order_and_preserves_distinct_chunks() {
        let mut dedup = StreamDeduper::default();
        let key = MirroredDeltaKey {
            scope_sid: Some("sub-1".into()),
            scope_tc: Some("tc-1".into()),
            ev_type: "text_delta".into(),
            text: "hello".into(),
        };

        // Turn 流先到达 -> 放行；Session 流随后镜像到达 -> 去重跳过
        assert!(!dedup.should_skip(false, key.clone()));
        assert!(dedup.should_skip(true, key.clone()));

        // 同一个 text 在两条流上第二次合法出现 -> 先到放行、后到跳过
        assert!(!dedup.should_skip(true, key.clone()));
        assert!(dedup.should_skip(false, key.clone()));

        // clear_session_pending 清空未配对记录
        assert!(!dedup.should_skip(false, key.clone()));
        dedup.clear_session_pending();
        assert!(!dedup.should_skip(true, key));
    }

    #[test]
    fn session_stream_map_tracks_replacement_close_and_reopen() {
        let map = SessionStreamMap::new();
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (tx2, mut rx2) = mpsc::unbounded_channel();

        assert!(map.insert_sender("conv-1".into(), tx1.clone()).is_none());
        assert!(map.is_attached("conv-1"));
        assert!(map.is_current("conv-1", &tx1));

        // 替换为新流后，旧流的 remove_if_same 不得误删新流
        let prev = map.insert_sender("conv-1".into(), tx2.clone());
        assert!(prev.is_some());
        assert!(!map.remove_if_same("conv-1", &tx1));
        assert!(map.is_current("conv-1", &tx2));

        // close 会向当前活跃流发送 Close 并标记 closed，reopen 清除 closed 标记
        map.close("conv-1");
        assert!(map.is_closed("conv-1"));
        assert!(!map.is_attached("conv-1"));
        assert!(matches!(rx2.try_recv(), Ok(BridgeStreamOutgoing::Close)));
        assert!(rx1.try_recv().is_err());

        map.reopen("conv-1");
        assert!(!map.is_closed("conv-1"));
    }

    #[test]
    fn helpers_map_subagent_states_normalize_tools_and_exclude_orchestrator_mcp_from_embedded() {
        assert_eq!(
            map_subagent_state(Some("running"), None, None),
            Some(AgentTurnState::Running)
        );
        assert_eq!(
            map_subagent_state(Some("completed"), Some("cancelled"), None),
            Some(AgentTurnState::Cancelled)
        );
        assert_eq!(
            map_subagent_state(Some("completed"), None, Some("boom")),
            Some(AgentTurnState::Failed)
        );
        assert_eq!(
            map_subagent_state(Some("waiting_permission"), None, None),
            Some(AgentTurnState::WaitingPermission)
        );

        assert_eq!(normalize_tool_kind(Some("bash")), "command");
        assert_eq!(normalize_tool_kind(Some("read_file")), "read");
        assert_eq!(normalize_tool_kind(Some("patch")), "edit");
        assert_eq!(normalize_tool_kind(Some("task")), "subagent");
        assert_eq!(normalize_tool_status("completed"), "done");
        assert_eq!(normalize_tool_status("waiting_permission"), "blocked");
        assert_eq!(normalize_tool_status("aborted"), "cancelled");

        // 内生 ACP 子代理工具应识别为 embedded subagent
        assert!(is_embedded_subagent_tool_call("subagent", "Task: inspect", None));
        assert!(is_embedded_subagent_tool_call(
            "other",
            "custom",
            Some(r#"{"subagent_type":"explorer"}"#)
        ));
        // ewe-orchestrator MCP 工具绝不能误判为内生 ACP subagent
        assert!(!is_embedded_subagent_tool_call(
            "subagent",
            "ewe-orchestrator/subagent_run",
            None
        ));
        assert!(!is_embedded_subagent_tool_call("other", "thread_spawn", None));
    }

    #[tokio::test]
    async fn turn_stream_projects_tools_embedded_subagent_permissions_and_revokes_token_on_complete()
    {
        let base = std::env::temp_dir().join(format!(
            "ewe-streams-turn-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));

        let (turn_id, _) = {
            let mut g = manager.lock().unwrap();
            let pair = g.record_user_turn("conv-1", None, None, "run check".into());
            g.set_backend_binding("conv-1", "bs-root".into(), None, None, None);
            pair
        };

        let orch = OrchestratorEndpoint::start(
            base.clone(),
            Arc::clone(&manager),
            bots,
            Arc::clone(&snapshots),
            Arc::clone(&active_streams),
            None,
            None,
            None,
            None,
            Arc::new(|| {}),
        )
        .await
        .unwrap();

        let handle_path = orch
            .issue_turn_token(TurnTokenSpec {
                parent_conversation_id: "conv-1".into(),
                turn_id: turn_id.clone(),
                caller_depth: 0,
                caller_bot_tag: None,
                caller_read_only: false,
                allow_thread_tools: true,
                allow_subagent_tools: true,
                allow_handoff_tools: false,
                require_allowlisted_bot_tag_for_thread_spawn: false,
                child_max_access: "workspace".into(),
                allowed_bots: vec![],
                default_profile_id: None,
                default_cwd: None,
                default_machine_id: None,
                dev_mcp_spec: None,
                dev_prompt_section: None,
            })
            .unwrap();
        assert!(handle_path.is_file());

        let (out_tx, _out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::channel(64);
        let stream = BridgeStream::new(11, out_tx, in_rx);

        spawn_turn_stream_consumer_with_session_streams(
            "conv-1".into(),
            turn_id.clone(),
            stream,
            None,
            Arc::clone(&manager),
            Arc::clone(&snapshots),
            Arc::clone(&active_streams),
            None,
            Some(Arc::clone(&orch)),
            Arc::new(|| {}),
        );

        let send = |v: Value| {
            in_tx
                .try_send(BridgeStreamFrame::Data(serde_json::to_vec(&v).unwrap()))
                .unwrap();
        };

        // 1. 根思考、根工具调用、ACP 子代理拍平投影、scoped 文本、待审批请求、最终完成
        send(json!({ "seq": 1, "event": { "type": "thought_delta", "text": "analyzing" } }));
        send(json!({
            "seq": 2,
            "event": {
                "type": "tool_call",
                "tool_call_id": "tc-cmd-1",
                "kind": "bash",
                "title": "cargo test",
                "status": "running",
                "input_summary": "cargo test"
            }
        }));
        send(json!({
            "seq": 3,
            "event": {
                "type": "subagent_updated",
                "session_id": "bs-embedded-1",
                "title": "Code Reviewer",
                "description": "reviewer",
                "state": "running",
                "meta": { "parentToolCallId": "tc-cmd-1" }
            }
        }));
        send(json!({
            "seq": 4,
            "scope_session_id": "bs-embedded-1",
            "scope_tool_call_id": "tc-cmd-1",
            "event": { "type": "text_delta", "text": "looks good" }
        }));
        send(json!({
            "seq": 5,
            "event": {
                "type": "permission_requested",
                "request_id": "perm-99",
                "title": "Allow write",
                "options": ["allow", "deny"]
            }
        }));
        send(json!({ "seq": 6, "event": { "type": "text_delta", "text": "All done." } }));
        send(json!({ "seq": 7, "event": { "type": "turn_completed" } }));

        for _ in 0..80 {
            if !handle_path.exists()
                && manager
                    .lock()
                    .unwrap()
                    .get("conv-1")
                    .is_some_and(|c| c.active_channel.is_none())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 回合结束后：句柄吊销、无孤儿侧栏会话、内容/思考/工具/内生子代理完整投影、待审批已清空
        assert!(!handle_path.exists());
        let g = manager.lock().unwrap();
        assert_eq!(g.sessions().len(), 1, "embedded subagent must not create sidebar thread");
        let conv = g.get("conv-1").unwrap();
        assert_eq!(conv.turn_state, Some(AgentTurnState::Completed));
        assert!(conv.active_channel.is_none());
        assert!(conv.pending_permissions.is_empty());
        assert_eq!(conv.subagent_runs.len(), 1);
        assert_eq!(conv.subagent_runs[0].title, "Code Reviewer");
        assert!(
            conv.subagent_runs[0]
                .transcript
                .iter()
                .any(|m| m.content.contains("looks good"))
        );
        let assistant = conv.messages.last().unwrap();
        assert_eq!(assistant.content, "All done.");
        assert_eq!(assistant.thinking.as_deref(), Some("analyzing"));
        assert!(assistant.steps.iter().any(|s| s.kind == "command"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn hosted_subagent_stream_handoffs_seamlessly_to_promoted_thread_without_dropping_frames()
    {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));

        let run_id = {
            let mut g = manager.lock().unwrap();
            let (tid, _) = g.record_user_turn("conv-parent", None, None, "delegate".into());
            let run = g.register_hosted_subagent_run(
                "conv-parent",
                &tid,
                Some("tc-sub".into()),
                "Investigate".into(),
                Some("explorer".into()),
                None,
                "bs-sub-promote".into(),
                Some("bt-sub-1".into()),
                Some("claude".into()),
                Some("local".into()),
                Some("read_only".into()),
                false,
                None,
                Some("check issue".into()),
            );
            run.id
        };

        let (out_tx, _out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::channel(64);
        let stream = BridgeStream::new(22, out_tx, in_rx);

        spawn_subagent_stream_consumer(
            "conv-parent".into(),
            run_id.clone(),
            "bs-sub-promote".into(),
            "bt-sub-1".into(),
            stream,
            None,
            Arc::clone(&manager),
            Arc::clone(&snapshots),
            Arc::clone(&active_streams),
            None,
            Arc::new(|| {}),
        );

        // 1. Promote 前的帧写入 SubagentRun
        in_tx
            .send(BridgeStreamFrame::Data(
                serde_json::to_vec(&json!({
                    "seq": 1,
                    "event": { "type": "text_delta", "text": "part-1 " }
                }))
                .unwrap(),
            ))
            .await
            .unwrap();

        for _ in 0..50 {
            let seen = manager
                .lock()
                .unwrap()
                .get_subagent_run("conv-parent", &run_id)
                .is_some_and(|r| r.transcript.iter().any(|m| m.content.contains("part-1")));
            if seen {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 2. 运行中一键 Promote：路由原子切到新 Thread
        let promoted_id = manager
            .lock()
            .unwrap()
            .promote_subagent_run("conv-parent", &run_id)
            .unwrap()
            .promoted_thread
            .id;

        // 3. 同一条流继续吐出的帧必须零丢失投影到新 Thread
        in_tx
            .send(BridgeStreamFrame::Data(
                serde_json::to_vec(&json!({
                    "seq": 2,
                    "event": { "type": "text_delta", "text": "part-2" }
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
        in_tx
            .send(BridgeStreamFrame::Data(
                serde_json::to_vec(&json!({
                    "seq": 3,
                    "event": { "type": "turn_completed" }
                }))
                .unwrap(),
            ))
            .await
            .unwrap();

        for _ in 0..80 {
            let done = manager
                .lock()
                .unwrap()
                .get(&promoted_id)
                .is_some_and(|c| c.turn_state == Some(AgentTurnState::Completed));
            if done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let g = manager.lock().unwrap();
        let promoted = g.get(&promoted_id).unwrap();
        assert_eq!(promoted.turn_state, Some(AgentTurnState::Completed));
        let full_text: String = promoted
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::Assistant)
            .map(|m| m.content.as_str())
            .collect();
        assert!(
            full_text.contains("part-1") && full_text.contains("part-2"),
            "promoted thread must retain pre-promote and post-promote deltas, got: {full_text:?}"
        );
    }

    #[test]
    fn handle_hosted_domain_event_routes_by_backend_session_and_respects_active_stream() {
        let manager = Arc::new(Mutex::new(AgentManager::new()));
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let active_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let on_changed: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let (turn_id, run_id) = {
            let mut g = manager.lock().unwrap();
            let (tid, _) = g.record_user_turn("conv-a", None, None, "hi".into());
            g.set_backend_binding("conv-a", "bs-thread-a".into(), None, None, None);
            g.set_active_turn_and_channel("conv-a", Some(tid.clone()), None);
            let run = g.register_hosted_subagent_run(
                "conv-a",
                &tid,
                None,
                "Worker".into(),
                None,
                None,
                "bs-sub-a".into(),
                Some("bt-sub-a".into()),
                None,
                None,
                None,
                false,
                None,
                None,
            );
            (tid, run.id)
        };

        // 1. 匹配 Thread 路由且未处于 active_channel 时，追加 delta 并更新状态
        let ev_thread = DomainEvent::AgentTurnUpdated {
            conversation_id: "bs-thread-a".into(),
            turn_id: turn_id.clone(),
            state: AgentTurnState::Running,
            delta: Some("hello ".into()),
            parent_session_id: None,
        };
        assert!(handle_hosted_domain_event(
            &ev_thread,
            None,
            &manager,
            &snapshots,
            &active_streams,
            None,
            &on_changed,
        ));
        assert_eq!(
            manager
                .lock()
                .unwrap()
                .get("conv-a")
                .unwrap()
                .messages
                .last()
                .unwrap()
                .content,
            "hello "
        );

        // 2. 已挂载 active_channel 时忽略重复广播事件，避免双写
        manager
            .lock()
            .unwrap()
            .set_active_turn_and_channel("conv-a", Some(turn_id.clone()), Some(9));
        assert!(!handle_hosted_domain_event(
            &ev_thread,
            None,
            &manager,
            &snapshots,
            &active_streams,
            None,
            &on_changed,
        ));

        // 3. 匹配 Hosted Subagent 路由时直接更新 SubagentRun 的内容与终态
        let ev_sub = DomainEvent::AgentTurnUpdated {
            conversation_id: "bs-sub-a".into(),
            turn_id: "bt-sub-a".into(),
            state: AgentTurnState::Completed,
            delta: Some("sub-result".into()),
            parent_session_id: None,
        };
        assert!(handle_hosted_domain_event(
            &ev_sub,
            None,
            &manager,
            &snapshots,
            &active_streams,
            None,
            &on_changed,
        ));
        {
            let g = manager.lock().unwrap();
            let sub = g.get_subagent_run("conv-a", &run_id).unwrap();
            assert_eq!(sub.state, AgentTurnState::Completed);
            assert!(sub.transcript.iter().any(|m| m.content == "sub-result"));
        }

        // 4. 未知 backend_session_id 返回 false
        let ev_unknown = DomainEvent::AgentTurnUpdated {
            conversation_id: "bs-unknown".into(),
            turn_id: "bt-x".into(),
            state: AgentTurnState::Completed,
            delta: None,
            parent_session_id: None,
        };
        assert!(!handle_hosted_domain_event(
            &ev_unknown,
            None,
            &manager,
            &snapshots,
            &active_streams,
            None,
            &on_changed,
        ));
    }
}
