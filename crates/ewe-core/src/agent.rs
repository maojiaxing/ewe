//! 通用 Agent 对话与 Turn 状态机（Chatbox 后端内核）：
//! - 维护跨布局/跨端一致的 `Conversation`、消息记录、流式增量、`AgentTurnState` 与待审批队列；
//! - 维护当前激活会话（`active_conversation_id`）与按最近活跃排序的会话列表（供 Sidebar Recents 与 Chatbox 联动）；
//! - 发送消息时结合 `Project` 指令与 `@bot` 配置装配上下文；
//! - 向 `HostRegistry` 注册 `v1.agent.{send,cancel,approve,history,active.get,active.set,delete}` 供 Mods 调用。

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
static SESSION_SEQ: AtomicU64 = AtomicU64::new(2);
static UPDATE_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_update_seq() -> u64 {
    UPDATE_SEQ.fetch_add(1, Ordering::Relaxed)
}

fn next_session_id() -> String {
    format!("session-{}", SESSION_SEQ.fetch_add(1, Ordering::Relaxed))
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
    pub title: String,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub active_bot_tag: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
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
            title: String::new(),
            updated_at: 0,
            project_id: None,
            active_bot_tag: None,
            model: None,
            turn_state: None,
            active_turn_id: None,
            active_channel: None,
            messages: Vec::new(),
            pending_permissions: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub struct AgentManager {
    conversations: BTreeMap<String, Conversation>,
    active_conversation_id: String,
}

impl Default for AgentManager {
    fn default() -> Self {
        Self {
            conversations: BTreeMap::new(),
            active_conversation_id: "session-1".to_string(),
        }
    }
}

impl AgentManager {
    pub fn new() -> Self {
        Self::default()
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

    /// 返回按最近更新倒序排列的所有已产生消息的会话（用于侧边栏 Recents 列表）。
    pub fn sessions(&self) -> Vec<Conversation> {
        let mut list: Vec<Conversation> = self
            .conversations
            .values()
            .filter(|c| !c.messages.is_empty())
            .cloned()
            .collect();
        list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| b.id.cmp(&a.id)));
        list
    }

    pub fn list(&self) -> Vec<Conversation> {
        let mut list: Vec<Conversation> = self.conversations.values().cloned().collect();
        list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| b.id.cmp(&a.id)));
        list
    }

    /// 创建并切换到一个新的空白会话（触发 Chatbox 回到欢迎输入界面）。
    pub fn create_new_session(&mut self, project_id: Option<String>) -> Conversation {
        let id = next_session_id();
        self.active_conversation_id = id.clone();
        let mut conv = Conversation::new(&id);
        conv.project_id = project_id;
        conv
    }

    /// 切换当前激活会话；若传入空或 `"new"` 则开启新会话。
    pub fn select_session(
        &mut self,
        conversation_id: Option<&str>,
        project_id: Option<String>,
    ) -> Conversation {
        match conversation_id.map(str::trim).filter(|s| !s.is_empty() && *s != "new") {
            Some(id) => {
                self.active_conversation_id = id.to_string();
                let mut conv = self
                    .conversations
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| Conversation::new(id));
                if conv.project_id.is_none() && project_id.is_some() {
                    conv.project_id = project_id;
                }
                conv
            }
            None => self.create_new_session(project_id),
        }
    }

    /// 删除指定会话；若删除的是当前激活会话，则自动切到一个新的空白会话。
    pub fn delete_session(&mut self, conversation_id: &str) -> bool {
        let removed = self.conversations.remove(conversation_id).is_some();
        if self.active_conversation_id == conversation_id {
            self.active_conversation_id = next_session_id();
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
        conv.updated_at = next_update_seq();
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
        conv.updated_at = next_update_seq();
        conv.turn_state = Some(state);
        if matches!(
            state,
            AgentTurnState::Completed | AgentTurnState::Cancelled | AgentTurnState::Failed
        ) {
            conv.pending_permissions.clear();
        }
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
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_ACTIVE_SET,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"].as_str();
                        let project_id = payload["projectId"].as_str().map(str::to_string);
                        let state = {
                            let mut guard = manager.lock().unwrap();
                            guard.select_session(conversation_id, project_id);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            guard.active_state_json()
                        };
                        on_changed();
                        Ok(state)
                    })
                }),
            );
        }

        // 4. v1.agent.delete
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_DELETE,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .context("缺少 payload.conversationId")?;
                        let (deleted, state) = {
                            let mut guard = manager.lock().unwrap();
                            let deleted = guard.delete_session(conversation_id);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            (deleted, guard.active_state_json())
                        };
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

        // 5. v1.agent.send（装配 Project + @bot 上下文并经由 Bridge 发送；无 Bridge 时提供本地兜底回复）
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
                        let text = payload["text"]
                            .as_str()
                            .context("缺少 payload.text")?
                            .trim()
                            .to_string();
                        if text.is_empty() {
                            bail!("消息内容不能为空");
                        }
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && *s != "new")
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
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

                        let project = project_id
                            .as_deref()
                            .and_then(|id| projects.lock().unwrap().get(id));
                        let bot = bot_tag
                            .as_deref()
                            .and_then(|tag| bots.lock().unwrap().resolve_tag(tag));

                        let (turn_id, mut conv) = {
                            let mut guard = manager.lock().unwrap();
                            let out = guard.record_user_turn_with_model(
                                &conversation_id,
                                project_id.clone(),
                                bot_tag.clone(),
                                model.clone(),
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
                                "model": model,
                                "project": project,
                                "bot": bot,
                            });
                            if let Err(err) = br.rpc("agent.turn_start", rpc_params).await {
                                log::warn!("Bridge({}) agent.turn_start 失败: {err}", br.name());
                                let mut guard = manager.lock().unwrap();
                                guard.append_assistant_delta(
                                    &conversation_id,
                                    &turn_id,
                                    &format!("Failed to reach bridge `{}`: {err}", br.name()),
                                );
                                guard.set_turn_state(&conversation_id, AgentTurnState::Failed);
                                guard.sync_snapshot(&mut snapshots.lock().unwrap());
                                conv = guard.active_conversation();
                                on_changed();
                            }
                        } else {
                            let mut ctx_notes = Vec::new();
                            if let Some(p) = &project {
                                ctx_notes.push(format!("Project: {}", p.name));
                            }
                            if let Some(b) = &bot {
                                ctx_notes.push(format!("Bot: @{}", b.tag));
                            } else if let Some(tag) = &bot_tag {
                                ctx_notes.push(format!("Bot: @{tag}"));
                            }
                            if let Some(m) = &model {
                                ctx_notes.push(format!("Model: {m}"));
                            }
                            let header = if ctx_notes.is_empty() {
                                String::new()
                            } else {
                                format!("[{}]\n\n", ctx_notes.join(" · "))
                            };
                            let reply = format!(
                                "{header}Received your prompt:\n> {text}\n\nNo external agent bridge is connected yet. Launch ewe with `--hub-url ws://...` to connect a Sheepcote or Agent runtime."
                            );
                            let mut guard = manager.lock().unwrap();
                            guard.append_assistant_delta(&conversation_id, &turn_id, &reply);
                            guard.set_turn_state(&conversation_id, AgentTurnState::Completed);
                            guard.sync_snapshot(&mut snapshots.lock().unwrap());
                            conv = guard.active_conversation();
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

        // 7. v1.agent.cancel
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
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let reason = payload["reason"].as_str().map(str::to_string);
                        let channel = {
                            let mut guard = manager.lock().unwrap();
                            let ch = guard
                                .get(&conversation_id)
                                .and_then(|c| c.active_channel);
                            guard.set_turn_state(&conversation_id, AgentTurnState::Cancelled);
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
        assert_eq!(conv.title, "hi");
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

        let init = reg.call(host_methods::AGENT_ACTIVE_GET, json!({})).await.unwrap();
        assert_eq!(init["sessions"].as_array().unwrap().len(), 0);
        let first_id = init["activeConversationId"].as_str().unwrap().to_string();

        let sent = reg
            .call(
                host_methods::AGENT_SEND,
                json!({ "conversationId": first_id, "text": "Hello agent" }),
            )
            .await
            .unwrap();
        assert_eq!(sent["conversation"]["messages"].as_array().unwrap().len(), 2);
        assert_eq!(sent["conversation"]["turn_state"], "completed");

        let after_send = reg.call(host_methods::AGENT_ACTIVE_GET, json!({})).await.unwrap();
        assert_eq!(after_send["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(after_send["sessions"][0]["title"], "Hello agent");

        let created = reg
            .call(host_methods::AGENT_ACTIVE_SET, json!({ "conversationId": null }))
            .await
            .unwrap();
        let second_id = created["activeConversationId"].as_str().unwrap().to_string();
        assert_ne!(second_id, first_id);
        assert_eq!(created["conversation"]["messages"].as_array().unwrap().len(), 0);

        let deleted = reg
            .call(host_methods::AGENT_DELETE, json!({ "conversationId": first_id }))
            .await
            .unwrap();
        assert_eq!(deleted["deleted"], true);
        assert_eq!(deleted["sessions"].as_array().unwrap().len(), 0);
    }
}
