//! 桌面端与 Web 端共享的宿主启动引导上下文：
//! - 执行 `ewe-shell` 的 `installed.json` 指纹同步与 `frame/` 强制重建
//! - 初始化唯一共享的 `ShellEngine`、`LiveSnapshotStore` 与 `ewe-core` 业务域（Projects / Bots / Agent / Terminal）
//! - 装配统一的 `HostRegistry`（注册 `ShellModule`、业务域模块与可选的 `ewe-bridges` 适配器）

use anyhow::Result;
use ewe_core::{
    agent::{AgentManager, AgentModule},
    bot::{BotModule, BotStore},
    bridge::{Bridge, DomainEvent},
    copy_store::CopyCommandRouter,
    host::HostRegistry,
    project::{ProjectModule, ProjectStore},
    snapshot::LiveSnapshotStore,
    terminal::{TerminalManager, TerminalModule},
};
use ewe_shell::{
    engine::ShellEngine,
    mods::{
        sdk::sync_sdk_declarations,
        sync::{rebuild_frame_dir, sync_shipped_mods},
    },
    module::ShellModule,
    paths::{EwePaths, seed_config_from_defaults},
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

#[derive(Clone)]
pub struct AppContext {
    pub shell: Arc<Mutex<ShellEngine>>,
    pub snapshots: Arc<Mutex<LiveSnapshotStore>>,
    pub command_router: Arc<Mutex<CopyCommandRouter>>,
    pub projects: Arc<Mutex<ProjectStore>>,
    pub bots: Arc<Mutex<BotStore>>,
    pub terminals: Arc<Mutex<TerminalManager>>,
    pub agents: Arc<Mutex<AgentManager>>,
    pub bridge: Option<Arc<dyn Bridge>>,
    /// Desktop 与 Web 共享的唯一 `v1.*` 能力分发总线
    pub registry: Arc<HostRegistry>,
    pub shipped_dir: PathBuf,
    pub paths: EwePaths,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub user_mods_dir: PathBuf,
    pub user_frame_dir: PathBuf,
    /// 桌面端与 Web 端共享的状态变更通知广播
    pub state_tx: broadcast::Sender<()>,
}

impl AppContext {
    pub fn init(
        shipped_dir: impl AsRef<Path>,
        paths: EwePaths,
        hub_url: Option<String>,
    ) -> Result<Self> {
        let shipped_dir = shipped_dir.as_ref().to_path_buf();
        paths.ensure_dirs()?;
        let config_dir = paths.config_dir.clone();
        let data_dir = paths.data_dir.clone();
        let state_dir = paths.state_dir.clone();
        let cache_dir = paths.cache_dir.clone();
        let user_mods_dir = paths.mods_dir();
        let user_frame_dir = paths.frame_dir();

        // 1. 从只读 defaults/ 种子初始化 XDG config_dir，并执行 mods 指纹同步与 frame/ 强制重建
        seed_config_from_defaults(&shipped_dir, &config_dir)?;
        let sync_report = sync_shipped_mods(&shipped_dir.join("mods"), &user_mods_dir)?;
        for note in &sync_report.notes {
            log::info!("[mod-sync] {note}");
        }
        let rebuilt_frames = rebuild_frame_dir(&shipped_dir.join("frame"), &user_frame_dir)?;
        log::info!("[frame-sync] 已重建跨布局壳层界面: {:?}", rebuilt_frames);
        let sdk_dts_path = sync_sdk_declarations(&config_dir)?;
        log::info!("[sdk-sync] 已同步 Mod SDK 类型声明: {}", sdk_dts_path.display());

        // 2. 初始化共享状态存储与跨端 UI 壳层（ewe-shell）
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let command_router = Arc::new(Mutex::new(CopyCommandRouter::new()));
        let shell = Arc::new(Mutex::new(ShellEngine::load_from_paths(
            &config_dir,
            &state_dir,
            &user_frame_dir,
            Arc::clone(&snapshots),
        )?));
        {
            let guard = shell.lock().unwrap();
            let resolved_theme = guard.resolve_theme();
            log::info!(
                "XDG 目录就绪: config={} · data={} · state={} · cache={}",
                config_dir.display(),
                data_dir.display(),
                state_dir.display(),
                cache_dir.display()
            );
            log::info!(
                "已加载默认布局: {} (共 {} 个布局) · Frame Screens: {:?} · 主题: {} (source={})",
                guard.active_layout_name,
                guard.layouts.len(),
                guard.frame_screens,
                resolved_theme.name,
                resolved_theme.source
            );
        }

        // 3. 初始化核心业务领域状态（Projects / Bots / Terminal / Agent）
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let terminals = Arc::new(Mutex::new(TerminalManager::new()));
        let agents = Arc::new(Mutex::new(AgentManager::new()));

        let (state_tx, _) = broadcast::channel(64);
        let notify: Arc<dyn Fn() + Send + Sync> = {
            let tx = state_tx.clone();
            Arc::new(move || {
                let _ = tx.send(());
            })
        };

        // 4. 按配置挂载外部桥接（ewe-bridges）
        let mut registry = HostRegistry::new();
        let bridge: Option<Arc<dyn Bridge>> = {
            #[cfg(feature = "bridge-sheepcote")]
            {
                if let Some(url) = hub_url {
                    let transport = Arc::new(
                        ewe_bridges::sheepcote::transport::WebSocketTransport::new(url, None),
                    );
                    let hub = ewe_bridges::sheepcote::Sheepcote::new(transport);
                    let sheepcote_mod =
                        ewe_bridges::sheepcote::SheepcoteModule::new(Arc::clone(&hub));
                    registry.register_module(&sheepcote_mod);
                    log::info!(
                        "[bridge] 已挂载 sheepcote 桥接: {}",
                        ewe_core::bridge::Bridge::endpoint(hub.as_ref())
                    );
                    Some(hub as Arc<dyn Bridge>)
                } else {
                    None
                }
            }
            #[cfg(not(feature = "bridge-sheepcote"))]
            {
                if hub_url.is_some() {
                    log::warn!("当前构建未启用 `bridge-sheepcote` feature，已忽略 --hub-url");
                }
                None
            }
        };

        // 4.5 在无外部 Bridge 的本地模式下，初始化示例会话与项目/Bot 以便直观预览全部 Chatbox 细节
        if bridge.is_none() {
            let mut agent_guard = agents.lock().unwrap();
            let mut proj_guard = projects.lock().unwrap();
            let mut bot_guard = bots.lock().unwrap();
            agent_guard.seed_showcase_session(&mut proj_guard, &mut bot_guard);
            let mut snap_guard = snapshots.lock().unwrap();
            proj_guard.sync_snapshot(&mut snap_guard);
            bot_guard.sync_snapshot(&mut snap_guard);
            agent_guard.sync_snapshot(&mut snap_guard);
        }

        // 5. 将 UI 壳层与业务领域模块统一注册到 HostRegistry
        registry.register_module(&ShellModule::new(Arc::clone(&shell), Arc::clone(&notify)));
        registry.register_module(&ProjectModule::new(
            Arc::clone(&projects),
            Arc::clone(&snapshots),
            Arc::clone(&notify),
        ));
        registry.register_module(&BotModule::new(
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            Arc::clone(&notify),
        ));
        registry.register_module(&TerminalModule::new(Arc::clone(&terminals)));
        registry.register_module(&AgentModule::new(
            Arc::clone(&agents),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            bridge.clone(),
            Arc::clone(&notify),
        ));

        log::info!(
            "[host-registry] 已注册模块: {:?}（共 {} 个 v1.* 方法）",
            registry.module_names(),
            registry.method_names().len()
        );

        Ok(Self {
            shell,
            snapshots,
            command_router,
            projects,
            bots,
            terminals,
            agents,
            bridge,
            registry: Arc::new(registry),
            shipped_dir,
            paths,
            config_dir,
            data_dir,
            state_dir,
            cache_dir,
            user_mods_dir,
            user_frame_dir,
            state_tx,
        })
    }

    /// 通知桌面端与所有已连接的 Web 客户端刷新状态
    pub fn notify_state_changed(&self) {
        let _ = self.state_tx.send(());
    }

    /// 在 Tokio 运行时内启动桥接事件投影循环：将 `DomainEvent` 实时同步到 `ewe-core` 领域状态与 `LiveSnapshotStore`
    pub fn spawn_bridge_projector(&self) {
        let Some(bridge) = &self.bridge else {
            return;
        };
        let mut rx = bridge.subscribe_events();
        let terminals = Arc::clone(&self.terminals);
        let agents = Arc::clone(&self.agents);
        let snapshots = Arc::clone(&self.snapshots);
        let state_tx = self.state_tx.clone();

        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                match ev {
                    DomainEvent::TerminalStatusChanged {
                        machine_id,
                        terminal_id,
                        status,
                        turn,
                    } => {
                        let mut mgr = terminals.lock().unwrap();
                        mgr.upsert_status(machine_id, terminal_id, status, turn);
                        mgr.sync_snapshot(&mut snapshots.lock().unwrap());
                        let _ = state_tx.send(());
                    }
                    DomainEvent::AgentTurnUpdated {
                        conversation_id,
                        turn_id,
                        state,
                        delta,
                    } => {
                        let mut mgr = agents.lock().unwrap();
                        if let Some(chunk) = delta {
                            mgr.append_assistant_delta(&conversation_id, &turn_id, &chunk);
                        }
                        mgr.set_turn_state(&conversation_id, state);
                        mgr.sync_snapshot(&mut snapshots.lock().unwrap());
                        let _ = state_tx.send(());
                    }
                    DomainEvent::StoreUpdated { key, .. } => {
                        log::debug!("[bridge-projector] 收到远端 Store 更新: {key}");
                        let _ = state_tx.send(());
                    }
                    DomainEvent::Raw { source, .. } => {
                        log::trace!("[bridge-projector] 收到原始事件 ({source})");
                    }
                }
            }
        });
    }
}
