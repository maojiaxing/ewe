//! 统一命名命令、HostChannel 能力协议与去中心化 `HostRegistry` 分发总线。
//!
//! 所有业务域（Project / Bot / Agent / Terminal）、UI 壳层（`ewe-shell`）以及外部桥接
//! （`ewe-bridges`）均通过实现 `HostModule` 向同一个 `HostRegistry` 注册方法，
//! Desktop 与 Web 端只需透传调用，不再各自重复编写路由分发逻辑。

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub mod host_methods {
    // UI 壳层能力（由 ewe-shell::ShellModule 注册）
    pub const STATE_GET: &str = "v1.state.get";
    pub const THEME_GET: &str = "v1.theme.get";
    pub const OPTIONS_GET: &str = "v1.layout.options.get";
    pub const SETTINGS_GET: &str = "v1.settings.get";
    pub const SETTINGS_SET: &str = "v1.settings.set";
    pub const KEYS_GET: &str = "v1.keys.get";
    pub const COMMAND_RUN: &str = "v1.command.run";

    // 副本级运行时能力（按 CopyId / CopyStorage 隔离）
    pub const COMMAND_NEXT: &str = "v1.command.next";
    pub const SNAPSHOT_READ: &str = "v1.snapshot.read";
    pub const STORAGE_GET: &str = "v1.storage.get";
    pub const STORAGE_SET: &str = "v1.storage.set";
    pub const STORAGE_REMOVE: &str = "v1.storage.remove";

    // 核心业务领域能力（Projects / Bots / Agent / Terminal）
    pub const PROJECTS_LIST: &str = "v1.projects.list";
    pub const PROJECTS_GET: &str = "v1.projects.get";
    pub const PROJECTS_UPSERT: &str = "v1.projects.upsert";
    pub const PROJECTS_DELETE: &str = "v1.projects.delete";

    pub const BOTS_LIST: &str = "v1.bots.list";
    pub const BOTS_GET: &str = "v1.bots.get";
    pub const BOTS_RESOLVE_TAG: &str = "v1.bots.resolve_tag";
    pub const BOTS_UPSERT: &str = "v1.bots.upsert";
    pub const BOTS_DELETE: &str = "v1.bots.delete";

    pub const AGENT_SEND: &str = "v1.agent.send";
    pub const AGENT_STEER: &str = "v1.agent.steer";
    pub const AGENT_CANCEL: &str = "v1.agent.cancel";
    pub const AGENT_APPROVE: &str = "v1.agent.approve";
    pub const AGENT_ATTACHMENT_THUMBNAIL: &str = "v1.agent.attachment.thumbnail";
    pub const AGENT_HISTORY: &str = "v1.agent.history";
    pub const AGENT_ACTIVE_GET: &str = "v1.agent.active.get";
    pub const AGENT_ACTIVE_SET: &str = "v1.agent.active.set";
    pub const AGENT_UPDATE: &str = "v1.agent.update";
    pub const AGENT_DELETE: &str = "v1.agent.delete";
    pub const AGENT_HANDOFF: &str = "v1.agent.handoff";
    pub const AGENT_HANDOFF_ROTATE: &str = "v1.agent.handoff.rotate";
    pub const AGENT_HANDOFF_READ: &str = "v1.agent.handoff.read";
    pub const AGENT_HANDOFF_RESUME: &str = "v1.agent.handoff.resume";
    pub const AGENT_PROFILES_LIST: &str = "v1.agent.profiles.list";
    pub const AGENT_SUBAGENT_GET: &str = "v1.agent.subagent.get";
    pub const AGENT_SUBAGENT_CANCEL: &str = "v1.agent.subagent.cancel";
    pub const AGENT_SUBAGENT_APPROVE: &str = "v1.agent.subagent.approve";
    pub const AGENT_SUBAGENT_PROMOTE: &str = "v1.agent.subagent.promote";
    pub const ACTIVITY_LIST: &str = "v1.activity.list";

    // Workspace 壳层扩展能力（由 ewe-shell::ShellModule 注册）
    pub const WORKSPACE_MODE_GET: &str = "v1.workspace.mode.get";
    pub const WORKSPACE_MODE_SET: &str = "v1.workspace.mode.set";
    pub const WORKSPACE_DETAILS_SET: &str = "v1.workspace.details.set";
    pub const WORKSPACE_DETAILS_TOGGLE: &str = "v1.workspace.details.toggle";
    pub const WORKSPACE_PANELS_LIST: &str = "v1.workspace.panels.list";
    pub const WORKSPACE_PANEL_OPEN: &str = "v1.workspace.panel.open";
    pub const WORKSPACE_PANEL_EXPAND: &str = "v1.workspace.panel.expand";
    pub const WORKSPACE_PANEL_CLOSE: &str = "v1.workspace.panel.close";
    pub const WORKSPACE_HISTORY_GO: &str = "v1.workspace.history.go";

    // pixelEwe 桌面悬浮伴随体持久化与脱敏 UI 现场快照
    pub const COMPANION_STATE_GET: &str = "v1.companion.state.get";
    pub const COMPANION_STATE_SET: &str = "v1.companion.state.set";
    pub const COMPANION_UI_CONTEXT_GET: &str = "v1.companion.ui_context.get";

    pub const TERMINAL_LIST: &str = "v1.terminal.list";
    pub const TERMINAL_RUN: &str = "v1.terminal.run";
    pub const TERMINAL_KILL: &str = "v1.terminal.kill";
    pub const TERMINAL_ATTACH: &str = "v1.terminal.attach";
    pub const TERMINAL_INPUT: &str = "v1.terminal.input";
    pub const TERMINAL_RESIZE: &str = "v1.terminal.resize";
    pub const TERMINAL_DETACH: &str = "v1.terminal.detach";

    // Code 模式 Git Diff、单文件撤回、外置目录 Worktree 与 AGENTS.md 读写
    pub const GIT_STATUS: &str = "v1.git.status";
    pub const GIT_DIFF: &str = "v1.git.diff";
    pub const GIT_REVERT_FILE: &str = "v1.git.revert_file";
    pub const GIT_WORKTREE_CREATE: &str = "v1.git.worktree.create";
    pub const GIT_WORKTREE_REMOVE: &str = "v1.git.worktree.remove";
    pub const FS_AGENTS_MD_GET: &str = "v1.fs.agents_md.get";
    pub const FS_AGENTS_MD_SET: &str = "v1.fs.agents_md.set";

    // Chat 模式独立 Artifact 存储与 Library 聚合查询
    pub const ARTIFACTS_LIST: &str = "v1.artifacts.list";
    pub const ARTIFACTS_GET: &str = "v1.artifacts.get";
    pub const ARTIFACTS_UPSERT: &str = "v1.artifacts.upsert";
    pub const ARTIFACTS_DELETE: &str = "v1.artifacts.delete";

    pub const CONNECTION_GET: &str = "v1.connection.get";
    pub const CONNECTION_WORKER_UPDATE: &str = "v1.connection.worker.update";
    pub const CONNECTION_WORKER_STOP: &str = "v1.connection.worker.stop";
    pub const MACHINES_LIST: &str = "v1.machines.list";
    pub const FS_LIST_DIRS: &str = "v1.fs.list_dirs";

    // P3：任务检查点与中断后只读事实核对（恢复执行仅限可信宿主入口）
    pub const TASK_CHECKPOINT_UPSERT: &str = "v1.task.checkpoint.upsert";
    pub const TASK_CHECKPOINT_LIST: &str = "v1.task.checkpoint.list";
    pub const TASK_CHECKPOINT_AUDIT: &str = "v1.task.checkpoint.audit";
    pub const TASK_CHECKPOINT_DISMISS: &str = "v1.task.checkpoint.dismiss";

    // T7：项目级结构化 Memory 与 Dreaming 候选整理
    pub const MEMORY_INDEX: &str = "v1.memory.index";
    pub const MEMORY_GET: &str = "v1.memory.get";
    pub const MEMORY_MUTATE: &str = "v1.memory.mutate";
    pub const MEMORY_CANDIDATE_SAVE: &str = "v1.memory.candidate.save";
    pub const MEMORY_CANDIDATE_GET: &str = "v1.memory.candidate.get";
    pub const MEMORY_CANDIDATE_APPLY: &str = "v1.memory.candidate.apply";
    pub const MEMORY_CANDIDATE_DISCARD: &str = "v1.memory.candidate.discard";

    // Model Families（模型家族别名映射）
    pub const MODEL_FAMILIES_LIST: &str = "v1.model_families.list";
    pub const MODEL_FAMILIES_UPSERT: &str = "v1.model_families.upsert";
    pub const MODEL_FAMILIES_RESET: &str = "v1.model_families.reset";
    pub const MODEL_FAMILIES_DELETE: &str = "v1.model_families.delete";

    // Slash Commands & Skills 聚合查询
    pub const COMMANDS_LIST: &str = "v1.commands.list";

    // Skills 领域管理（发现、启停、安全导入/删除、Sheepcote Hub 同步）
    pub const SKILLS_LIST: &str = "v1.skills.list";
    pub const SKILLS_INSPECT: &str = "v1.skills.inspect";
    pub const SKILLS_SET_ENABLED: &str = "v1.skills.set_enabled";
    pub const SKILLS_SET_SCOPES: &str = "v1.skills.set_scopes";
    pub const SKILLS_SET_SETTINGS: &str = "v1.skills.set_settings";
    pub const SKILLS_IMPORT: &str = "v1.skills.import";
    pub const SKILLS_DELETE: &str = "v1.skills.delete";
    pub const SKILLS_HUB_SYNC: &str = "v1.skills.hub_sync";
    pub const SKILLS_HUB_PUBLISH: &str = "v1.skills.hub_publish";
    pub const SKILLS_HUB_REMOVE: &str = "v1.skills.hub_remove";

    // 外部桥接通用原语（由具体 Bridge 实现按需注册；保留 v1.hub.* 兼容别名）
    pub const CLOUD_RPC: &str = "v1.cloud.rpc";
    pub const CLOUD_STREAM_SEND: &str = "v1.cloud.stream.send";
    pub const CLOUD_EVENTS_POLL: &str = "v1.cloud.events.poll";
    pub const HUB_RPC: &str = "v1.hub.rpc";
    pub const HUB_STREAM_SEND: &str = "v1.hub.stream.send";
    pub const HUB_EVENTS_POLL: &str = "v1.hub.events.poll";
}

