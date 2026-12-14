//! 通用 Agent 对话与 Turn 状态机（Chatbox 后端内核）：
//! - 维护跨布局/跨端一致的 `Conversation`、消息记录、流式增量、`AgentTurnState` 与待审批队列；
//! - 发送消息时结合 `Project` 指令与 `@bot` 配置装配上下文；
//! - 向 `HostRegistry` 注册 `v1.agent.{send,cancel,approve,history}` 供 `defaults/mods/chatbox` 调用。

use crate::{
    bot::BotStore,
    bridge::{AgentTurnState, Bridge, TurnControlDecision},
    host::{HostModule, HostRegistry, host_methods},
    project::ProjectStore,
    snapshot::{LiveSnapshotStore, topics},
};
use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

static TURN_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    User,
    Assistant,
    System,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub role: MessageRole,
    pub content: String,
    #[serde(default)]
    pub bot_tag: Option<String>,
    #[serde(default)]
    pub turn_id: Option<String>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub active_bot_tag: Option<String>,
    #[serde(default)]
    pub turn_state: Option<AgentTurnState>,
    #[serde(default)]
    pub active_turn_id: Option<String>,
    #[serde(default)]
    pub active_channel: Option<u32>,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub pending_permissions: Vec<PendingPermission>,
}

impl Conversation {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            project_id: None,
            active_bot_tag: None,
            turn_state: None,
            active_turn_id: None,
            active_channel: None,
            messages: Vec::new(),
            pending_permissions: Vec::new(),
        }
    }
}

#[derive(Debug, Default)]
pub struct AgentManager {
    conversations: BTreeMap<String, Conversation>,
}

impl AgentManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_or_create(&mut self, conversation_id: &str) -> &mut Conversation {
        self.conversations
            .entry(conversation_id.to_string())
            .or_insert_with(|| Conversation::new(conversation_id))
    }

    pub fn get(&self, conversation_id: &str) -> Option<Conversation> {
        self.conversations.get(conversation_id).cloned()
    }

    pub fn list(&self) -> Vec<Conversation> {
        self.conversations.values().cloned().collect()
    }

    pub fn record_user_turn(
        &mut self,
        conversation_id: &str,
        project_id: Option<String>,
        bot_tag: Option<String>,
        text: String,
    ) -> (String, Conversation) {
        let turn_id = format!("turn-{}", TURN_SEQ.fetch_add(1, Ordering::Relaxed));
        let conv = self.get_or_create(conversation_id);
        if project_id.is_some() {
            conv.project_id = project_id;
        }
        if bot_tag.is_some() {
            conv.active_bot_tag = bot_tag.clone();
        }
        conv.turn_state = Some(AgentTurnState::Running);
        conv.active_turn_id = Some(turn_id.clone());
        conv.messages.push(ChatMessage {
            id: format!("msg-u-{}", conv.messages.len() + 1),
            role: MessageRole::User,
            content: text,
            bot_tag,
            turn_id: Some(turn_id.clone()),
        });
        (turn_id, conv.clone())
    }

    pub fn append_assistant_delta(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        delta: &str,
    ) {
        let conv = self.get_or_create(conversation_id);
        if let Some(last) = conv.messages.last_mut() {
            if last.role == MessageRole::Assistant && last.turn_id.as_deref() == Some(turn_id) {
                last.content.push_str(delta);
                return;
            }
        }
        conv.messages.push(ChatMessage {
            id: format!("msg-a-{}", conv.messages.len() + 1),
            role: MessageRole::Assistant,
            content: delta.to_string(),
            bot_tag: conv.active_bot_tag.clone(),
            turn_id: Some(turn_id.to_string()),
        });
    }

    pub fn set_turn_state(&mut self, conversation_id: &str, state: AgentTurnState) {
        let conv = self.get_or_create(conversation_id);
        conv.turn_state = Some(state);
        if matches!(
            state,
            AgentTurnState::Completed | AgentTurnState::Cancelled | AgentTurnState::Failed
        ) {
            conv.pending_permissions.clear();
        }
    }

    pub fn resolve_permission(&mut self, conversation_id: &str, request_id: &str) -> Option<PendingPermission> {
        let conv = self.conversations.get_mut(conversation_id)?;
        let idx = conv
            .pending_permissions
            .iter()
            .position(|p| p.request_id == request_id)?;
        let removed = conv.pending_permissions.remove(idx);
        if conv.pending_permissions.is_empty() && conv.turn_state == Some(AgentTurnState::WaitingPermission) {
            conv.turn_state = Some(AgentTurnState::Running);
        }
        Some(removed)
    }

    pub fn sync_snapshot(&self, snapshots: &mut LiveSnapshotStore) {
        snapshots.publish(topics::AGENTS, json!(self.list()));
    }
}

