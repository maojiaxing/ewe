//! Agent 流消费、ACP 事件投影与断线续流（`streams`）：
//! - Thread 流（`spawn_turn_stream_consumer*`）：将根事件投影至 `Conversation`，将 ACP `subagent_updated` 与
//!   `scope_session_id`/`scope_tool_call_id` 拍平投影至本 Thread 的 `subagent_runs`（绝不伪造侧栏会话）；
//! - Hosted Subagent 流（`spawn_subagent_stream_consumer`）：将独立 Sheepcote Session 流投影至 `SubagentRun`，
//!   并在运行中被一键 Promote 时依据 `BackendSessionRoute` 原子切流至新 Thread，零丢帧；
//! - `handle_hosted_domain_event`：仅凭 `BackendSessionRoute` 精准分流，零依赖 Sheepcote 侧任何 ewe 字段。

use super::{
    AgentEffortOption, AgentManager, AgentModelOption, BackendSessionRoute, ChatMessage,
    Conversation, IdleParentResumePlan, MessageRole, PendingPermission, StepLink, SubagentCarrier,
    SystemNoticeLevel, ToolStep, module, turn_state_to_step_status, write_conversations_snapshot,
};
use crate::{
    bridge::{
        AgentTurnState, Bridge, BridgeStream, BridgeStreamFrame, BridgeStreamOutgoing, DomainEvent,
        TurnControlDecision,
    },
    orchestrator::{OrchestratorEndpoint, SubagentWaitEvent},
    snapshot::LiveSnapshotStore,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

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

struct ProjectedOutcome {
    changed: bool,
    saw_terminal: bool,
    should_notify_now: bool,
    saw_subagent_activity: bool,
    resume_plan: Option<IdleParentResumePlan>,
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

fn is_orchestrator_mcp_tool(title: &str) -> bool {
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
                        model_provenance: None,
                        session_message: None,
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
                    id: tool_id,
                    kind,
                    label: title,
                    target,
                    command,
                    output,
                    status,
                    link,
                    ..Default::default()
                },
            );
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

            // 硬拦截：只读 Bot 禁写工具直接自动拒绝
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
        "replay_truncated" if scoped_run_id.is_none() => {
            guard.mark_history_incomplete(root_conv_id, true);
            outcome.changed = true;
        }
        "turn_completed" | "completed" if scoped_run_id.is_none() => {
            guard.converge_embedded_subagents(root_conv_id, turn_id, AgentTurnState::Completed);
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

/// 启动 Thread 后台流消费任务（兼容旧 7 参数签名）。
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
        None,
        on_changed,
    );
}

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

    // 唤醒前先签发新的 Orchestrator Turn Token（若支持编排）
    if let Some(ref orch) = orchestrator {
        let _ = orch.refresh_turn_token_for_resume(&plan.parent_conversation_id, "auto-resume");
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

    let new_turn_id = match bridge.rpc("agent.turn_start", start_params).await {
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
        return;
    };

    if let Some(ref orch) = orchestrator {
        let _ = orch.refresh_turn_token_for_resume(&plan.parent_conversation_id, &new_turn_id);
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
            log::warn!("[agent-lazy-attach] conv={conversation_id} turn={turn_id} 失败: {err}");
            false
        }
    }
}

#[derive(Clone)]
pub struct TerminalCatchupQueue {
    tx: mpsc::UnboundedSender<String>,
    queued: Arc<Mutex<HashSet<String>>>,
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
        let queued = Arc::new(Mutex::new(HashSet::new()));
        let queued_worker = Arc::clone(&queued);
        tokio::spawn(async move {
            while let Some(conv_id) = rx.recv().await {
                let _ = lazy_attach_conversation(
                    conv_id.clone(),
                    Arc::clone(&bridge),
                    Arc::clone(&manager),
                    Arc::clone(&snapshots),
                    Arc::clone(&active_streams),
                    Arc::clone(&on_changed),
                )
                .await;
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