pub mod host_events {
    pub const STATE_CHANGED: &str = "v1.state.changed";
    pub const THEME_CHANGED: &str = "v1.theme.changed";
    pub const SETTINGS_CHANGED: &str = "v1.settings.changed";
    pub const LAYOUT_CHANGED: &str = "v1.layout.changed";
    pub const KEYS_CHANGED: &str = "v1.keys.changed";
    pub const AGENT_CHANGED: &str = "v1.agent.changed";
    pub const AGENT_SUBAGENT_CHANGED: &str = "v1.agent.subagent.changed";
    pub const AGENT_PROFILES_CHANGED: &str = "v1.agent.profiles.changed";
    pub const WORKSPACE_MODE_CHANGED: &str = "v1.workspace.mode.changed";
    pub const WORKSPACE_PANELS_CHANGED: &str = "v1.workspace.panels.changed";
    pub const WINDOW_CHROME_CHANGED: &str = "v1.window.chrome.changed";
    pub const TERMINALS_CHANGED: &str = "v1.terminals.changed";
    pub const CONNECTION_CHANGED: &str = "v1.connection.changed";
    pub const PROJECTS_CHANGED: &str = "v1.projects.changed";
    pub const BOTS_CHANGED: &str = "v1.bots.changed";
    pub const TASKS_CHANGED: &str = "v1.tasks.changed";
    pub const MEMORY_CHANGED: &str = "v1.memory.changed";
    pub const MODEL_FAMILIES_CHANGED: &str = "v1.model_families.changed";
    pub const COMMANDS_CHANGED: &str = "v1.commands.changed";
    pub const SKILLS_CHANGED: &str = "v1.skills.changed";
    pub const ACTIVITY_CHANGED: &str = "v1.activity.changed";
    /// 仅在副本读过的主题发生变更时精准推送脏主题列表
    pub const TOPICS_CHANGED: &str = "v1.topics.changed";
    /// Mod 源码热重载完成通知（Web / Desktop 壳层据此局部重载对应槽位）
    pub const MOD_RELOADED: &str = "v1.mod.reloaded";
    /// Web WASM 运行时后台自动构建完成通知（Web 壳层据此自动重试挂载）
    pub const WEB_RUNTIME_READY: &str = "v1.web_runtime.ready";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandInvocation {
    pub name: String,
    #[serde(default)]
    pub args: Value,
}

pub fn is_host_method_allowed(method: &str, patterns: &[String]) -> bool {
    if method.is_empty() || method.len() > 128 || method.contains("..") {
        return false;
    }
    patterns.iter().any(|p| {
        if p == "*" {
            true
        } else if let Some(prefix) = p.strip_suffix('*') {
            method.starts_with(prefix)
        } else {
            p == method
        }
    })
}

/// 从 `BundledMod.declared_caps` 提取 Mod 声明的 `host` RPC 白名单（Desktop & Web 共用）。
pub fn approved_host_methods(declared_caps: &Value) -> Vec<String> {
    let mut methods: Vec<String> = declared_caps
        .get("host")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if methods.is_empty() {
        methods.push(host_methods::STATE_GET.to_string());
        methods.push(host_methods::THEME_GET.to_string());
    }
    methods
}

pub type RpcHandler =
    Arc<dyn Fn(Value) -> Pin<Box<dyn Future<Output = Result<Value>> + Send>> + Send + Sync>;

#[derive(Default)]
pub struct HostRegistry {
    handlers: HashMap<String, RpcHandler>,
    modules: Vec<&'static str>,
}

impl HostRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_module(&mut self, module: &dyn HostModule) {
        self.modules.push(module.name());
        module.register(self);
    }