pub struct AgentModule {
    manager: Arc<Mutex<AgentManager>>,
    projects: Arc<Mutex<ProjectStore>>,
    bots: Arc<Mutex<BotStore>>,
    snapshots: Arc<Mutex<LiveSnapshotStore>>,
    bridge: Option<Arc<dyn Bridge>>,
    on_changed: Arc<dyn Fn() + Send + Sync>,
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
        Self {
            manager,
            projects,
            bots,
            snapshots,
            bridge,
            on_changed,
        }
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
                                guard
                                    .get(id)
                                    .unwrap_or_else(|| Conversation::new(id))
                            ))
                        } else {
                            Ok(json!(guard.list()))
                        }
                    })
                }),
            );
        }

        // 2. v1.agent.send（装配 Project + @bot 上下文并经由 Bridge 发送）
        {
            let manager = Arc::clone(&self.manager);
            let projects = Arc::clone(&self.projects);
            let bots = Arc::clone(&self.bots);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_SEND,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let projects = Arc::clone(&projects);
                    let bots = Arc::clone(&bots);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .unwrap_or("default")
                            .to_string();
                        let text = payload["text"]
                            .as_str()
                            .context("缺少 payload.text")?
                            .to_string();
                        let project_id = payload["projectId"].as_str().map(str::to_string);
                        let bot_tag = payload["botTag"].as_str().map(str::to_string);

                        let project = project_id
                            .as_deref()
                            .and_then(|id| projects.lock().unwrap().get(id));
                        let bot = bot_tag
                            .as_deref()
                            .and_then(|tag| bots.lock().unwrap().resolve_tag(tag));

                        let (turn_id, conv) = {
                            let mut guard = manager.lock().unwrap();
                            let out = guard.record_user_turn(
                                &conversation_id,
                                project_id.clone(),
                                bot_tag.clone(),
                                text.clone(),
                            );
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            out
                        };
                        on_changed();

                        if let Some(br) = bridge {
                            let rpc_params = json!({
                                "conversation_id": conversation_id,
                                "turn_id": turn_id,
                                "text": text,
                                "project": project,
                                "bot": bot,
                            });
                            if let Err(err) = br.rpc("agent.turn_start", rpc_params).await {
                                log::warn!("Bridge({}) agent.turn_start 失败: {err}", br.name());
                            }
                        }

                        Ok(json!({
                            "turnId": turn_id,
                            "conversation": conv,
                        }))
                    })
                }),
            );
        }

        // 3. v1.agent.approve
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_APPROVE,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .unwrap_or("default")
                            .to_string();
                        let request_id = payload["requestId"]
                            .as_str()
                            .context("缺少 payload.requestId")?
                            .to_string();
                        let allow = payload["allow"].as_bool().unwrap_or(false);
                        let option_id = payload["optionId"].as_str().map(str::to_string);
                        let remember = payload["remember"].as_bool();

                        let resolved = {
                            let mut guard = manager.lock().unwrap();
                            let res = guard.resolve_permission(&conversation_id, &request_id);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            res
                        };
                        on_changed();

                        if let (Some(br), Some(perm)) = (bridge, resolved.as_ref()) {
                            br.send_turn_decision(
                                perm.channel,
                                TurnControlDecision::PermissionResponse {
                                    request_id: request_id.clone(),
                                    allow,
                                    option_id,
                                    remember,
                                },
                            )
                            .await?;
                        }
                        Ok(json!({ "ok": true, "resolved": resolved.is_some() }))
                    })
                }),
            );
        }

        // 4. v1.agent.cancel
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let bridge = self.bridge.clone();
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_CANCEL,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let bridge = bridge.clone();
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .context("缺少 payload.conversationId")?;
                        let reason = payload["reason"].as_str().map(str::to_string);
                        let channel = {
                            let mut guard = manager.lock().unwrap();
                            let ch = guard
                                .get(conversation_id)
                                .and_then(|c| c.active_channel);
                            guard.set_turn_state(conversation_id, AgentTurnState::Cancelled);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            ch
                        };
                        on_changed();

                        if let (Some(br), Some(ch)) = (bridge, channel) {
                            if ch == 0 {
                                bail!("无效流通道 0");
                            }
                            br.send_turn_decision(ch, TurnControlDecision::Cancel { reason })
                                .await?;
                        }
                        Ok(json!({ "ok": true }))
                    })
                }),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_assistant_deltas_per_turn() {
        let mut mgr = AgentManager::new();
        let (turn_id, _) = mgr.record_user_turn("c1", None, Some("coder".into()), "hi".into());
        mgr.append_assistant_delta("c1", &turn_id, "Hello ");
        mgr.append_assistant_delta("c1", &turn_id, "world!");

        let conv = mgr.get("c1").unwrap();
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[1].content, "Hello world!");
    }
}
