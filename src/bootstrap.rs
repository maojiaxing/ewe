//! 桌面端与 Web 端共享的宿主启动引导上下文：
//! - 执行 `ewe-shell` 的 `installed.json` 指纹同步
//! - 初始化唯一共享的 `ShellEngine`、`LiveSnapshotStore` 与 `ewe-core` 业务域（Projects / Bots / Agent / Terminal）
//! - 装配统一的 `HostRegistry`（注册 `ShellModule`、业务域模块与可选的 `ewe-bridges` 适配器）

use anyhow::Result;
use ewe_core::{
    agent::{ActiveStreamMap, AgentManager, AgentModule, SessionStreamMap},
    bot::{BotModule, BotStore},
    bridge::{Bridge, BridgeMode, ConnectionSnapshot, DomainEvent},
    commands::{CommandCatalogStore, CommandModule},
    copy_store::CopyCommandRouter,
    host::{HostRegistry, host_methods},
    memory::{MemoryModule, MemoryStore, build_memory_snapshot},
    model_families::{
        ModelCatalogStore, ModelFamilyModule, ModelFamilyStore, new_settings_file_lock,
    },
    orchestrator::OrchestratorEndpoint,
    project::{ProjectModule, ProjectStore},
    skills::{HUB_SKILLS_NAMESPACE, SkillModule, SkillStore, sync_skills_from_hub},
    snapshot::{LiveSnapshotStore, topics},
    task::{TaskCheckpointStore, TaskModule, build_tasks_snapshot},
    terminal::{TerminalManager, TerminalModule},
    trust::ProjectTrustStore,
};
#[cfg(feature = "bridge-sheepcote")]
use ewe_core::task::refresh_tasks_snapshot;
#[cfg(feature = "bridge-sheepcote")]
use ewe_core::{
    agent::{
        BackendSessionRoute, SubagentCarrier, SystemNoticeLevel, ensure_session_stream,
        execute_idle_parent_auto_resume, spawn_subagent_stream_consumer,
        spawn_turn_stream_consumer_with_session_streams,
    },
    bridge::{AgentTurnState, ResolvedConnectionMode, TerminalStatus},
    terminal::TerminalSession,
};
use ewe_shell::{
    engine::ShellEngine,
    mods::{
        extensions::ExtensionApprovalStore,
        sdk::sync_sdk_declarations,
        sync::{inspect_legacy_mods_dir, sync_shipped_extensions},
    },
    module::ShellModule,
    paths::{EwePaths, seed_config_from_defaults},
};
use serde_json::{Value, json};
use std::collections::HashMap;
#[cfg(feature = "bridge-sheepcote")]
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::broadcast;

struct ConfigWatcherHandle {
    stop_tx: std::sync::mpsc::Sender<ewe_shell::watcher::ConfigWatchMessage>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ConfigWatcherHandle {
    fn stop(&mut self) {
        let _ = self
            .stop_tx
            .send(ewe_shell::watcher::ConfigWatchMessage::Shutdown);
        if let Some(join) = self.join.take()
            && join.thread().id() != std::thread::current().id()
        {
            let _ = join.join();
        }
    }
}

impl Drop for ConfigWatcherHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone)]
pub struct AppContext {
    pub shell: Arc<Mutex<ShellEngine>>,
    pub snapshots: Arc<Mutex<LiveSnapshotStore>>,
    pub command_router: Arc<Mutex<CopyCommandRouter>>,
    pub projects: Arc<Mutex<ProjectStore>>,
    pub bots: Arc<Mutex<BotStore>>,
    pub trust: Arc<Mutex<ProjectTrustStore>>,
    pub tasks: Arc<TaskCheckpointStore>,
    pub memory: Arc<MemoryStore>,
    pub model_families: Arc<Mutex<ModelFamilyStore>>,
    pub model_catalog: Arc<Mutex<ModelCatalogStore>>,
    pub skills: Arc<Mutex<SkillStore>>,
    pub terminals: Arc<Mutex<TerminalManager>>,
    pub agents: Arc<Mutex<AgentManager>>,
    pub orchestrator: Arc<OrchestratorEndpoint>,
    orchestrator_listener: Arc<Mutex<Option<std::net::TcpListener>>>,
    config_watcher: Arc<Mutex<Option<ConfigWatcherHandle>>>,
    shutdown_requested: Arc<AtomicBool>,
    pub active_agent_streams: ActiveStreamMap,
    pub session_agent_streams: SessionStreamMap,
    pub connection: Arc<Mutex<ConnectionSnapshot>>,
    pub agent_profiles: Arc<Mutex<Value>>,
    pub bridge: Option<Arc<dyn Bridge>>,
    #[cfg(feature = "bridge-sheepcote")]
    pub sheepcote: Option<Arc<ewe_bridges::sheepcote::Sheepcote>>,
    /// Desktop 与 Web 共享的唯一 `v1.*` 能力分发总线
    pub registry: Arc<HostRegistry>,
    pub shipped_dir: PathBuf,
    pub paths: EwePaths,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub user_mods_dir: PathBuf,
    pub user_extensions_dir: PathBuf,
    pub extension_approvals: Arc<Mutex<ExtensionApprovalStore>>,
    /// 桌面端与 Web 端共享的状态变更通知广播
    pub state_tx: broadcast::Sender<()>,
}

impl AppContext {
    pub fn init(
        shipped_dir: impl AsRef<Path>,
        paths: EwePaths,
        cloud_url: Option<String>,
    ) -> Result<Self> {
        Self::init_with_connection_mode(shipped_dir, paths, cloud_url, None)
    }

    pub fn init_with_connection_mode(
        shipped_dir: impl AsRef<Path>,
        paths: EwePaths,
        cloud_url: Option<String>,
        connection_mode: Option<&str>,
    ) -> Result<Self> {
        Self::init_with_options(shipped_dir, paths, cloud_url, connection_mode, false)
    }

    pub fn init_with_options(
        shipped_dir: impl AsRef<Path>,
        paths: EwePaths,
        cloud_url: Option<String>,
        connection_mode: Option<&str>,
        mock: bool,
    ) -> Result<Self> {
        Self::init_inner(
            shipped_dir.as_ref().to_path_buf(),
            paths,
            cloud_url,
            connection_mode,
            false,
            mock,
            #[cfg(feature = "bridge-sheepcote")]
            None,
        )
    }

    /// 供集成测试在隔离的 `runtime_dir` 与自定义 `worker.toml` 上启动真实 `AppContext`。
    #[cfg(feature = "bridge-sheepcote")]
    pub fn init_with_local_worker(
        shipped: &Path,
        mut paths: EwePaths,
        worker_options: ewe_bridges::sheepcote::LocalWorkerOptions,
    ) -> Result<Self> {
        let root = shipped.canonicalize()?;
        ensure_outside_defaults_root(&root, &paths.data_dir, "数据目录")?;
        ensure_outside_defaults_root(&root, &paths.state_dir, "状态目录")?;
        paths.config_dir = root.clone();
        Self::init_inner(root, paths, None, None, true, false, Some(worker_options))
    }

    /// 离线示例模式快捷入口：直接监听仓库 `defaults/`，使用临时目录与示例会话（不连接 Sheepcote）。
    pub fn init_defaults(shipped: &Path, scratch: &Path, cache_dir: PathBuf) -> Result<Self> {
        let paths = EwePaths {
            config_dir: shipped.to_path_buf(),
            data_dir: scratch.join("data"),
            state_dir: scratch.join("state"),
            cache_dir,
        };
        Self::init_defaults_with_options(shipped, paths, None, None, true)
    }

    /// 源码开发模式入口：直接监听仓库 `defaults/`（配置只读），可按 `mock` 决定是否连接真实 Sheepcote Bridge。
    pub fn init_defaults_with_options(
        shipped: &Path,
        mut paths: EwePaths,
        cloud_url: Option<String>,
        connection_mode: Option<&str>,
        mock: bool,
    ) -> Result<Self> {
        let root = shipped.canonicalize()?;
        anyhow::ensure!(
            root.join("layouts/main.json").is_file()
                && (root.join("extensions").is_dir() || root.join("mods").is_dir()),
            "请用 --defaults-dir 指定包含 layouts/main.json 和 extensions/（或 mods/）的仓库 defaults 目录"
        );
        // 避免 data / state / cache 或其父级链接把运行时产物写入源码树。
        ensure_outside_defaults_root(&root, &paths.data_dir, "数据目录")?;
        ensure_outside_defaults_root(&root, &paths.state_dir, "状态目录")?;
        ensure_outside_defaults_root(&root, &paths.cache_dir.join("nsh-web"), "缓存目录")?;
        paths.config_dir = root.clone();
        Self::init_inner(
            root,
            paths,
            cloud_url,
            connection_mode,
            true,
            mock,
            #[cfg(feature = "bridge-sheepcote")]
            None,
        )
    }