    pub fn register_method(&mut self, name: impl Into<String>, handler: RpcHandler) {
        self.handlers.insert(name.into(), handler);
    }

    pub fn get(&self, name: &str) -> Option<&RpcHandler> {
        self.handlers.get(name)
    }

    pub async fn call(&self, method: &str, payload: Value) -> Result<Value> {
        let Some(handler) = self.handlers.get(method) else {
            bail!("unsupported host method: {method}");
        };
        handler(payload).await
    }

    pub fn method_names(&self) -> Vec<String> {
        let mut names: Vec<_> = self.handlers.keys().cloned().collect();
        names.sort();
        names
    }

    pub fn module_names(&self) -> &[&'static str] {
        &self.modules
    }
}

/// 生产模式下对 `v1.agent.active.get` / `v1.agent.changed` 做最小化脱敏投影。
/// 仅包含会话数量所需的骨架字段，不暴露消息正文、项目、路径、终端或待审批内容。
pub fn project_agent_session_count(raw: &Value) -> Value {
    let count = raw
        .get("sessions")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let sessions: Vec<Value> = (0..count)
        .map(|i| {
            json!({
                "id": format!("session-{}", i + 1),
                "messages": [],
                "pending_permissions": [],
            })
        })
        .collect();
    json!({
        "activeConversationId": "",
        "conversation": null,
        "sessions": sessions,
    })
}

