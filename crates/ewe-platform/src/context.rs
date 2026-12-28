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
use ewe_shell::{
    engine::ShellEngine,
    mods::extensions::ExtensionApprovalStore,
    paths::EwePaths,
    workspace::WorkspaceContextSnapshot,
};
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
        let session_scope = conv.scope.as_str().to_string();
        let has_project = conv.project_id.is_some();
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
            session_scope,
            has_project,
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
    pub shipped_dir: PathBuf,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub user_mods_dir: PathBuf,
    pub user_extensions_dir: PathBuf,
    pub user_frame_dir: PathBuf,
    pub extension_approvals: Arc<Mutex<ExtensionApprovalStore>>,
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

    /// 构造供独立 `ewe-devtools` crate 使用的最小宿主上下文视图（`user_mods_dir` 指向 `extensions/`）。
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
            user_mods_dir: self.user_extensions_dir.clone(),
            user_frame_dir: self.user_frame_dir.clone(),
            state_tx: self.state_tx.clone(),
        }
    }
}

#[cfg(test)]
impl PlatformContext {
    /// 构造基于临时 `root` 目录与仓库 `defaults/` 的标准测试 `PlatformContext` 夹具。
    pub(crate) fn test_fixture(root: &std::path::Path) -> Self {
        let config_dir = root.join("config");
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        std::fs::create_dir_all(config_dir.join("layouts")).unwrap();
        std::fs::write(
            config_dir.join("layouts/main.json"),
            include_str!("../../../defaults/layouts/main.json"),
        )
        .unwrap();
        Self::test_fixture_with_dirs(
            root,
            config_dir,
            defaults_dir.join("extensions"),
            defaults_dir.join("frame"),
            false,
        )
    }

    /// 构造自定义配置/Mod/Frame 目录的测试 `PlatformContext` 夹具（如 `--dev-defaults` 热重载测试）。
    pub(crate) fn test_fixture_with_dirs(
        root: &std::path::Path,
        config_dir: PathBuf,
        user_mods_dir: PathBuf,
        user_frame_dir: PathBuf,
        dev_defaults: bool,
    ) -> Self {
        let data_dir = root.join("data");
        let state_dir = root.join("state");
        let cache_dir = root.join("cache");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        let paths = EwePaths {
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            state_dir: state_dir.clone(),
            cache_dir: cache_dir.clone(),
        };
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ShellEngine::load_from_paths(&config_dir, &state_dir, &user_frame_dir, snapshots.clone())
                .unwrap(),
        ));
        if dev_defaults {
            shell.lock().unwrap().read_only_config = true;
        }
        let shipped_dir = if dev_defaults {
            config_dir.clone()
        } else {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults")
        };
        let user_extensions_dir = if dev_defaults {
            config_dir.join("extensions")
        } else {
            config_dir.join("extensions")
        };
        let extension_approvals = Arc::new(Mutex::new(ExtensionApprovalStore::load_or_new(
            state_dir.join("extension_approvals.json"),
        )));
        let (state_tx, _) = broadcast::channel(32);
        Self {
            shell,
            snapshots,
            command_router: Arc::new(Mutex::new(CopyCommandRouter::new())),
            projects: Arc::new(Mutex::new(ProjectStore::new())),
            bots: Arc::new(Mutex::new(BotStore::new())),
            trust: Arc::new(Mutex::new(ProjectTrustStore::load_or_new(
                state_dir.join("trusted_projects.json"),
            ))),
            terminals: Arc::new(Mutex::new(TerminalManager::new())),
            agents: Arc::new(Mutex::new(AgentManager::new())),
            connection: Arc::new(Mutex::new(ConnectionSnapshot {
                mode: ewe_core::bridge::BridgeMode::LocalOnly,
                connection_mode: None,
                cloud_url: None,
                endpoint: "standalone".into(),
                machine_id: None,
                worker_version: None,
                worker_update_available: false,
            })),
            agent_profiles: Arc::new(Mutex::new(serde_json::json!({ "items": [] }))),
            registry: Arc::new(HostRegistry::new()),
            paths,
            dev_defaults,
            shipped_dir,
            config_dir,
            data_dir,
            state_dir,
            cache_dir,
            user_mods_dir,
            user_extensions_dir,
            user_frame_dir,
            extension_approvals,
            state_tx,
        }
    }
}