    fn init_inner(
        shipped_dir: PathBuf,
        paths: EwePaths,
        cloud_url: Option<String>,
        connection_mode: Option<&str>,
        dev_defaults: bool,
        mock: bool,
        #[cfg(feature = "bridge-sheepcote")] worker_options: Option<
            ewe_bridges::sheepcote::LocalWorkerOptions,
        >,
    ) -> Result<Self> {
        paths.ensure_dirs()?;
        let config_dir = paths.config_dir.clone();
        let data_dir = paths.data_dir.clone();
        let state_dir = paths.state_dir.clone();
        let cache_dir = paths.cache_dir.clone();
        let user_mods_dir = paths.mods_dir();
        let user_extensions_dir = if dev_defaults {
            shipped_dir.join("extensions")
        } else {
            paths.extensions_dir()
        };

        // §3.8：先按原格式恢复未完成的 activation.json 事务；恢复失败时停止迁移并报告，不强行清理。
        if !dev_defaults {
            #[cfg(any(feature = "web", feature = "desktop"))]
            match ewe_devtools::recover_pending_activation(&state_dir, &config_dir) {
                ewe_devtools::RecoveryOutcome::None => {}
                ewe_devtools::RecoveryOutcome::Cleaned => {
                    log::info!("[devtools-recovery] 已清理上次中断的未决启用产物，恢复原布局");
                }
                ewe_devtools::RecoveryOutcome::Busy => {
                    log::warn!("[devtools-recovery] 配置根目录存在活跃启用写锁，跳过自动恢复");
                }
                ewe_devtools::RecoveryOutcome::RecoveryRequired(reason) => {
                    log::error!("[devtools-recovery] 停止配置迁移与自动恢复，请人工核对: {reason}");
                    anyhow::bail!(
                        "检测到需要人工恢复的未决启用事务，已停止配置迁移（未强行清理任何文件）: {reason}"
                    );
                }
            }
        }

        if dev_defaults {
            log::info!(
                "[dev-defaults] 直接监听 {}（配置只读，{}）",
                shipped_dir.display(),
                if mock {
                    "离线示例模式，未连接 Sheepcote"
                } else {
                    "已接入真实 Sheepcote Bridge"
                }
            );
        } else {
            seed_config_from_defaults(&shipped_dir, &config_dir)?;
            let shipped_ext = shipped_dir.join("extensions");
            if shipped_ext.is_dir() {
                let sync_report = sync_shipped_extensions(&shipped_ext, &user_extensions_dir)?;
                for note in &sync_report.notes {
                    log::info!("[extension-sync] {note}");
                }
                for note in inspect_legacy_mods_dir(&user_mods_dir) {
                    log::info!("[legacy-mods] {note}");
                }
            }
            let sdk_dts_path = sync_sdk_declarations(&config_dir)?;
            log::info!(
                "[sdk-sync] 已同步 Extension SDK 类型声明: {}",
                sdk_dts_path.display()
            );
        }

        let extension_approvals = Arc::new(Mutex::new(ExtensionApprovalStore::load_or_new(
            state_dir.join("extension_approvals.json"),
        )));

        // 2. 初始化共享状态存储与跨端 UI 壳层（ewe-shell）
        let settings_lock = new_settings_file_lock();
        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let command_router = Arc::new(Mutex::new(CopyCommandRouter::new()));
        let shell = Arc::new(Mutex::new(ShellEngine::load_from_paths(
            &config_dir,
            &state_dir,
            &user_extensions_dir,
            Arc::clone(&snapshots),
        )?));
        {
            let mut guard = shell.lock().unwrap();
            guard.read_only_config = dev_defaults;
            guard.set_settings_lock(Arc::clone(&settings_lock));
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

        // 3. 初始化核心业务领域状态（Projects / Bots / Trust / Terminal / Agent）
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let trust = Arc::new(Mutex::new(ProjectTrustStore::load_or_new(
            state_dir.join("trusted_projects.json"),
        )));
        {
            let mut bot_guard = bots.lock().unwrap();
            if let Err(err) = bot_guard.load_builtin_ewe() {
                log::warn!("[bots] 加载内置 @ewe 定义失败: {err}");
            }
            if let Err(err) = bot_guard.load_builtin_coordinator() {
                log::warn!("[bots] 加载内置 @coordinator 定义失败: {err}");
            }
            if let Err(err) = bot_guard.load_builtin_lonewolf() {
                log::warn!("[bots] 加载内置 @lonewolf 定义失败: {err}");
            }
            if !dev_defaults {
                bot_guard.load_dir(&config_dir.join("bots"), "user");
            }
            // 工作区 `.agents/bots/*.md`、`.ewe/extensions/*` 统一走项目信任闸门；
            // 旧 `.ewe/mods/*` 只读保留并输出迁移提示，绝不自动执行或沿用旧授权。
            if let Ok(cwd) = std::env::current_dir() {
                if dev_defaults {
                    bot_guard.load_dir(&cwd.join(".agents/bots"), "workspace");
                } else if let Ok(scan) = ProjectTrustStore::scan_workspace(&cwd)
                    && !scan.is_empty()
                {
                    if !scan.mod_dirs.is_empty() {
                        log::info!(
                            "[legacy-mods] 工作区 {} 存在旧版 .ewe/mods/{:?}，已只读保留；请迁移至 .ewe/extensions/ 并重新批准",
                            scan.root.display(),
                            scan.mod_dirs
                        );
                    }
                    let mut trust_guard = trust.lock().unwrap();
                    let bots_ok = scan.bot_files.is_empty() || trust_guard.is_trusted(&scan, "bots");
                    let ext_ok = scan.extension_dirs.is_empty()
                        || trust_guard.is_trusted(&scan, "extensions");
                    if !scan.bot_files.is_empty() && trust_guard.is_trusted(&scan, "bots") {
                        bot_guard.load_dir(&scan.root.join(".agents/bots"), "workspace");
                    }
                    if !bots_ok || !ext_ok {
                        log::info!(
                            "[trust] 检测到未信任的工作区项目扩展（root={}, bots={:?}, extensions={:?}），已拦截加载，待用户在可信宿主界面确认",
                            scan.root.display(),
                            scan.bot_files,
                            scan.extension_dirs
                        );
                        trust_guard.record_untrusted(scan);
                    }
                }
            }
        }
        let terminals = Arc::new(Mutex::new(TerminalManager::new()));
        let agents = Arc::new(Mutex::new(AgentManager::load_or_new(
            data_dir.join("conversations.json"),
        )));
        // 启动恢复后立即绑定 state_dir、按 BotStore 重建各会话策略（含 @lonewolf 崩溃恢复）并做孤儿 handoff GC
        {
            let mut agent_guard = agents.lock().unwrap();
            agent_guard.set_state_dir(state_dir.clone());
            agent_guard.sync_bot_policies(&bots.lock().unwrap());
            let pruned = agent_guard.gc_stale_handoffs_on_startup();
            if pruned > 0 {
                log::info!("[lonewolf] 启动 GC 清理了 {pruned} 个孤儿或过期 handoff 归档目录");
            }
        }
        let tasks = Arc::new(TaskCheckpointStore::new(&state_dir));
        let memory = Arc::new(MemoryStore::new(&state_dir));
        // `--dev-defaults` 下仓库 defaults/settings.json 严格只读，开发态用户编辑落盘至 state_dir/dev-settings.json
        let (mf_user_path, mf_readonly_base) = if dev_defaults {
            (
                state_dir.join("dev-settings.json"),
                Some(config_dir.join("settings.json")),
            )
        } else {
            (paths.settings_path(), None)
        };
        let model_families = Arc::new(Mutex::new(ModelFamilyStore::new(
            mf_user_path,
            mf_readonly_base,
            Arc::clone(&settings_lock),
            dev_defaults,
        )));
        let model_catalog = Arc::new(Mutex::new(ModelCatalogStore::load_or_new(
            cache_dir.join("model_catalog.json"),
        )));
        let command_catalog = Arc::new(Mutex::new(CommandCatalogStore::load_or_new(
            cache_dir.join("command_catalog.json"),
        )));
        let skill_config_dir = if dev_defaults {
            state_dir.join("dev-skills")
        } else {
            config_dir.clone()
        };
        let skills = Arc::new(Mutex::new(SkillStore::load_or_new(
            skill_config_dir,
            &data_dir,
            dev_defaults,
        )));
        agents
            .lock()
            .unwrap()
            .set_command_catalog(Arc::clone(&command_catalog));
        agents
            .lock()
            .unwrap()
            .set_model_catalog(Arc::clone(&model_catalog));
        let active_agent_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));
        let session_agent_streams = SessionStreamMap::new();