/// 判定 Mod 是否仅获准读取脱敏会话计数投影（声明 `v1.agent.active.get` 但未声明任何会话正文/写权限）。
pub fn uses_redacted_agent_projection(allowed_methods: &[String]) -> bool {
    let reads_active = is_host_method_allowed(host_methods::AGENT_ACTIVE_GET, allowed_methods);
    if !reads_active {
        return false;
    }
    let privileged = [
        host_methods::AGENT_HISTORY,
        host_methods::AGENT_SEND,
        host_methods::AGENT_STEER,
        host_methods::AGENT_CANCEL,
        host_methods::AGENT_APPROVE,
        host_methods::AGENT_ACTIVE_SET,
        host_methods::AGENT_UPDATE,
        host_methods::AGENT_DELETE,
        host_methods::AGENT_HANDOFF,
        host_methods::AGENT_HANDOFF_ROTATE,
        host_methods::AGENT_HANDOFF_READ,
        host_methods::AGENT_HANDOFF_RESUME,
        host_methods::AGENT_SUBAGENT_GET,
        host_methods::AGENT_SUBAGENT_CANCEL,
        host_methods::AGENT_SUBAGENT_APPROVE,
        host_methods::AGENT_SUBAGENT_PROMOTE,
    ];
    !privileged
        .iter()
        .any(|m| is_host_method_allowed(m, allowed_methods))
}

