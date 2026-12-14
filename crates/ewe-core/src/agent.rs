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
pub struct ToolStep {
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
    /// 状态："done" | "running" | "failed" | "blocked"
    #[serde(default = "default_step_status")]
    pub status: String,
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
        .map(|m| ((m.content.chars().count() as u64) / 3).max(1))
        .sum()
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
    #[serde(default)]
    pub steps: Vec<ToolStep>,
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
    #[serde(default = "default_permission_mode")]
    pub permission_mode: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub context_tokens: u64,
    #[serde(default)]
    pub diff_added: u64,
    #[serde(default)]
    pub diff_removed: u64,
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
            permission_mode: default_permission_mode(),
            branch: Some("main".to_string()),
            context_tokens: 0,
            diff_added: 0,
            diff_removed: 0,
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
            steps: Vec::new(),
        });
        conv.context_tokens = estimate_tokens(&conv.messages);
        (turn_id, conv.clone())
    }

    pub fn append_assistant_delta(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        delta: &str,
    ) {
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
                conv.context_tokens = estimate_tokens(&conv.messages);
                return;
            }
        }
        conv.messages.push(ChatMessage {
            id: format!("msg-a-{}", conv.messages.len() + 1),
            role: MessageRole::Assistant,
            content: delta.to_string(),
            bot_tag: conv.active_bot_tag.clone(),
            turn_id: Some(turn_id.to_string()),
            steps,
        });
        conv.context_tokens = estimate_tokens(&conv.messages);
    }

    /// 向指定 Turn 的助手消息追加一条结构化工具/动作执行步骤（供 Bridge 流式事件或本地执行调用）。
    pub fn append_tool_step(&mut self, conversation_id: &str, turn_id: &str, step: ToolStep) {
        let conv = self.get_or_create(conversation_id);
        conv.updated_at = next_update_seq();
        if let Some(last) = conv.messages.last_mut() {
            if last.role == MessageRole::Assistant && last.turn_id.as_deref() == Some(turn_id) {
                last.steps.push(step);
                return;
            }
        }
        conv.messages.push(ChatMessage {
            id: format!("msg-a-{}", conv.messages.len() + 1),
            role: MessageRole::Assistant,
            content: String::new(),
            bot_tag: conv.active_bot_tag.clone(),
            turn_id: Some(turn_id.to_string()),
            steps: vec![step],
        });
    }

    pub fn update_metadata(
        &mut self,
        conversation_id: &str,
        title: Option<String>,
        permission_mode: Option<String>,
        project_id: Option<Option<String>>,
        model: Option<Option<String>>,
        branch: Option<String>,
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
        if let Some(m) = model {
            conv.model = m;
        }
        if let Some(br) = branch {
            let trimmed = br.trim();
            if !trimmed.is_empty() {
                conv.branch = Some(trimmed.to_string());
            }
        }
        conv.updated_at = next_update_seq();
        conv.clone()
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

    /// 在无外部 Bridge 的本地预览模式下，注入一个完整示例会话与配套 Project / Bot，
    /// 用于直观展示对话排版、Markdown 代码块、双层嵌套工具轨迹、Inspector 面板与全局搜索。
    pub fn seed_showcase_session(
        &mut self,
        projects: &mut ProjectStore,
        bots: &mut BotStore,
    ) {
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
                system_prompt: "Focus on concise root-cause analysis and minimal diffs.".to_string(),
                model: Some("claude-sonnet".to_string()),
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
                kind: "command".into(),
                label: "Listed recent merge commits with their parents".into(),
                target: None,
                meta: None,
                command: Some("git log --merges -n 15 --format='%h | parents: %p | %an | %ci | %s'".into()),
                output: Some(git_log_output.into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "command".into(),
                label: "Showed files in last merge that differ from both parents".into(),
                target: None,
                meta: None,
                command: Some("git show --cc --stat 9cd46f5cf".into()),
                output: Some("commit 9cd46f5cf\nMerge: cf516c29c 5479bbce3\n\n .gitignore | 5 +++++\n 1 file changed, 5 insertions(+)".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "command".into(),
                label: "Showed recent reflog entries to find conflicted merges".into(),
                target: None,
                meta: None,
                command: Some("git reflog -n 12 --date=iso".into()),
                output: Some("9cd46f5cf HEAD@{2026-11-27 09:07:49 +0800}: merge feat_fskb-3220_20261217: Merge made by the 'ort' strategy.".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "command".into(),
                label: "Computed merge-base between cf516c29c and 5479bbce3".into(),
                target: None,
                meta: None,
                command: Some("git merge-base cf516c29c 5479bbce3".into()),
                output: Some("873f7af7c".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "command".into(),
                label: "Replayed merge offline with git merge-tree".into(),
                target: None,
                meta: None,
                command: Some("git merge-tree --write-tree cf516c29c 5479bbce3".into()),
                output: Some("CONFLICT (content): Merge conflict in .gitignore\nAuto-merging CONTEXT.md\nAuto-merging TaskTypeEnum.java".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "command".into(),
                label: "Inspected tail of .gitignore at merge-base 873f7af7c".into(),
                target: None,
                meta: None,
                command: Some("git show 873f7af7c:.gitignore | tail -n 5".into()),
                output: Some(".idea/\n*.iml\ntarget/\n.claude/".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "command".into(),
                label: "Diffed .gitignore on test side (873f7af7c..cf516c29c)".into(),
                target: None,
                meta: None,
                command: Some("git diff 873f7af7c..cf516c29c -- .gitignore".into()),
                output: Some("+ # Local parity verification artifacts are not repository deliverables.\n+ /.scratch/fskb-3192-implementation/parity/\n+ /.scratch/**/*.sql\n+ /.scratch/**/*.tsv".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "command".into(),
                label: "Diffed .gitignore on feature side (873f7af7c..5479bbce3)".into(),
                target: None,
                meta: None,
                command: Some("git diff 873f7af7c..5479bbce3 -- .gitignore".into()),
                output: Some("+\n+ # Local Git worktrees\n+ /.worktrees/".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "command".into(),
                label: "Located introducing commit 6b7e3889d on test branch".into(),
                target: None,
                meta: None,
                command: Some("git log -n 1 --oneline 6b7e3889d".into()),
                output: Some("6b7e3889d chore: ignore local parity scratch files".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "command".into(),
                label: "Located introducing commit bd43d0953 on feature branch".into(),
                target: None,
                meta: None,
                command: Some("git log -n 1 --oneline bd43d0953".into()),
                output: Some("bd43d0953 认领 SQL 回归和导出并忽略本地工作树".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "command".into(),
                label: "Verified final resolved .gitignore in 9cd46f5cf".into(),
                target: None,
                meta: None,
                command: Some("git show 9cd46f5cf:.gitignore | tail -n 10".into()),
                output: Some(".claude/\n# Local parity verification artifacts are not repository deliverables.\n/.scratch/fskb-3192-implementation/parity/\n/.scratch/**/*.sql\n/.scratch/**/*.tsv\n\n# Local Git worktrees\n/.worktrees/".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "command".into(),
                label: "Confirmed CONTEXT.md and TaskTypeEnum.java auto-merged cleanly".into(),
                target: None,
                meta: None,
                command: Some("git diff 9cd46f5cf^1..9cd46f5cf --stat CONTEXT.md TaskTypeEnum.java".into()),
                output: Some(" CONTEXT.md        | 14 ++++++++++++++\n TaskTypeEnum.java |  6 ++++++".into()),
                detail: String::new(),
                status: "done".into(),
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
                kind: "subagent".into(),
                label: "Running subagent".into(),
                target: Some("核实 Cube 迁移可行性".into()),
                meta: None,
                command: None,
                output: None,
                detail: String::new(),
                status: "blocked".into(),
            },
            ToolStep {
                kind: "fetch".into(),
                label: "Fetching".into(),
                target: Some("https://code.claude.com/docs/llms.txt".into()),
                meta: None,
                command: None,
                output: Some("Error: Failed to fetch URL (HTTP 404 Not Found)".into()),
                detail: String::new(),
                status: "failed".into(),
            },
            ToolStep {
                kind: "search_files".into(),
                label: "Searched files".into(),
                target: Some("docs/agents/**/*.md".into()),
                meta: Some("2 files".into()),
                command: None,
                output: Some("docs/agents/migration.md\ndocs/agents/parity-checklist.md".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "search_files".into(),
                label: "Searched files".into(),
                target: Some("bulletin-board-domain/src/main/java/**/*Analyze*".into()),
                meta: Some("No files".into()),
                command: None,
                output: Some("No matching files found.".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "search_files".into(),
                label: "Searched files".into(),
                target: Some("settings*.json".into()),
                meta: Some("1 file".into()),
                command: None,
                output: Some(".claude/settings.json".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "read".into(),
                label: "Read".into(),
                target: Some("FactTableDef.java".into()),
                meta: Some("(1–145)".into()),
                command: None,
                output: Some("public final class FactTableDef {\n    private final String tableName;\n    private final List<MetricColumn> metrics;\n}".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "read".into(),
                label: "Read".into(),
                target: Some("FactTable.java".into()),
                meta: Some("(1–149)".into()),
                command: None,
                output: Some("public interface FactTable {\n    FactTableDef definition();\n}".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "read".into(),
                label: "Read".into(),
                target: Some("ActualReceiptsRecoveryEm.java".into()),
                meta: Some("(1–144)".into()),
                command: None,
                output: Some("// Actual receipts recovery entity model (lines 1-144)".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "skill".into(),
                label: "Ran skill".into(),
                target: Some("/claude-api".into()),
                meta: None,
                command: None,
                output: Some("Loaded API migration reference skill.".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "skill".into(),
                label: "Ran skill".into(),
                target: Some("/update-config".into()),
                meta: None,
                command: None,
                output: Some("Verified local configuration schema.".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "search_web".into(),
                label: "Searched web".into(),
                target: Some("Claude Code Code Mode codemode enable configuration".into()),
                meta: Some("No results".into()),
                command: None,
                output: Some("0 results returned.".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "search_text".into(),
                label: "Searched".into(),
                target: Some("code.?mode|CLAUDE_CODE.*(CODE|MODE)|\"env\"|enable.*code".into()),
                meta: Some("3 matches in 1 file".into()),
                command: None,
                output: Some(".claude/settings.json:4:  \"env\": {\n.claude/settings.json:5:    \"CLAUDE_CODE_ENABLE_CODE_MODE\": \"1\"\n.claude/settings.json:6:  }".into()),
                detail: String::new(),
                status: "done".into(),
            },
            ToolStep {
                kind: "command".into(),
                label: "Checked Claude Code version and available startup options".into(),
                target: None,
                meta: None,
                command: Some("claude --version && claude --help | head -n 6".into()),
                output: Some("2.1.0 (Claude Code)\nUsage: claude [options] [command]".into()),
                detail: String::new(),
                status: "done".into(),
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
                content: "上一次合并为什么会存在冲突".into(),
                bot_tag: None,
                turn_id: Some("turn-demo-1".into()),
                steps: vec![],
            },
            ChatMessage {
                id: "msg-a-2".into(),
                role: MessageRole::Assistant,
                content: turn1_reply.into(),
                bot_tag: None,
                turn_id: Some("turn-demo-1".into()),
                steps: turn1_steps,
            },
            ChatMessage {
                id: "msg-u-3".into(),
                role: MessageRole::User,
                content: "再帮我检查一下本地配置和 Cube 迁移可行性".into(),
                bot_tag: None,
                turn_id: Some("turn-demo-2".into()),
                steps: vec![],
            },
            ChatMessage {
                id: "msg-a-4".into(),
                role: MessageRole::Assistant,
                content: turn2_reply.into(),
                bot_tag: None,
                turn_id: Some("turn-demo-2".into()),
                steps: turn2_steps,
            },
        ];

        let tokens = estimate_tokens(&messages);
        let conv = Conversation {
            id: conv_id.clone(),
            title: "上次合并冲突原因".into(),
            updated_at: next_update_seq(),
            project_id: Some(proj_id),
            active_bot_tag: None,
            model: None,
            permission_mode: "manual".into(),
            branch: Some("test".into()),
            context_tokens: tokens,
            diff_added: 11_543,
            diff_removed: 408,
            turn_state: Some(AgentTurnState::Completed),
            active_turn_id: Some("turn-demo-2".into()),
            active_channel: None,
            messages,
            pending_permissions: vec![],
        };

        self.conversations.insert(conv_id.clone(), conv);
        self.active_conversation_id = conv_id;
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

        // 3.5 v1.agent.update（重命名会话、切换 Manual/Auto 权限模式、更新绑定项目/分支）
        {
            let manager = Arc::clone(&self.manager);
            let snapshots = Arc::clone(&self.snapshots);
            let on_changed = Arc::clone(&self.on_changed);
            reg.register_method(
                host_methods::AGENT_UPDATE,
                Arc::new(move |payload| {
                    let manager = Arc::clone(&manager);
                    let snapshots = Arc::clone(&snapshots);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let conversation_id = payload["conversationId"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                manager.lock().unwrap().active_conversation_id().to_string()
                            });
                        let title = payload.get("title").and_then(|v| v.as_str()).map(str::to_string);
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
                        let model = payload.get("model").map(|v| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        });
                        let branch = payload
                            .get("branch")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);

                        let (conv, state) = {
                            let mut guard = manager.lock().unwrap();
                            let conv = guard.update_metadata(
                                &conversation_id,
                                title,
                                permission_mode,
                                project_id,
                                model,
                                branch,
                            );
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
                                "{ctx_line}已收到你的消息：\n\n> {text}\n\n**当前为本地独立模式**（未连接外部 Agent Bridge）。可通过以下命令接入 Sheepcote 运行时：\n\n```bash\newe web --hub-url ws://127.0.0.1:9000 --addr 127.0.0.1:8080\n```"
                            );
                            let steps = vec![
                                ToolStep {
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
                                        "mode: standalone (no --hub-url configured)\nproject: {}\nbot: {}\nmodel: {}",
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
                                },
                                ToolStep {
                                    kind: "read".to_string(),
                                    label: "Read".to_string(),
                                    target: Some("settings.json".to_string()),
                                    meta: Some("(1–20)".to_string()),
                                    command: None,
                                    output: None,
                                    detail: "Loaded local shell theme and agent settings"
                                        .to_string(),
                                    status: "done".to_string(),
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

        let after_send = reg.call(host_methods::AGENT_ACTIVE_GET, json!({})).await.unwrap();
        assert_eq!(after_send["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(after_send["sessions"][0]["title"], "Merge conflict analysis");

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
}
