//! 平台宿主运行时上下文（解耦 `ewe-platform` 与根二进制装配层 `bootstrap`）。

use ewe_core::{
    agent::AgentManager,
    bot::BotStore,
    bridge::ConnectionSnapshot,
    copy_store::CopyCommandRouter,
    host::HostRegistry,
    project::ProjectStore,
    snapshot::LiveSnapshotStore,
    terminal::TerminalManager,
};
use ewe_shell::{engine::ShellEngine, paths::EwePaths};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

#[derive(Clone)]
pub struct PlatformContext {
    pub shell: Arc<Mutex<ShellEngine>>,
    pub snapshots: Arc<Mutex<LiveSnapshotStore>>,
    pub command_router: Arc<Mutex<CopyCommandRouter>>,
    pub projects: Arc<Mutex<ProjectStore>>,
    pub bots: Arc<Mutex<BotStore>>,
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
        let _ = self.state_tx.send(());
    }
}