/// 校验 Mod 是否有权通过 `v1.snapshot.read` 读取指定主题，并在需要时做脱敏投影。
pub fn authorize_snapshot_topic(
    topic: &str,
    allowed_methods: &[String],
    value: Value,
) -> Result<Value> {
    use crate::snapshot::topics;
    let required = match topic {
        topics::THEME | topics::KEYS => None,
        topics::LAYOUT | topics::FOCUSED | topics::FRAME => Some(host_methods::STATE_GET),
        topics::LAYOUT_OPTIONS => Some(host_methods::OPTIONS_GET),
        topics::SETTINGS => Some(host_methods::SETTINGS_GET),
        topics::PROJECTS => Some(host_methods::PROJECTS_LIST),
        topics::BOTS => Some(host_methods::BOTS_LIST),
        topics::TERMINALS => Some(host_methods::TERMINAL_LIST),
        topics::AGENTS => Some(host_methods::AGENT_ACTIVE_GET),
        topics::AGENT_PROFILES => Some(host_methods::AGENT_PROFILES_LIST),
        topics::CONNECTION => Some(host_methods::CONNECTION_GET),
        topics::TASKS => Some(host_methods::TASK_CHECKPOINT_LIST),
        topics::MEMORY => Some(host_methods::MEMORY_INDEX),
        topics::MODEL_FAMILIES => Some(host_methods::MODEL_FAMILIES_LIST),
        topics::COMMANDS => Some(host_methods::COMMANDS_LIST),
        topics::SKILLS => Some(host_methods::SKILLS_LIST),
        _ => Some(host_methods::STATE_GET),
    };
    if let Some(method) = required
        && !is_host_method_allowed(method, allowed_methods)
    {
        bail!("ERR_ACCESS_DENIED: snapshot topic `{topic}` requires `{method}`");
    }
    if topic == topics::AGENTS && uses_redacted_agent_projection(allowed_methods) {
        return Ok(project_agent_session_count(&value));
    }
    Ok(value)
}

/// 跨平台（Desktop / Web / WASM）通用的显式模块注册接口
pub trait HostModule {
    fn name(&self) -> &'static str;
    fn register(&self, reg: &mut HostRegistry);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_agent_projection_exposes_only_session_count() {
        let count_only = vec![
            host_methods::AGENT_ACTIVE_GET.to_string(),
            host_methods::THEME_GET.to_string(),
        ];
        assert!(uses_redacted_agent_projection(&count_only));

        let full = vec![
            host_methods::AGENT_ACTIVE_GET.to_string(),
            host_methods::AGENT_HISTORY.to_string(),
        ];
        assert!(!uses_redacted_agent_projection(&full));
        assert!(!uses_redacted_agent_projection(&[
            host_methods::THEME_GET.to_string()
        ]));

        let raw = json!({
            "activeConversationId": "conv-secret",
            "conversation": {"id": "conv-secret", "title": "secret title", "messages": [{"content": "SECRET"}]},
            "sessions": [
                {"id": "c1", "title": "s1", "cwd": "/private/repo", "messages": [{"content": "hi"}]},
                {"id": "c2", "title": "s2", "cwd": "/private/repo2", "messages": []}
            ]
        });
        let projected = project_agent_session_count(&raw);
        assert_eq!(projected["sessions"].as_array().unwrap().len(), 2);
        assert!(projected["conversation"].is_null());
        assert_eq!(projected["activeConversationId"], "");
        let serialized = projected.to_string();
        assert!(!serialized.contains("SECRET"));
        assert!(!serialized.contains("/private/repo"));
        assert!(!serialized.contains("conv-secret"));
    }

    #[test]
    fn snapshot_topic_authorization_blocks_unapproved_topics_and_redacts_agents() {
        use crate::snapshot::topics;
        let raw_agents = json!({
            "activeConversationId": "c1",
            "conversation": {"id": "c1", "messages": [{"content": "SECRET"}]},
            "sessions": [{"id": "c1", "messages": [{"content": "SECRET"}]}]
        });

        let snapshot_only = vec![host_methods::SNAPSHOT_READ.to_string()];
        assert!(
            authorize_snapshot_topic(topics::AGENTS, &snapshot_only, raw_agents.clone()).is_err()
        );
        assert!(authorize_snapshot_topic(topics::SETTINGS, &snapshot_only, json!({})).is_err());

        let count_only = vec![
            host_methods::SNAPSHOT_READ.to_string(),
            host_methods::AGENT_ACTIVE_GET.to_string(),
        ];
        let redacted =
            authorize_snapshot_topic(topics::AGENTS, &count_only, raw_agents.clone()).unwrap();
        assert!(!redacted.to_string().contains("SECRET"));
        assert_eq!(redacted["sessions"].as_array().unwrap().len(), 1);

        let full = vec![
            host_methods::SNAPSHOT_READ.to_string(),
            host_methods::AGENT_ACTIVE_GET.to_string(),
            host_methods::AGENT_HISTORY.to_string(),
        ];
        let full_out = authorize_snapshot_topic(topics::AGENTS, &full, raw_agents).unwrap();
        assert!(full_out.to_string().contains("SECRET"));
    }
}
