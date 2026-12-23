//! 平台宿主运行时上下文（解耦 `ewe-platform` 与根二进制装配层 `bootstrap`）。

use ewe_core::{
    agent::AgentManager,
    bot::BotStore,
    bridge::{AgentTurnState, ConnectionSnapshot},
    copy_store::CopyCommandRouter,
    host::HostRegistry,
    project::ProjectStore,
    snapshot::LiveSnapshotStore,
    terminal::TerminalManager,
    trust::ProjectTrustStore,
};
use ewe_shell::{engine::ShellEngine, paths::EwePaths, workspace::WorkspaceContextSnapshot};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

/// 根据当前 `AgentManager` 与 `BotStore` 构造最新的 `WorkspaceContextSnapshot` 并同步到 `ShellEngine`。
pub fn sync_workspace_context(
    shell: &Arc<Mutex<ShellEngine>>,
    agents: &Arc<Mutex<AgentManager>>,
    bots: &Arc<Mutex<BotStore>>,
) {
    let snapshot = {
        let ag = agents.lock().unwrap();
        let conv = ag.active_conversation();
        let all_convs = ag.list();
        let known_conversation_ids: Vec<String> = all_convs.iter().map(|c| c.id.clone()).collect();
        let mut any_waiting = false;
        let mut any_working = false;
        for c in &all_convs {
            if !c.pending_permissions.is_empty()
                || c.turn_state == Some(AgentTurnState::WaitingPermission)
            {
                any_waiting = true;
            } else if c.turn_state == Some(AgentTurnState::Running) {
                any_working = true;
            }
            for run in &c.subagent_runs {
                if !run.pending_permissions.is_empty()
                    || run.state == AgentTurnState::WaitingPermission
                {
                    any_waiting = true;
                } else if run.state == AgentTurnState::Running {
                    any_working = true;
                }
            }
        }
        let nav_dot = if any_waiting {
            "waiting"
        } else if any_working {
            "working"
        } else {
            "none"
        }
        .to_string();

        let title = if conv.title.trim().is_empty() {
            "Untitled".to_string()
        } else {
            conv.title.clone()
        };
        let thread_type = if conv.thread_type.trim().is_empty() {
            "chat".to_string()
        } else {
            conv.thread_type.clone()
        };
        let active_conversation_id = Some(conv.id.clone());
        let active_bot_tag = conv.active_bot_tag.clone();
        let has_subagents = !conv.subagent_runs.is_empty();
        let capability_tags = conv.capability_tags.clone();
        let active_title = title;

        let bot_workspace_side = active_bot_tag
            .as_deref()
            .and_then(|tag| bots.lock().unwrap().resolve_tag(tag))
            .and_then(|bot| bot.workspace_side);

        let (viewport_width, chrome_inset_left, chrome_inset_right) = {
            let sh = shell.lock().unwrap();
            (
                sh.workspace.context.viewport_width,
                sh.workspace.context.chrome_inset_left,
                sh.workspace.context.chrome_inset_right,
            )
        };

        WorkspaceContextSnapshot {
            active_conversation_id,
            thread_type,
            active_bot_tag,
            has_subagents,
            capability_tags,
            bot_workspace_side,
            active_title,
            nav_dot,
            known_conversation_ids,
            viewport_width,
            chrome_inset_left,
            chrome_inset_right,
        }
    };

    if let Ok(mut sh) = shell.lock() {
        sh.update_workspace_context(snapshot);
    }
}

#[derive(Clone)]
pub struct PlatformContext {
    pub shell: Arc<Mutex<ShellEngine>>,
    pub snapshots: Arc<Mutex<LiveSnapshotStore>>,
    pub command_router: Arc<Mutex<CopyCommandRouter>>,
    pub projects: Arc<Mutex<ProjectStore>>,
    pub bots: Arc<Mutex<BotStore>>,
    pub trust: Arc<Mutex<ProjectTrustStore>>,
    pub terminals: Arc<Mutex<TerminalManager>>,
    pub agents: Arc<Mutex<AgentManager>>,
    pub connection: Arc<Mutex<ConnectionSnapshot>>,
    pub agent_profiles: Arc<Mutex<Value>>,
    /// Desktop 与 Web 共享的唯一 `v1.*` 能力分发总线
    pub registry: Arc<HostRegistry>,
    pub paths: EwePaths,
    pub dev_defaults: bool,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub user_mods_dir: PathBuf,
    pub user_frame_dir: PathBuf,
    /// 桌面端与 Web 端共享的状态变更通知广播
    pub state_tx: broadcast::Sender<()>,
}

impl PlatformContext {
    /// 通知桌面端与所有已连接的 Web 客户端刷新状态
    pub fn notify_state_changed(&self) {
        sync_workspace_context(&self.shell, &self.agents, &self.bots);
        let _ = self.state_tx.send(());
    }

    /// 构造供 `ewe-shell::gateway::ModSessionGateway` 使用的平台无关运行时上下文。
    pub fn gateway_context(&self) -> ewe_shell::gateway::GatewayContext {
        ewe_shell::gateway::GatewayContext {
            shell: Arc::clone(&self.shell),
            snapshots: Arc::clone(&self.snapshots),
            command_router: Arc::clone(&self.command_router),
            projects: Arc::clone(&self.projects),
            bots: Arc::clone(&self.bots),
            terminals: Arc::clone(&self.terminals),
            agents: Arc::clone(&self.agents),
            connection: Arc::clone(&self.connection),
            agent_profiles: Arc::clone(&self.agent_profiles),
            registry: Arc::clone(&self.registry),
            data_dir: self.data_dir.clone(),
        }
    }

    /// 构造供独立 `ewe-devtools` crate 使用的最小宿主上下文视图。
    #[cfg(any(feature = "web", feature = "desktop"))]
    pub fn dev_context(&self) -> ewe_devtools::DevContext {
        ewe_devtools::DevContext {
            shell: Arc::clone(&self.shell),
            agents: Arc::clone(&self.agents),
            registry: Arc::clone(&self.registry),
            dev_defaults: self.dev_defaults,
            config_dir: self.config_dir.clone(),
            data_dir: self.data_dir.clone(),
            state_dir: self.state_dir.clone(),
            cache_dir: self.cache_dir.clone(),
            user_mods_dir: self.user_mods_dir.clone(),
            user_frame_dir: self.user_frame_dir.clone(),
            state_tx: self.state_tx.clone(),
        }
    }
}