        let (state_tx, _) = broadcast::channel(64);
        let notify: Arc<dyn Fn() + Send + Sync> = {
            let tx = state_tx.clone();
            let shell_for_notify = Arc::clone(&shell);
            let agents_for_notify = Arc::clone(&agents);
            let bots_for_notify = Arc::clone(&bots);
            Arc::new(move || {
                ewe_platform::context::sync_workspace_context(
                    &shell_for_notify,
                    &agents_for_notify,
                    &bots_for_notify,
                );
                let _ = tx.send(());
            })
        };

        // 4. 挂载 Sheepcote 独立 Worker（LocalIpc）+ 可选 Cloud 双模桥接（ewe-bridges）
        let mut registry = HostRegistry::new();
        #[cfg(feature = "bridge-sheepcote")]
        let (bridge, sheepcote): (
            Option<Arc<dyn Bridge>>,
            Option<Arc<ewe_bridges::sheepcote::Sheepcote>>,
        ) = if mock {
            (None, None)
        } else {
            let opts = match worker_options {
                Some(opts) => opts,
                None => {
                    let conn_mode = match connection_mode {
                        Some(raw) => ewe_bridges::sheepcote::parse_connection_mode(raw)?,
                        None => ewe_bridges::sheepcote::connection_mode_from_env()?,
                    };
                    // dev-defaults 下配置目录指向仓库 defaults/（只读），避免嵌入式 Worker 配置路径触碰源码树
                    let worker_config_dir = if dev_defaults {
                        state_dir.join("worker-config")
                    } else {
                        config_dir.clone()
                    };
                    let mut opts = ewe_bridges::sheepcote::LocalWorkerOptions::new(
                        worker_config_dir,
                        conn_mode,
                    );
                    opts.expected_version = env!("CARGO_PKG_VERSION").to_string();
                    opts
                }
            };
            let client = ewe_bridges::sheepcote::Sheepcote::new_with_options(
                &state_dir,
                cloud_url.clone(),
                opts,
            )?;
            let sheepcote_mod = ewe_bridges::sheepcote::SheepcoteModule::new(Arc::clone(&client));
            registry.register_module(&sheepcote_mod);
            (Some(Arc::clone(&client) as Arc<dyn Bridge>), Some(client))
        };
        #[cfg(not(feature = "bridge-sheepcote"))]
        let bridge: Option<Arc<dyn Bridge>> = {
            let _ = connection_mode;
            if cloud_url.is_some() {
                log::warn!(
                    "当前构建未启用 `bridge-sheepcote` feature，已忽略 --cloud-url/--hub-url"
                );
            }
            None
        };

        let init_conn = match &bridge {
            Some(br) => ConnectionSnapshot {
                mode: br.mode(),
                connection_mode: br.connection_mode(),
                cloud_url: cloud_url.clone(),
                endpoint: br.endpoint(),
                machine_id: br.machine_id(),
                worker_version: br.worker_version(),
                worker_update_available: br.worker_update_available(),
            },
            None => ConnectionSnapshot {
                mode: BridgeMode::LocalOnly,
                connection_mode: None,
                cloud_url: None,
                endpoint: "standalone".to_string(),
                machine_id: None,
                worker_version: None,
                worker_update_available: false,
            },
        };
        let connection = Arc::new(Mutex::new(init_conn.clone()));
        model_catalog
            .lock()
            .unwrap()
            .set_local_machine_id(init_conn.machine_id.clone());
        let initial_profiles = if bridge.is_none() {
            model_catalog.lock().unwrap().seed_mock_catalog()
        } else {
            json!({ "items": [] })
        };
        let agent_profiles = Arc::new(Mutex::new(initial_profiles.clone()));
        let initial_tasks_snap = build_tasks_snapshot(&tasks, init_conn.worker_version.as_deref());
        let initial_memory_snap = build_memory_snapshot(&memory);
        {
            let mut snap_guard = snapshots.lock().unwrap();
            snap_guard.publish(topics::CONNECTION, json!(init_conn));
            snap_guard.publish(topics::AGENT_PROFILES, initial_profiles);
            snap_guard.publish(topics::TASKS, initial_tasks_snap);
            snap_guard.publish(topics::MEMORY, initial_memory_snap);
        }

        // 4.5 在无外部 Bridge 的本地模式下，初始化示例会话与项目/Bot 以便直观预览全部 Conversation 细节
        if bridge.is_none() {
            let mut agent_guard = agents.lock().unwrap();
            let mut proj_guard = projects.lock().unwrap();
            let mut bot_guard = bots.lock().unwrap();
            agent_guard.seed_showcase_session(&mut proj_guard, &mut bot_guard);
            let mut snap_guard = snapshots.lock().unwrap();
            proj_guard.sync_snapshot(&mut snap_guard);
            bot_guard.sync_snapshot(&mut snap_guard);
            agent_guard.sync_snapshot(&mut snap_guard);
        } else {
            let mut snap_guard = snapshots.lock().unwrap();
            bots.lock().unwrap().sync_snapshot(&mut snap_guard);
            agents.lock().unwrap().sync_snapshot(&mut snap_guard);
        }
        {
            let cat = model_catalog.lock().unwrap();
            let b = bots.lock().unwrap();
            let t = trust.lock().unwrap();
            let mut mf = model_families.lock().unwrap();
            let items = mf.list_options(None, None, None, None, false, Some(&t), &cat, &b);
            let payload = json!({
                "items": items,
                "devDefaults": mf.is_dev_defaults(),
                "settingsPath": mf.user_settings_path().display().to_string(),
            });
            drop(mf);
            drop(t);
            drop(b);
            drop(cat);
            snapshots
                .lock()
                .unwrap()
                .publish(topics::MODEL_FAMILIES, payload);
        }
        SkillModule::publish_snapshot(&skills, Some(&trust), &snapshots);

