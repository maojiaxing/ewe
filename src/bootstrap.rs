//! 桌面端与 Web 端共享的宿主启动引导上下文：
//! - 执行 `ewe-shell` 的 `installed.json` 指纹同步与 `frame/` 强制重建
//! - 初始化唯一共享的 `ShellEngine`、`LiveSnapshotStore` 与 `ewe-core` 业务域（Projects / Bots / Agent / Terminal）
//! - 装配统一的 `HostRegistry`（注册 `ShellModule`、业务域模块与可选的 `ewe-bridges` 适配器）

use anyhow::Result;
#[cfg(feature = "bridge-sheepcote")]
use ewe_core::{
    agent::spawn_turn_stream_consumer,
    bridge::TerminalStatus,
    terminal::TerminalSession,
};
use ewe_core::{
    agent::{ActiveStreamMap, AgentManager, AgentModule},
    bot::{BotModule, BotStore},
    bridge::{Bridge, BridgeMode, ConnectionSnapshot, DomainEvent},
    copy_store::CopyCommandRouter,
    host::{HostRegistry, host_methods},
    project::{ProjectModule, ProjectStore},
    snapshot::{LiveSnapshotStore, topics},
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
use serde_json::{Value, json};
use std::collections::HashMap;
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
    pub active_agent_streams: ActiveStreamMap,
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
    pub user_frame_dir: PathBuf,
    /// 桌面端与 Web 端共享的状态变更通知广播
    pub state_tx: broadcast::Sender<()>,
}