        // 5. 将 UI 壳层、连接状态与业务领域模块统一注册到 HostRegistry
        {
            let conn = Arc::clone(&connection);
            registry.register_method(
                host_methods::CONNECTION_GET,
                Arc::new(move |_| {
                    let conn = Arc::clone(&conn);
                    Box::pin(async move { Ok(json!(conn.lock().unwrap().clone())) })
                }),
            );
        }
        {
            let profiles = Arc::clone(&agent_profiles);
            let br = bridge.clone();
            let snaps = Arc::clone(&snapshots);
            let catalog_for_list = Arc::clone(&model_catalog);
            let mf_for_list = Arc::clone(&model_families);
            let bots_for_list = Arc::clone(&bots);
            let trust_for_list = Arc::clone(&trust);
            let on_changed = Arc::clone(&notify);
            registry.register_method(
                host_methods::AGENT_PROFILES_LIST,
                Arc::new(move |payload| {
                    let profiles = Arc::clone(&profiles);
                    let br = br.clone();
                    let snaps = Arc::clone(&snaps);
                    let catalog_for_list = Arc::clone(&catalog_for_list);
                    let mf_for_list = Arc::clone(&mf_for_list);
                    let bots_for_list = Arc::clone(&bots_for_list);
                    let trust_for_list = Arc::clone(&trust_for_list);
                    let on_changed = Arc::clone(&on_changed);
                    Box::pin(async move {
                        let refresh = payload
                            .get("refresh")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let machine = payload
                            .get("machine")
                            .or_else(|| payload.get("machineId"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && *s != "local")
                            .map(str::to_string);
                        if let Some(br) = br {
                            let mut params = json!({ "refresh": refresh });
                            if let Some(ref m) = machine {
                                params["machine"] = json!(m);
                            }
                            if let Ok(val) = br.rpc("agent.profile_list", params).await {
                                let cat_changed = catalog_for_list
                                    .lock()
                                    .unwrap()
                                    .ingest_profile_list(machine.as_deref(), &val);
                                if machine.is_none() || machine == br.machine_id() {
                                    *profiles.lock().unwrap() = val.clone();
                                    snaps
                                        .lock()
                                        .unwrap()
                                        .publish(topics::AGENT_PROFILES, val.clone());
                                }
                                if cat_changed {
                                    publish_model_families_snapshot(
                                        &mf_for_list,
                                        &catalog_for_list,
                                        &bots_for_list,
                                        &trust_for_list,
                                        &snaps,
                                    );
                                }
                                if cat_changed || machine.is_none() || machine == br.machine_id() {
                                    on_changed();
                                }
                                return Ok(val);
                            }
                        }
                        Ok(profiles.lock().unwrap().clone())
                    })
                }),
            );
        }
        {
            let br = bridge.clone();
            let profiles = Arc::clone(&agent_profiles);
            registry.register_method(
                host_methods::MACHINES_LIST,
                Arc::new(move |_| {
                    let br = br.clone();
                    let profiles = Arc::clone(&profiles);
                    Box::pin(async move {
                        let local_machine = br.as_ref().and_then(|b| b.machine_id());
                        let online = local_machine.is_some();
                        let local_id = local_machine.unwrap_or_else(|| "local".to_string());
                        let local_profiles = profiles
                            .lock()
                            .unwrap()
                            .get("items")
                            .cloned()
                            .unwrap_or_else(|| json!([]));
                        let mut items: Vec<Value> = Vec::new();
                        let mut seen_local = false;

                        if let Some(ref b) = br {
                            if b.mode() == BridgeMode::CloudConnected {
                                if let Ok(res) = b.rpc("machine.list", json!({})).await {
                                    if let Some(arr) = res.get("items").and_then(Value::as_array) {
                                        for m in arr {
                                            let mid = m
                                                .get("machine_id")
                                                .and_then(Value::as_str)
                                                .unwrap_or_default();
                                            let is_local = mid == local_id;
                                            if is_local {
                                                seen_local = true;
                                            }
                                            let label = if is_local {
                                                "This computer".to_string()
                                            } else {
                                                m.get("labels")
                                                    .and_then(|l| l.get("name"))
                                                    .and_then(Value::as_str)
                                                    .unwrap_or(mid)
                                                    .to_string()
                                            };
                                            items.push(json!({
                                                "machine_id": mid,
                                                "name": label,
                                                "os": m.get("os").cloned().unwrap_or(json!(std::env::consts::OS)),
                                                "online": m.get("online").and_then(Value::as_bool).unwrap_or(is_local),
                                                "is_local": is_local,
                                                "agent_profiles": m.get("agent_profiles").cloned().unwrap_or_else(|| json!([])),
                                            }));
                                        }
                                    }
                                }
                            }
                        }

                        if !seen_local {
                            items.insert(
                                0,
                                json!({
                                    "machine_id": local_id,
                                    "name": "This computer",
                                    "os": std::env::consts::OS,
                                    "online": online,
                                    "is_local": true,
                                    "agent_profiles": local_profiles,
                                }),
                            );
                        }
                        Ok(json!({
                            "local_machine_id": local_id,
                            "items": items,
                        }))
                    })
                }),
            );
        }
        {
            registry.register_method(
                host_methods::FS_LIST_DIRS,
                Arc::new(move |payload| {
                    Box::pin(async move {
                        let raw_path = payload
                            .get("path")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let show_hidden = payload
                            .get("showHidden")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let target = match raw_path {
                            Some(p) => PathBuf::from(p),
                            None => std::env::var_os("HOME")
                                .or_else(|| std::env::var_os("USERPROFILE"))
                                .map(PathBuf::from)
                                .or_else(|| std::env::current_dir().ok())
                                .unwrap_or_else(|| PathBuf::from(".")),
                        };
                        let resolved = std::fs::canonicalize(&target).unwrap_or(target);
                        let parent = resolved.parent().map(|p| p.to_string_lossy().to_string());
                        let mut dirs: Vec<Value> = Vec::new();
                        if let Ok(entries) = std::fs::read_dir(&resolved) {
                            for entry in entries.flatten() {
                                let path = entry.path();
                                if !path.is_dir() {
                                    continue;
                                }
                                let name = entry.file_name().to_string_lossy().to_string();
                                if !show_hidden && name.starts_with('.') {
                                    continue;
                                }
                                dirs.push(json!({
                                    "name": name,
                                    "path": path.to_string_lossy().to_string(),
                                }));
                            }
                        }
                        dirs.sort_by(|a, b| {
                            let an = a["name"].as_str().unwrap_or("").to_ascii_lowercase();
                            let bn = b["name"].as_str().unwrap_or("").to_ascii_lowercase();
                            an.cmp(&bn)
                        });
                        dirs.truncate(200);
                        Ok(json!({
                            "path": resolved.to_string_lossy().to_string(),
                            "parent": parent,
                            "dirs": dirs,
                        }))
                    })
                }),
            );
        }

        {
            let agents_for_history = Arc::clone(&agents);
            let snaps_for_history = Arc::clone(&snapshots);
            let agents_for_mode = Arc::clone(&agents);
            let snaps_for_mode = Arc::clone(&snapshots);
            let shell_mod = ShellModule::new(Arc::clone(&shell), Arc::clone(&notify))
                .with_conversation_selector(Arc::new(move |cid| {
                    let mut ag = agents_for_history.lock().unwrap();
                    if ag.get(cid).is_some() {
                        ag.select_session_with_scope(Some(cid), None, None, None);
                        ag.sync_snapshot(&mut snaps_for_history.lock().unwrap());
                    }
                }))
                .with_mode_change_handler(Arc::new(move |mode| {
                    if let Some(scope) = ewe_core::agent::SessionScope::parse(mode) {
                        let mut ag = agents_for_mode.lock().unwrap();
                        ag.sync_workbench_scope(scope);
                        ag.sync_snapshot(&mut snaps_for_mode.lock().unwrap());
                    }
                }));
            registry.register_module(&shell_mod);
        }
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
        registry.register_module(&TerminalModule::new(
            Arc::clone(&terminals),
            Arc::clone(&snapshots),
            bridge.clone(),
            Arc::clone(&notify),
        ));
        registry.register_module(&ewe_core::git::GitModule::new(
            data_dir.clone(),
            bridge.clone(),
        ));
        registry.register_module(&ewe_core::artifacts::ArtifactModule::new(
            data_dir.clone(),
            Arc::clone(&agents),
            Arc::clone(&snapshots),
            Arc::clone(&notify),
        ));
        let (orchestrator, orchestrator_listener) = OrchestratorEndpoint::bind_sync(
            state_dir.clone(),
            Arc::clone(&agents),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            Arc::clone(&active_agent_streams),
            bridge.clone(),
            Some(Arc::clone(&model_families)),
            Some(Arc::clone(&model_catalog)),
            Some(Arc::clone(&trust)),
            Arc::clone(&notify),
        )?;
        let orchestrator_listener = Arc::new(Mutex::new(Some(orchestrator_listener)));

        registry.register_module(
            &AgentModule::new_with_streams(
                Arc::clone(&agents),
                Arc::clone(&projects),
                Arc::clone(&bots),
                Arc::clone(&snapshots),
                bridge.clone(),
                Arc::clone(&active_agent_streams),
                Arc::clone(&notify),
            )
            .with_session_streams(session_agent_streams.clone())
            .with_memory(Arc::clone(&memory))
            .with_model_families(
                Arc::clone(&model_families),
                Arc::clone(&model_catalog),
                Arc::clone(&trust),
            )
            .with_orchestrator(Arc::clone(&orchestrator))
            .with_attachments_root(state_dir.join("attachments"))
            .with_skills(Arc::clone(&skills))
            .with_command_context(config_dir.clone(), dev_defaults),
        );
        registry.register_module(
            &CommandModule::new(
                Arc::clone(&agents),
                Arc::clone(&projects),
                Arc::clone(&bots),
                Arc::clone(&agent_profiles),
                Arc::clone(&command_catalog),
                Some(Arc::clone(&trust)),
                bridge.clone(),
                config_dir.clone(),
                dev_defaults,
            )
            .with_skills(Arc::clone(&skills)),
        );
        registry.register_module(&SkillModule::new(
            Arc::clone(&skills),
            Arc::clone(&projects),
            Some(Arc::clone(&trust)),
            bridge.clone(),
            Arc::clone(&snapshots),
            Arc::clone(&notify),
        ));
        {
            let notify_cb = Arc::clone(&notify);
            registry.register_module(&ModelFamilyModule::new(
                Arc::clone(&model_families),
                Arc::clone(&model_catalog),
                Arc::clone(&bots),
                Arc::clone(&projects),
                Arc::clone(&trust),
                Arc::clone(&snapshots),
                notify_cb,
            ));
        }
        {
            let conn_for_tasks = Arc::clone(&connection);
            registry.register_module(&TaskModule::new(
                Arc::clone(&tasks),
                Arc::clone(&snapshots),
                Arc::new(move || conn_for_tasks.lock().unwrap().worker_version.clone()),
                Arc::clone(&notify),
            ));
        }
        registry.register_module(&MemoryModule::new(
            Arc::clone(&memory),
            Arc::clone(&snapshots),
            Arc::clone(&notify),
        ));

        // 首次启动时同步一次 WorkspaceContextSnapshot 到 ShellEngine
        ewe_platform::context::sync_workspace_context(&shell, &agents, &bots);

        // 升级嵌入式 Worker 前确保无活跃 Turn，防止热更打断运行中的会话
        #[cfg(feature = "bridge-sheepcote")]
        if let Some(sc) = &sheepcote {
            let client = Arc::clone(sc);
            let agents_guard = Arc::clone(&agents);
            let active_streams_guard = Arc::clone(&active_agent_streams);
            registry.register_method(
                host_methods::CONNECTION_WORKER_UPDATE,
                Arc::new(move |_| {
                    let client = Arc::clone(&client);
                    let agents_guard = Arc::clone(&agents_guard);
                    let active_streams_guard = Arc::clone(&active_streams_guard);
                    Box::pin(async move {
                        let has_active_stream = !active_streams_guard.lock().unwrap().is_empty();
                        let has_active_turn = agents_guard.lock().unwrap().list().iter().any(|c| {
                            matches!(
                                c.turn_state,
                                Some(
                                    AgentTurnState::Running | AgentTurnState::WaitingPermission
                                )
                            )
                        });
                        if has_active_stream || has_active_turn {
                            anyhow::bail!(
                                "存在活跃中的 Agent 回合，请先保存任务检查点并结束当前 Turn 后再更新 Worker"
                            );
                        }
                        let generation = client.update_embedded_worker().await?;
                        Ok(json!({ "ok": true, "generation": generation }))
                    })
                }),
            );
        }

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
            trust,
            tasks,
            memory,
            model_families,
            model_catalog,
            skills,
            terminals,
            agents,
            orchestrator,
            orchestrator_listener,
            config_watcher: Arc::new(Mutex::new(None)),
            shutdown_requested: Arc::new(AtomicBool::new(false)),
            active_agent_streams,
            session_agent_streams,
            connection,
            agent_profiles,
            bridge,
            #[cfg(feature = "bridge-sheepcote")]
            sheepcote,
            registry: Arc::new(registry),
            shipped_dir,
            paths,
            config_dir,
            data_dir,
            state_dir,
            cache_dir,
            user_mods_dir,
            user_extensions_dir,
            extension_approvals,
            state_tx,
        })
    }

    /// 通知桌面端与所有已连接的 Web 客户端刷新状态
    pub fn notify_state_changed(&self) {
        ewe_platform::context::sync_workspace_context(&self.shell, &self.agents, &self.bots);
        let _ = self.state_tx.send(());
    }

    /// ewe 只关闭客户端连接并刷盘会话状态，后台服务由 Sheepcote Supervisor 管理。
    pub fn shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::Release);
        if let Some(mut watcher) = self.config_watcher.lock().unwrap().take() {
            watcher.stop();
        }
        #[cfg(feature = "bridge-sheepcote")]
        if let Some(sc) = &self.sheepcote {
            sc.shutdown();
        }
        // 流消费任务每 500ms 才异步检查点落盘一次，退出前同步落盘以保留最新 projected_seq。
        self.agents.lock().unwrap().save_to_disk();
    }

    /// 导出供 `ewe-platform`（macOS / Windows / Web 宿主）使用的平台上下文
    pub fn platform_context(&self) -> ewe_platform::context::PlatformContext {
        ewe_platform::context::PlatformContext {
            shell: Arc::clone(&self.shell),
            snapshots: Arc::clone(&self.snapshots),
            command_router: Arc::clone(&self.command_router),
            projects: Arc::clone(&self.projects),
            bots: Arc::clone(&self.bots),
            trust: Arc::clone(&self.trust),
            terminals: Arc::clone(&self.terminals),
            agents: Arc::clone(&self.agents),
            connection: Arc::clone(&self.connection),
            agent_profiles: Arc::clone(&self.agent_profiles),
            registry: Arc::clone(&self.registry),
            paths: self.paths.clone(),
            dev_defaults: self.shell.lock().unwrap().read_only_config,
            shipped_dir: self.shipped_dir.clone(),
            config_dir: self.config_dir.clone(),
            data_dir: self.data_dir.clone(),
            state_dir: self.state_dir.clone(),
            cache_dir: self.cache_dir.clone(),
            user_mods_dir: self.user_mods_dir.clone(),
            user_extensions_dir: self.user_extensions_dir.clone(),
            extension_approvals: Arc::clone(&self.extension_approvals),
            state_tx: self.state_tx.clone(),
        }
    }

    /// 在 Tokio 运行时内启动桥接连接、事件投影与 `config_dir` 配置文件热监听循环：
    /// 1. 监听 `config_dir`（`layouts/`、`themes/`、`settings.json`、`keys.json`）变更自动热重载；
    /// 2. 每次连接受管 Worker 或 Cloud 后同步存量终端、Agent Profile 与运行中 Turn；
    /// 3. 将 `DomainEvent` 实时同步到 `ewe-core` 领域状态与 `LiveSnapshotStore`。
    pub fn spawn_bridge_projector(&self) {
        if let Some(std_listener) = self.orchestrator_listener.lock().unwrap().take()
            && let Err(err) = self.orchestrator.spawn_listener(std_listener)
        {
            log::error!("[orchestrator] 启动常开编排端点失败: {err}");
        }
        // 启动 config_dir 配置文件热重载监听（layouts / themes / settings / keys）；
        // 通过 ConfigWatcherHandle 在 shutdown()/Drop 时显式停机并释放 OS 线程与监听句柄。
        if !self.shutdown_requested.load(Ordering::Acquire) {
            let mut watcher_slot = self.config_watcher.lock().unwrap();
            if watcher_slot.is_none() {
                let config_dir = self.config_dir.clone();
                let shell = Arc::clone(&self.shell);
                let model_families = Arc::clone(&self.model_families);
                let model_catalog = Arc::clone(&self.model_catalog);
                let bots = Arc::clone(&self.bots);
                let trust = Arc::clone(&self.trust);
                let snapshots = Arc::clone(&self.snapshots);
                let state_tx = self.state_tx.clone();
                let (tx, rx) =
                    std::sync::mpsc::channel::<ewe_shell::watcher::ConfigWatchMessage>();
                let stop_tx = tx.clone();
                if let Ok(join) = std::thread::Builder::new()
                    .name("ewe-config-watcher".to_string())
                    .spawn(move || {
                        use ewe_shell::watcher::ConfigWatchMessage;
                        let _watcher =
                            match ewe_shell::watcher::start_config_watcher_messages(&config_dir, tx)
                            {
                                Ok(w) => w,
                                Err(err) => {
                                    log::warn!("[config-watcher] 启动 config_dir 监听失败: {err}");
                                    return;
                                }
                            };
                        while let Ok(msg) = rx.recv() {
                            let mut paths = match msg {
                                ConfigWatchMessage::Shutdown => break,
                                ConfigWatchMessage::Changed(p) => p,
                            };
                            let debounce_deadline = std::time::Instant::now()
                                + std::time::Duration::from_millis(150);
                            let mut shutting_down = false;
                            loop {
                                let Some(remaining) = debounce_deadline
                                    .checked_duration_since(std::time::Instant::now())
                                else {
                                    break;
                                };
                                match rx.recv_timeout(remaining) {
                                    Ok(ConfigWatchMessage::Shutdown) => {
                                        shutting_down = true;
                                        break;
                                    }
                                    Ok(ConfigWatchMessage::Changed(more)) => paths.extend(more),
                                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                        shutting_down = true;
                                        break;
                                    }
                                }
                            }
                            if shutting_down {
                                break;
                            }
                            let mut changed = false;
                            let mut settings_touched = false;
                            {
                                let mut guard = shell.lock().unwrap();
                                for p in &paths {
                                    if p.file_name().and_then(|s| s.to_str())
                                        == Some("settings.json")
                                    {
                                        settings_touched = true;
                                    }
                                    if guard.reload_config_path(p) {
                                        log::info!(
                                            "[config-watcher] 已热重载配置: {}",
                                            p.display()
                                        );
                                        changed = true;
                                    }
                                }
                            }
                            if settings_touched {
                                model_families.lock().unwrap().force_reload();
                                publish_model_families_snapshot(
                                    &model_families,
                                    &model_catalog,
                                    &bots,
                                    &trust,
                                    &snapshots,
                                );
                                changed = true;
                            }
                            if changed {
                                let _ = state_tx.send(());
                            }
                        }
                    })
                {
                    *watcher_slot = Some(ConfigWatcherHandle {
                        stop_tx,
                        join: Some(join),
                    });
                }
            }
        }

        let reconciling = Arc::new(AtomicBool::new(false));
        #[cfg(feature = "bridge-sheepcote")]
        if let Some(sc) = &self.sheepcote {
            let terminals = Arc::clone(&self.terminals);
            let agents = Arc::clone(&self.agents);
            let orchestrator = Arc::clone(&self.orchestrator);
            let tasks = Arc::clone(&self.tasks);
            let active_streams = Arc::clone(&self.active_agent_streams);
            let session_streams = self.session_agent_streams.clone();
            let bridge_for_session = self.bridge.clone();
            let profiles = Arc::clone(&self.agent_profiles);
            let connection = Arc::clone(&self.connection);
            let model_families_ready = Arc::clone(&self.model_families);
            let model_catalog_ready = Arc::clone(&self.model_catalog);
            let bots_ready = Arc::clone(&self.bots);
            let trust_ready = Arc::clone(&self.trust);
            let snapshots = Arc::clone(&self.snapshots);
            let state_tx = self.state_tx.clone();
            let reconciling_flag = Arc::clone(&reconciling);
            let notify: Arc<dyn Fn() + Send + Sync> = {
                let tx = state_tx.clone();
                Arc::new(move || {
                    let _ = tx.send(());
                })
            };

            let mut ready = sc.subscribe_ready();
            sc.start(None);
            let sc = Arc::downgrade(sc);
            tokio::spawn(async move {
                while ready.changed().await.is_ok() {
                    let Some(sc) = sc.upgrade() else { break };
                    reconciling_flag.store(true, Ordering::Release);
                    // 1) 更新连接状态快照
                    let snap = ConnectionSnapshot {
                        mode: sc.mode(),
                        connection_mode: sc.connection_mode(),
                        cloud_url: sc.cloud_url(),
                        endpoint: sc.endpoint(),
                        machine_id: sc.machine_id(),
                        worker_version: sc.worker_version(),
                        worker_update_available: sc.worker_update_available(),
                    };
                    *connection.lock().unwrap() = snap.clone();
                    snapshots
                        .lock()
                        .unwrap()
                        .publish(topics::CONNECTION, json!(snap));
                    if snap.connection_mode == Some(ResolvedConnectionMode::ManagedExternal) {
                        log::info!(
                            "[orchestrator] 检测到外部自管 Sheepcote Worker：如需编排 Thread/Subagent，请确认 worker.toml 已放行 allowed_session_mcp_names=[\"ewe-orchestrator\"] 与 allowed_exec_prefixes=[\"ewe\", \"orchestrator\", \"mcp\"]"
                        );
                    }

                    // 2) 拉取独立 Worker 中存活的终端列表（误关重开后自动恢复）
                    if let Ok(term_res) = sc.rpc_call("terminal.list", json!({})).await {
                        if let Some(items) = term_res.get("items").and_then(Value::as_array) {
                            let parsed: Vec<TerminalSession> = items
                                .iter()
                                .filter_map(|it| {
                                    let id = it.get("terminal_id").and_then(Value::as_str)?;
                                    let mid = it
                                        .get("machine_id")
                                        .and_then(Value::as_str)
                                        .map(str::to_string)
                                        .or_else(|| sc.machine_id())
                                        .unwrap_or_default();
                                    let status = it
                                        .get("status")
                                        .and_then(|s| {
                                            serde_json::from_value::<TerminalStatus>(s.clone()).ok()
                                        })
                                        .unwrap_or(TerminalStatus::Idle);
                                    let turn = it.get("turn").and_then(Value::as_u64).unwrap_or(0);
                                    Some(TerminalSession {
                                        id: id.to_string(),
                                        machine_id: mid,
                                        title: String::new(),
                                        status,
                                        turn,
                                        channel: None,
                                    })
                                })
                                .collect();
                            let mut mgr = terminals.lock().unwrap();
                            mgr.replace_from_list(parsed);
                            mgr.sync_snapshot(&mut snapshots.lock().unwrap());
                        }
                    }

                    // 3) 拉取自动发现的本机 ACP Agent 清单
                    if let Ok(prof_res) = sc.rpc_call("agent.profile_list", json!({})).await {
                        {
                            let mut cat = model_catalog_ready.lock().unwrap();
                            cat.set_local_machine_id(sc.machine_id());
                            cat.ingest_profile_list(None, &prof_res);
                        }
                        *profiles.lock().unwrap() = prof_res.clone();
                        snapshots
                            .lock()
                            .unwrap()
                            .publish(topics::AGENT_PROFILES, prof_res);
                        publish_model_families_snapshot(
                            &model_families_ready,
                            &model_catalog_ready,
                            &bots_ready,
                            &trust_ready,
                            &snapshots,
                        );
                    }

                    // turn_attach 是单订阅者接管，只恢复本客户端已知的会话，不抢其他客户端的流。
                    let mut cursor = None::<String>;
                    let mut seen_cursors = HashSet::new();
                    let mut seen_backend_sessions: HashSet<String> = HashSet::new();
                    let mut session_list_complete = true;
                    loop {
                        let page = match sc
                            .rpc_call("agent.session_list", json!({"cursor": cursor}))
                            .await
                        {
                            Ok(page) => page,
                            Err(err) => {
                                log::warn!("[bridge] 无法核对 Agent 会话: {err}");
                                session_list_complete = false;
                                break;
                            }
                        };
                        let Some(items) = page["items"].as_array() else {
                            session_list_complete = false;
                            break;
                        };
                        for item in items {
                            let Some(sid) = item["session_id"].as_str() else {
                                session_list_complete = false;
                                continue;
                            };
                            seen_backend_sessions.insert(sid.to_owned());
                            let route = agents
                                .lock()
                                .unwrap()
                                .find_route_by_backend_session_id(sid);
                            match route {
                                Some(BackendSessionRoute::Subagent {
                                    conversation_id: parent_cid,
                                    run_id,
                                }) => {
                                    let sub_target = {
                                        let manager = agents.lock().unwrap();
                                        manager.get_subagent_run(&parent_cid, &run_id).and_then(|r| {
                                            let is_active = r.is_active();
                                            let SubagentCarrier::Hosted {
                                                active_turn_id,
                                                projected_seq,
                                                active_channel,
                                                ..
                                            } = r.carrier
                                            else {
                                                return None;
                                            };
                                            if active_channel.is_some() {
                                                return None;
                                            }
                                            let tid = item["active_turn_id"]
                                                .as_str()
                                                .map(str::to_string)
                                                .or(active_turn_id.filter(|_| is_active))?;
                                            Some((tid, projected_seq))
                                        })
                                    };
                                    if let Some((tid, after_seq)) = sub_target
                                        && let Ok(stream) = sc
                                            .open_stream_rpc(
                                                "agent.turn_attach",
                                                json!({ "session_id": sid, "turn_id": tid, "after_seq": after_seq }),
                                            )
                                            .await
                                    {
                                        spawn_subagent_stream_consumer(
                                            parent_cid,
                                            run_id,
                                            sid.to_owned(),
                                            tid,
                                            stream,
                                            bridge_for_session.clone(),
                                            Arc::clone(&agents),
                                            Arc::clone(&snapshots),
                                            Arc::clone(&active_streams),
                                            Some(Arc::clone(&orchestrator)),
                                            Arc::clone(&notify),
                                        );
                                    }
                                    continue;
                                }
                                Some(BackendSessionRoute::Thread {
                                    conversation_id: conv_id,
                                }) => {
                                    let (active_turn_target, need_session_attach) = {
                                        let manager = agents.lock().unwrap();
                                        let Some(conv) = manager.get(&conv_id) else {
                                            continue;
                                        };
                                        let need_session_attach = !session_streams
                                            .is_attached(&conv_id)
                                            && (manager.has_active_embedded_subagents(&conv_id)
                                                || item["active_turn_id"].as_str().is_some());
                                        if active_streams.lock().unwrap().contains_key(&conv_id) {
                                            (None, need_session_attach)
                                        } else {
                                            let pending = matches!(
                                                conv.turn_state,
                                                Some(
                                                    AgentTurnState::Running
                                                        | AgentTurnState::WaitingPermission
                                                )
                                            );
                                            let target = item["active_turn_id"]
                                                .as_str()
                                                .or_else(|| {
                                                    conv.active_turn_id.as_deref().filter(|_| pending)
                                                })
                                                .map(|tid| {
                                                    let seq = manager.after_seq(&conv_id, tid);
                                                    (tid.to_owned(), seq)
                                                });
                                            (target, need_session_attach)
                                        }
                                    };
                                    if need_session_attach
                                        && let Some(ref br) = bridge_for_session
                                    {
                                        let cid = conv_id.clone();
                                        let br_clone = Arc::clone(br);
                                        let mgr = Arc::clone(&agents);
                                        let snaps = Arc::clone(&snapshots);
                                        let sstreams = session_streams.clone();
                                        let notify_clone = Arc::clone(&notify);
                                        tokio::spawn(async move {
                                            let _ = ensure_session_stream(
                                                cid,
                                                br_clone,
                                                mgr,
                                                snaps,
                                                sstreams,
                                                notify_clone,
                                            )
                                            .await;
                                        });
                                    }
                                    let Some((tid, after_seq)) = active_turn_target else {
                                        continue;
                                    };
                                    let params = json!({"session_id": sid, "turn_id": tid, "after_seq": after_seq});
                                    match sc.open_stream_rpc("agent.turn_attach", params).await {
                                        Ok(stream) => {
                                            spawn_turn_stream_consumer_with_session_streams(
                                                conv_id,
                                                tid,
                                                stream,
                                                bridge_for_session.clone(),
                                                Arc::clone(&agents),
                                                Arc::clone(&snapshots),
                                                Arc::clone(&active_streams),
                                                Some(session_streams.clone()),
                                                Some(Arc::clone(&orchestrator)),
                                                Arc::clone(&notify),
                                            )
                                        }
                                        Err(err) => {
                                            log::warn!("[bridge] 无法续接 Turn {tid}: {err}");
                                            let interrupted = sc
                                                .rpc_call("agent.turn_get", json!({"session_id": sid, "turn_id": tid}))
                                                .await
                                                .is_ok_and(|turn| {
                                                    turn["session_id"] == sid && turn["turn_id"] == tid
                                                        && turn["interrupted"] == true
                                                });
                                            let mut manager = agents.lock().unwrap();
                                            if manager.get(&conv_id).is_some_and(|c| {
                                                c.backend_session_id.as_deref() == Some(sid)
                                                    && c.active_turn_id.as_deref() == Some(&tid)
                                                    && c.active_channel.is_none()
                                                    && matches!(c.turn_state, Some(AgentTurnState::Running | AgentTurnState::WaitingPermission))
                                            }) {
                                                // Losing an output stream alone does not end a Turn.
                                                let notice = if interrupted {
                                                    manager.converge_all_embedded_subagents(
                                                        &conv_id,
                                                        AgentTurnState::Unknown,
                                                    );
                                                    manager.set_turn_state(&conv_id, AgentTurnState::Unknown);
                                                    "Worker 报告上次回合中断，结果待核对，请确认实际文件后再继续。"
                                                } else {
                                                    "无法续接上次回合的输出，执行状态尚未核实。"
                                                };
                                                manager.push_system_notice(
                                                    &conv_id,
                                                    Some(&tid),
                                                    SystemNoticeLevel::Warning,
                                                    notice,
                                                );
                                                manager
                                                    .sync_snapshot(&mut snapshots.lock().unwrap());
                                            }
                                        }
                                    }
                                }
                                None => continue,
                            }
                        }
                        let Some(next) = page["next_cursor"].as_str() else {
                            session_list_complete &= page["next_cursor"].is_null();
                            break;
                        };
                        if next.is_empty() || !seen_cursors.insert(next.to_owned()) {
                            session_list_complete = false;
                            break;
                        }
                        cursor = Some(next.to_owned());
                    }
                    // 若 Worker 重启/崩溃导致原后端会话彻底消失，将本地仍停留在 Running/WaitingPermission 的会话标记为 Unknown（结果待核对）。
                    if session_list_complete {
                        let mut manager = agents.lock().unwrap();
                        let orphaned: Vec<(String, Option<String>)> = manager
                            .list()
                            .into_iter()
                            .filter(|c| {
                                matches!(
                                    c.turn_state,
                                    Some(
                                        AgentTurnState::Running | AgentTurnState::WaitingPermission
                                    )
                                ) && c.active_channel.is_none()
                                    && c.backend_session_id
                                        .as_deref()
                                        .is_some_and(|sid| !seen_backend_sessions.contains(sid))
                            })
                            .map(|c| (c.id, c.active_turn_id))
                            .collect();
                        let mut changed = !orphaned.is_empty();
                        for (conv_id, tid) in orphaned {
                            manager.converge_all_embedded_subagents(
                                &conv_id,
                                AgentTurnState::Unknown,
                            );
                            manager.push_system_notice(
                                &conv_id,
                                tid.as_deref(),
                                SystemNoticeLevel::Warning,
                                "后台 Worker 会话已失效（可能发生崩溃或重启），上次回合结果待核对，请确认实际文件后再继续。",
                            );
                            manager.set_turn_state(&conv_id, AgentTurnState::Unknown);
                        }
                        if manager.reconcile_orphaned_subagents_after_bridge(&seen_backend_sessions)
                        {
                            changed = true;
                        }
                        if changed {
                            manager.sync_snapshot(&mut snapshots.lock().unwrap());
                        }
                    }
                    // 对账完成后，检查所有处于 Idle 待命等待 Subagent 的父 Thread：若离线期间全部终态，自动唤醒。
                    let pending_resumes = {
                        let mut manager = agents.lock().unwrap();
                        let awaiting_ids: Vec<String> = manager
                            .list()
                            .into_iter()
                            .filter(|c| {
                                c.turn_state == Some(AgentTurnState::Idle)
                                    && c.awaiting_subagents_resume
                            })
                            .map(|c| c.id)
                            .collect();
                        let mut plans = Vec::new();
                        let mut any_changed = false;
                        for pid in awaiting_ids {
                            let (plan, changed) =
                                manager.claim_idle_parent_auto_resume_for_parent(&pid);
                            if changed {
                                any_changed = true;
                            }
                            if let Some(p) = plan {
                                plans.push(p);
                            }
                        }
                        if any_changed {
                            manager.sync_snapshot(&mut snapshots.lock().unwrap());
                        }
                        plans
                    };
                    for plan in pending_resumes {
                        let br: Arc<dyn Bridge> = sc.clone();
                        let mgr = Arc::clone(&agents);
                        let snaps = Arc::clone(&snapshots);
                        let streams = Arc::clone(&active_streams);
                        let orch = Some(Arc::clone(&orchestrator));
                        let on_changed = Arc::clone(&notify);
                        tokio::spawn(async move {
                            execute_idle_parent_auto_resume(
                                plan, br, mgr, snaps, streams, orch, on_changed,
                            )
                            .await;
                        });
                    }
                    // 5) P3：对账完成后在 spawn_blocking 中刷新未完成任务检查点的只读现实审计（绝不在 snapshots 锁内跑磁盘/git）
                    let _ = refresh_tasks_snapshot(
                        Arc::clone(&tasks),
                        snap.worker_version.clone(),
                        Arc::clone(&snapshots),
                    )
                    .await;
                    reconciling_flag.store(false, Ordering::Release);
                    let _ = state_tx.send(());
                }
            });
        }

        let Some(bridge) = &self.bridge else {
            return;
        };
        let mut rx = bridge.subscribe_events();
        let bridge_ref = Arc::downgrade(bridge);
        let terminals = Arc::clone(&self.terminals);
        let agents = Arc::clone(&self.agents);
        let orchestrator = Arc::clone(&self.orchestrator);
        let active_streams = Arc::clone(&self.active_agent_streams);
        let connection = Arc::clone(&self.connection);
        let profiles = Arc::clone(&self.agent_profiles);
        let model_families_ev = Arc::clone(&self.model_families);
        let model_catalog_ev = Arc::clone(&self.model_catalog);
        let skills_ev = Arc::clone(&self.skills);
        let bots_ev = Arc::clone(&self.bots);
        let trust_ev = Arc::clone(&self.trust);
        let snapshots = Arc::clone(&self.snapshots);
        let state_tx = self.state_tx.clone();
        let notify: Arc<dyn Fn() + Send + Sync> = {
            let tx = state_tx.clone();
            Arc::new(move || {
                let _ = tx.send(());
            })
        };

        tokio::spawn(async move {
            loop {
                let ev = match rx.recv().await {
                    Ok(ev) => ev,
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        log::warn!("[bridge] 事件接收滞后，跳过 {n} 条事件");
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                };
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
                    DomainEvent::TerminalExited { terminal_id, .. } => {
                        let mut mgr = terminals.lock().unwrap();
                        mgr.remove(&terminal_id);
                        mgr.sync_snapshot(&mut snapshots.lock().unwrap());
                        let _ = state_tx.send(());
                    }
                    ev @ (DomainEvent::AgentSessionChanged { .. }
                    | DomainEvent::AgentTurnUpdated { .. }) => {
                        if reconciling.load(Ordering::Acquire) {
                            continue;
                        }
                        let _ = ewe_core::agent::handle_hosted_domain_event(
                            &ev,
                            bridge_ref.upgrade(),
                            &agents,
                            &snapshots,
                            &active_streams,
                            Some(&orchestrator),
                            &notify,
                        );
                    }
                    DomainEvent::ConnectionStateChanged { mode, cloud_url } => {
                        let Some(bridge_ref) = bridge_ref.upgrade() else {
                            break;
                        };
                        log::info!(
                            "[bridge-projector] 连接模式变更: {:?} (cloud={:?})",
                            mode,
                            cloud_url
                        );
                        let snap = ConnectionSnapshot {
                            mode,
                            connection_mode: bridge_ref.connection_mode(),
                            cloud_url,
                            endpoint: bridge_ref.endpoint(),
                            machine_id: bridge_ref.machine_id(),
                            worker_version: bridge_ref.worker_version(),
                            worker_update_available: bridge_ref.worker_update_available(),
                        };
                        *connection.lock().unwrap() = snap.clone();
                        snapshots
                            .lock()
                            .unwrap()
                            .publish(topics::CONNECTION, json!(snap));
                        let _ = state_tx.send(());
                    }
                    DomainEvent::AgentProfilesChanged {
                        machine_id,
                        profiles: next_profiles,
                    } => {
                        log::info!("[bridge-projector] 收到设备 {machine_id} Agent 能力清单更新");
                        let val = json!({
                            "machine_id": machine_id,
                            "items": next_profiles,
                        });
                        model_catalog_ev
                            .lock()
                            .unwrap()
                            .ingest_profile_list(Some(&machine_id), &val);
                        *profiles.lock().unwrap() = val.clone();
                        snapshots
                            .lock()
                            .unwrap()
                            .publish(topics::AGENT_PROFILES, val);
                        publish_model_families_snapshot(
                            &model_families_ev,
                            &model_catalog_ev,
                            &bots_ev,
                            &trust_ev,
                            &snapshots,
                        );
                        let _ = state_tx.send(());
                    }
                    DomainEvent::StoreUpdated { key, .. } => {
                        log::debug!("[bridge-projector] 收到远端 Store 更新: {key}");
                        if (key.starts_with(HUB_SKILLS_NAMESPACE) || key.contains(":skills/"))
                            && let Some(br) = bridge_ref.upgrade()
                        {
                            let skills_bg = Arc::clone(&skills_ev);
                            let trust_bg = Arc::clone(&trust_ev);
                            let snaps_bg = Arc::clone(&snapshots);
                            let tx_bg = state_tx.clone();
                            tokio::spawn(async move {
                                match sync_skills_from_hub(&br, &skills_bg).await {
                                    Ok(count) => {
                                        log::info!(
                                            "[bridge-projector] Hub Skills 增量同步完成（{count} 项）"
                                        );
                                        SkillModule::publish_snapshot(
                                            &skills_bg,
                                            Some(&trust_bg),
                                            &snaps_bg,
                                        );
                                        let _ = tx_bg.send(());
                                    }
                                    Err(err) => {
                                        log::warn!("[bridge-projector] Hub Skills 同步失败: {err}");
                                    }
                                }
                            });
                        }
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

fn publish_model_families_snapshot(
    model_families: &Mutex<ModelFamilyStore>,
    model_catalog: &Mutex<ModelCatalogStore>,
    bots: &Mutex<BotStore>,
    trust: &Mutex<ProjectTrustStore>,
    snapshots: &Mutex<LiveSnapshotStore>,
) {
    let cat = model_catalog.lock().unwrap();
    let b = bots.lock().unwrap();
    let t = trust.lock().unwrap();
    let mut mf = model_families.lock().unwrap();
    let items = mf.list_options(None, None, None, None, false, Some(&t), &cat, &b);
    let payload = json!({
        "items": items,
        "devDefaults": mf.is_dev_defaults(),
        "settingsPath": mf.user_settings_path().display().to_string(),
    });
    drop(mf);
    drop(t);
    drop(b);
    drop(cat);
    snapshots
        .lock()
        .unwrap()
        .publish(topics::MODEL_FAMILIES, payload);
}

fn ensure_outside_defaults_root(root: &Path, path: &Path, label: &str) -> Result<()> {
    let abs = std::path::absolute(path)?;
    let existing = abs
        .ancestors()
        .find(|p| p.exists())
        .ok_or_else(|| anyhow::anyhow!("{label} 路径无效"))?;
    anyhow::ensure!(
        !existing.canonicalize()?.starts_with(root),
        "{label} 不能位于 defaults 源码树中"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn config_watcher_stops_on_shutdown_and_releases_shared_state() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let paths = EwePaths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
        };
        let defaults_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("defaults");

        let ctx = AppContext::init_with_options(&defaults_dir, paths, None, None, true).unwrap();
        let shell_before = Arc::strong_count(&ctx.shell);
        let agents_before = Arc::strong_count(&ctx.agents);

        ctx.spawn_bridge_projector();
        assert!(ctx.config_watcher.lock().unwrap().is_some());
        // config-watcher 持有 shell，但不再持有未使用的 agents 引用
        assert_eq!(Arc::strong_count(&ctx.shell), shell_before + 1);
        assert_eq!(Arc::strong_count(&ctx.agents), agents_before);

        // 重复调用 spawn_bridge_projector 不会泄漏第二个 watcher 线程
        ctx.spawn_bridge_projector();
        assert_eq!(Arc::strong_count(&ctx.shell), shell_before + 1);

        // shutdown 必须同步停掉 ewe-config-watcher 并释放其持有的所有 Arc
        ctx.shutdown();
        assert!(ctx.config_watcher.lock().unwrap().is_none());
        assert_eq!(Arc::strong_count(&ctx.shell), shell_before);
    }
}