impl AppContext {
    pub fn init(
        shipped_dir: impl AsRef<Path>,
        paths: EwePaths,
        cloud_url: Option<String>,
        worker_state_dir: Option<PathBuf>,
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
        let agents = Arc::new(Mutex::new(AgentManager::load_or_new(
            data_dir.join("conversations.json"),
        )));
        let active_agent_streams: ActiveStreamMap = Arc::new(Mutex::new(HashMap::new()));

        let (state_tx, _) = broadcast::channel(64);
        let notify: Arc<dyn Fn() + Send + Sync> = {
            let tx = state_tx.clone();
            Arc::new(move || {
                let _ = tx.send(());
            })
        };

        // 4. 挂载 Sheepcote 独立 Worker（LocalIpc）+ 可选 Cloud 双模桥接（ewe-bridges）
        let mut registry = HostRegistry::new();
        #[cfg(feature = "bridge-sheepcote")]
        let (bridge, sheepcote): (
            Option<Arc<dyn Bridge>>,
            Option<Arc<ewe_bridges::sheepcote::Sheepcote>>,
        ) = {
            let target_dir = worker_state_dir.as_deref().unwrap_or(&state_dir);
            let client =
                ewe_bridges::sheepcote::Sheepcote::new_local_ipc(target_dir, cloud_url.clone())?;
            let sheepcote_mod =
                ewe_bridges::sheepcote::SheepcoteModule::new(Arc::clone(&client));
            registry.register_module(&sheepcote_mod);
            if ewe_bridges::sheepcote::is_worker_scoped_to_parent() {
                log::info!(
                    "[bridge] 已装配 Sheepcote 客户端（非 release 调试模式：LocalIpc Worker 随宿主窗口/进程一起销毁，machine_id={}）",
                    client.machine_id()
                );
            } else {
                log::info!(
                    "[bridge] 已装配 Sheepcote 客户端（LocalIpc 独立 Worker 模式，machine_id={}）",
                    client.machine_id()
                );
            }
            (
                Some(Arc::clone(&client) as Arc<dyn Bridge>),
                Some(client),
            )
        };
        #[cfg(not(feature = "bridge-sheepcote"))]
        let bridge: Option<Arc<dyn Bridge>> = {
            let _ = worker_state_dir;
            if cloud_url.is_some() {
                log::warn!("当前构建未启用 `bridge-sheepcote` feature，已忽略 --cloud-url/--hub-url");
            }
            None
        };

        let init_conn = match &bridge {
            Some(br) => ConnectionSnapshot {
                mode: br.mode(),
                cloud_url: cloud_url.clone(),
                endpoint: br.endpoint(),
                machine_id: br.machine_id(),
            },
            None => ConnectionSnapshot {
                mode: BridgeMode::LocalOnly,
                cloud_url: None,
                endpoint: "standalone".to_string(),
                machine_id: None,
            },
        };
        let connection = Arc::new(Mutex::new(init_conn.clone()));
        let agent_profiles = Arc::new(Mutex::new(json!({ "items": [] })));
        {
            let mut snap_guard = snapshots.lock().unwrap();
            snap_guard.publish(topics::CONNECTION, json!(init_conn));
            snap_guard.publish(topics::AGENT_PROFILES, json!({ "items": [] }));
        }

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
        } else {
            let mut snap_guard = snapshots.lock().unwrap();
            agents.lock().unwrap().sync_snapshot(&mut snap_guard);
        }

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
            let on_changed = Arc::clone(&notify);
            registry.register_method(
                host_methods::AGENT_PROFILES_LIST,
                Arc::new(move |payload| {
                    let profiles = Arc::clone(&profiles);
                    let br = br.clone();
                    let snaps = Arc::clone(&snaps);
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
                                if machine.is_none() || machine == br.machine_id() {
                                    *profiles.lock().unwrap() = val.clone();
                                    snaps
                                        .lock()
                                        .unwrap()
                                        .publish(topics::AGENT_PROFILES, val.clone());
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
                        let local_id = br
                            .as_ref()
                            .and_then(|b| b.machine_id())
                            .unwrap_or_else(|| "local".to_string());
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
                                    "online": true,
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
                        let parent = resolved
                            .parent()
                            .map(|p| p.to_string_lossy().to_string());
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
        registry.register_module(&TerminalModule::new(
            Arc::clone(&terminals),
            Arc::clone(&snapshots),
            bridge.clone(),
            Arc::clone(&notify),
        ));
        registry.register_module(&AgentModule::new_with_streams(
            Arc::clone(&agents),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            bridge.clone(),
            Arc::clone(&active_agent_streams),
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
            active_agent_streams,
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
            user_frame_dir,
            state_tx,
        })
    }

    /// 通知桌面端与所有已连接的 Web 客户端刷新状态
    pub fn notify_state_changed(&self) {
        let _ = self.state_tx.send(());
    }

    /// 显式关闭桥接会话与非 release 模式下由当前宿主拉起的本地 Worker 进程。
    pub fn shutdown(&self) {
        #[cfg(feature = "bridge-sheepcote")]
        if let Some(sc) = &self.sheepcote {
            sc.shutdown();
        }
    }

    /// 导出供 `ewe-platform`（macOS / Windows / Web 宿主）使用的平台上下文
    pub fn platform_context(&self) -> ewe_platform::context::PlatformContext {
        ewe_platform::context::PlatformContext {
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
            paths: self.paths.clone(),
            config_dir: self.config_dir.clone(),
            data_dir: self.data_dir.clone(),
            state_dir: self.state_dir.clone(),
            cache_dir: self.cache_dir.clone(),
            user_mods_dir: self.user_mods_dir.clone(),
            user_frame_dir: self.user_frame_dir.clone(),
            state_tx: self.state_tx.clone(),
        }
    }

    /// 在 Tokio 运行时内启动桥接连接、事件投影与 `config_dir` 配置文件热监听循环：
    /// 1. 监听 `config_dir`（`layouts/`、`themes/`、`settings.json`、`keys.json`）变更自动热重载；
    /// 2. 附着或拉起本机独立 `ewe --internal-worker`，同步存量终端、Agent Profile 与运行中 Turn；
    /// 3. 将 `DomainEvent` 实时同步到 `ewe-core` 领域状态与 `LiveSnapshotStore`。
    pub fn spawn_bridge_projector(&self) {
        // 启动 config_dir 配置文件热重载监听（layouts / themes / settings / keys）
        {
            let config_dir = self.config_dir.clone();
            let shell = Arc::clone(&self.shell);
            let state_tx = self.state_tx.clone();
            std::thread::Builder::new()
                .name("ewe-config-watcher".to_string())
                .spawn(move || {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let _watcher = match ewe_shell::watcher::start_config_watcher(&config_dir, tx) {
                        Ok(w) => w,
                        Err(err) => {
                            log::warn!("[config-watcher] 启动 config_dir 监听失败: {err}");
                            return;
                        }
                    };
                    while let Ok(first) = rx.recv() {
                        let mut paths = first.paths;
                        std::thread::sleep(std::time::Duration::from_millis(150));
                        while let Ok(more) = rx.try_recv() {
                            paths.extend(more.paths);
                        }
                        let mut changed = false;
                        {
                            let mut guard = shell.lock().unwrap();
                            for p in paths {
                                if guard.reload_config_path(&p) {
                                    log::info!("[config-watcher] 已热重载配置: {}", p.display());
                                    changed = true;
                                }
                            }
                        }
                        if changed {
                            let _ = state_tx.send(());
                        }
                    }
                })
                .ok();
        }

        #[cfg(feature = "bridge-sheepcote")]
        if let Some(sc) = &self.sheepcote {
            let sc = Arc::clone(sc);
            let terminals = Arc::clone(&self.terminals);
            let agents = Arc::clone(&self.agents);
            let active_streams = Arc::clone(&self.active_agent_streams);
            let profiles = Arc::clone(&self.agent_profiles);
            let connection = Arc::clone(&self.connection);
            let snapshots = Arc::clone(&self.snapshots);
            let state_tx = self.state_tx.clone();
            let notify: Arc<dyn Fn() + Send + Sync> = {
                let tx = state_tx.clone();
                Arc::new(move || {
                    let _ = tx.send(());
                })
            };

            tokio::spawn(async move {
                if let Err(err) = sc.start_async(None).await {
                    log::error!("[bridge] 启动/附着独立 Sheepcote Worker 失败: {err}");
                    return;
                }

                // 1) 更新连接状态快照
                let snap = ConnectionSnapshot {
                    mode: sc.mode(),
                    cloud_url: sc.cloud_url(),
                    endpoint: sc.endpoint(),
                    machine_id: Some(sc.machine_id().to_string()),
                };
                *connection.lock().unwrap() = snap.clone();
                snapshots
                    .lock()
                    .unwrap()
                    .publish(topics::CONNECTION, json!(snap));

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
                                    .unwrap_or(sc.machine_id());
                                let status = it
                                    .get("status")
                                    .and_then(|s| serde_json::from_value::<TerminalStatus>(s.clone()).ok())
                                    .unwrap_or(TerminalStatus::Idle);
                                let turn = it.get("turn").and_then(Value::as_u64).unwrap_or(0);
                                Some(TerminalSession {
                                    id: id.to_string(),
                                    machine_id: mid.to_string(),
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
                    *profiles.lock().unwrap() = prof_res.clone();
                    snapshots
                        .lock()
                        .unwrap()
                        .publish(topics::AGENT_PROFILES, prof_res);
                }

                // 4) 对独立 Worker 中仍在运行的 Agent Turn 自动断点重连（agent.turn_attach）
                if let Ok(sess_res) = sc.rpc_call("agent.session_list", json!({})).await {
                    if let Some(items) = sess_res.get("items").and_then(Value::as_array) {
                        for item in items {
                            let Some(sid) = item.get("session_id").and_then(Value::as_str) else {
                                continue;
                            };
                            let Some(tid) = item.get("active_turn_id").and_then(Value::as_str) else {
                                continue;
                            };
                            let conv_id = agents
                                .lock()
                                .unwrap()
                                .find_by_backend_session_id(sid)
                                .unwrap_or_else(|| sid.to_string());
                            if let Ok(stream) = sc
                                .open_stream_rpc(
                                    "agent.turn_attach",
                                    json!({ "session_id": sid, "turn_id": tid }),
                                )
                                .await
                            {
                                log::info!(
                                    "[bridge] 已自动续接后台运行中的 Agent Turn: conv={conv_id} session={sid} turn={tid}"
                                );
                                spawn_turn_stream_consumer(
                                    conv_id,
                                    tid.to_string(),
                                    stream,
                                    Arc::clone(&agents),
                                    Arc::clone(&snapshots),
                                    Arc::clone(&active_streams),
                                    Arc::clone(&notify),
                                );
                            }
                        }
                    }
                }

                let _ = state_tx.send(());
            });
        }

        let Some(bridge) = &self.bridge else {
            return;
        };
        let mut rx = bridge.subscribe_events();
        let bridge_ref = Arc::clone(bridge);
        let terminals = Arc::clone(&self.terminals);
        let agents = Arc::clone(&self.agents);
        let connection = Arc::clone(&self.connection);
        let profiles = Arc::clone(&self.agent_profiles);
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
                    DomainEvent::TerminalExited { terminal_id, .. } => {
                        let mut mgr = terminals.lock().unwrap();
                        mgr.remove(&terminal_id);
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
                        let target_conv = mgr
                            .find_by_backend_session_id(&conversation_id)
                            .unwrap_or(conversation_id);
                        if let Some(chunk) = delta {
                            mgr.append_assistant_delta(&target_conv, &turn_id, &chunk);
                        }
                        mgr.set_turn_state(&target_conv, state);
                        mgr.sync_snapshot(&mut snapshots.lock().unwrap());
                        let _ = state_tx.send(());
                    }
                    DomainEvent::ConnectionStateChanged { mode, cloud_url } => {
                        log::info!(
                            "[bridge-projector] 连接模式变更: {:?} (cloud={:?})",
                            mode,
                            cloud_url
                        );
                        let snap = ConnectionSnapshot {
                            mode,
                            cloud_url,
                            endpoint: bridge_ref.endpoint(),
                            machine_id: bridge_ref.machine_id(),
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
                        *profiles.lock().unwrap() = val.clone();
                        snapshots
                            .lock()
                            .unwrap()
                            .publish(topics::AGENT_PROFILES, val);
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
