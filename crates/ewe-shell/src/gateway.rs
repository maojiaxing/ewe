//! 跨端统一 Mod 会话网关（`ModSessionGateway`）：
//! - 统一构造子 Mod 启动参数（`__ewe_theme` / `__ewe_theme_meta` + 透传 props）；
//! - 统一生成全量/脱敏初始状态与增量脏主题事件（同时支持 Desktop 按 Mod 脱敏推帧与 Web 顶层全量推帧）；
//! - 统一执行副本级 RPC 鉴权、脱敏投影、`v1.devtools.panel.get`（回调注入）、`v1.snapshot.read`、
//!   `v1.storage.{get,set,remove}`、`v1.command.next` 及 `HostRegistry` 路由转发。

use crate::devtools::HostCallOutcome;
use crate::engine::ShellEngine;
use crate::mods::sdk::{PARAM_THEME_COLORS, PARAM_THEME_META};
use anyhow::Result;
use ewe_core::{
    agent::AgentManager,
    bot::BotStore,
    bridge::ConnectionSnapshot,
    copy_store::{CopyCommandRouter, CopyId, CopyStorage},
    host::{
        HostRegistry, authorize_snapshot_topic, host_events, host_methods, is_host_method_allowed,
        project_agent_session_count, uses_redacted_agent_projection,
    },
    project::ProjectStore,
    snapshot::{LiveSnapshotStore, topics},
    terminal::TerminalManager,
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const MAX_COPY_STORAGES: usize = 128;

const SHELL_SNAPSHOT_TOPICS: &[&str] = &[
    topics::LAYOUT,
    topics::LAYOUT_OPTIONS,
    topics::THEME,
    topics::SETTINGS,
    topics::KEYS,
    topics::FOCUSED,
    topics::FRAME,
    topics::WORKSPACE_MODE,
    topics::WORKSPACE_PANELS,
    topics::WINDOW_CHROME,
];

/// 单个 WebSocket 连接的增量同步游标：
/// - 跟踪已发送的 `LiveSnapshotStore` 主题版本号与上次视口宽度，未变更的主题零锁、零序列化、零发帧；
/// - 对受视口影响或未走快照的主题按值去重，仅下发真正变更的脏事件。
#[derive(Debug, Default)]
pub struct WebEventCursor {
    initialized: bool,
    viewport_width: Option<f32>,
    seen_revs: HashMap<&'static str, u64>,
    last_sent: HashMap<&'static str, Value>,
}

fn push_if_changed(
    out: &mut Vec<(&'static str, Value)>,
    last_sent: &mut HashMap<&'static str, Value>,
    event_name: &'static str,
    value: Value,
) {
    if last_sent.get(event_name) != Some(&value) {
        last_sent.insert(event_name, value.clone());
        out.push((event_name, value));
    }
}

/// 可选的只读 DevTools 面板数据回调（由平台层注入，避免 `ewe-shell` 反向依赖 `ewe-devtools`）。
pub type DevToolsPanelProvider = Arc<dyn Fn() -> Value + Send + Sync>;

/// 与平台无关的宿主运行时共享句柄，供 `ModSessionGateway` 直接读写状态与派发 RPC。
#[derive(Clone)]
pub struct GatewayContext {
    pub shell: Arc<Mutex<ShellEngine>>,
    pub snapshots: Arc<Mutex<LiveSnapshotStore>>,
    pub command_router: Arc<Mutex<CopyCommandRouter>>,
    pub projects: Arc<Mutex<ProjectStore>>,
    pub bots: Arc<Mutex<BotStore>>,
    pub terminals: Arc<Mutex<TerminalManager>>,
    pub agents: Arc<Mutex<AgentManager>>,
    pub connection: Arc<Mutex<ConnectionSnapshot>>,
    pub agent_profiles: Arc<Mutex<Value>>,
    pub registry: Arc<HostRegistry>,
    pub data_dir: PathBuf,
}

/// 单次副本级 RPC 调度请求。
pub struct GatewayCallRequest<'a> {
    pub method: &'a str,
    pub data: Value,
    pub mod_key: Option<&'a str>,
    pub copy_id: CopyId,
    pub copy_key: &'a str,
    pub allowed_methods: &'a [String],
    pub copy_storage: Option<Arc<Mutex<CopyStorage>>>,
}

/// 跨端统一 Mod 会话网关（Desktop `HostChannel` 与 Web `/ws` 共享）。
pub struct ModSessionGateway {
    ctx: GatewayContext,
    copy_storages: Mutex<HashMap<String, Arc<Mutex<CopyStorage>>>>,
    devtools_panel_provider: Option<DevToolsPanelProvider>,
}

impl ModSessionGateway {
    pub fn new(
        ctx: GatewayContext,
        devtools_panel_provider: Option<DevToolsPanelProvider>,
    ) -> Self {
        Self {
            ctx,
            copy_storages: Mutex::new(HashMap::new()),
            devtools_panel_provider,
        }
    }

    pub fn context(&self) -> &GatewayContext {
        &self.ctx
    }

    /// 构造子 Mod 启动参数（`host.params`）：保留布局透传的 `block_props`，并同步注入初始主题色表与元信息。
    pub fn build_launch_params(shell: &ShellEngine, block_props: &Value) -> Map<String, Value> {
        let mut params = match block_props.as_object() {
            Some(obj) => obj.clone(),
            None => Map::new(),
        };
        let resolved = shell.resolve_theme();
        params.insert(
            PARAM_THEME_COLORS.to_string(),
            json!(resolved.tokens.to_flat_map()),
        );
        params.insert(
            PARAM_THEME_META.to_string(),
            json!({
                "name": resolved.name,
                "is_dark": resolved.is_dark,
                "source": resolved.source,
            }),
        );
        params
    }

    /// 构造全量/按 Mod 脱敏的状态事件列表。
    /// - Desktop 按 Mod `approved_methods` 调用时 `include_layout = false`；仅限脱敏统计的 Mod 只下发主题与脱敏会话数组。
    /// - Web 顶层 WS 广播时 `approved_methods = None, include_layout = true`，包含 `LAYOUT_CHANGED` 与全部领域状态（含 `MODEL_FAMILIES_CHANGED`）。
    pub fn initial_events(
        &self,
        approved_methods: Option<&[String]>,
        include_layout: bool,
    ) -> Vec<(&'static str, Value)> {
        self.initial_events_for_viewport(approved_methods, include_layout, None)
    }

    pub fn initial_events_for_viewport(
        &self,
        approved_methods: Option<&[String]>,
        include_layout: bool,
        viewport_width_override: Option<f32>,
    ) -> Vec<(&'static str, Value)> {
        let redacted = approved_methods.is_some_and(uses_redacted_agent_projection);
        if redacted {
            let resolved_theme = self.ctx.shell.lock().unwrap().resolve_theme();
            let raw_agent = self.ctx.agents.lock().unwrap().active_state_json();
            return vec![
                (host_events::THEME_CHANGED, json!(resolved_theme)),
                (
                    host_events::AGENT_CHANGED,
                    project_agent_session_count(&raw_agent),
                ),
            ];
        }

        let (view, settings, keys, workspace_mode, authored_layout) = {
            let guard = self.ctx.shell.lock().unwrap();
            let view = guard.compute_view_for_viewport(viewport_width_override);
            let authored = include_layout.then(|| guard.active_layout().clone());
            (
                view,
                guard.settings.clone(),
                guard.keys.clone(),
                json!({ "mode": guard.workspace.mode() }),
                authored,
            )
        };
        let agent_state = self.ctx.agents.lock().unwrap().active_state_json();

        let projects = json!(self.ctx.projects.lock().unwrap().list());
        let bots = json!(self.ctx.bots.lock().unwrap().list());
        let terminals = json!(self.ctx.terminals.lock().unwrap().list());
        let connection = json!(self.ctx.connection.lock().unwrap().clone());
        let agent_profiles = self.ctx.agent_profiles.lock().unwrap().clone();
        let (tasks, memory, model_families, skills) = {
            let snaps = self.ctx.snapshots.lock().unwrap();
            (
                snaps
                    .get(topics::TASKS)
                    .unwrap_or_else(|| json!({ "items": [] })),
                snaps
                    .get(topics::MEMORY)
                    .unwrap_or_else(|| json!({ "projects": {} })),
                snaps
                    .get(topics::MODEL_FAMILIES)
                    .unwrap_or_else(|| json!({ "items": [] })),
                snaps
                    .get(topics::SKILLS)
                    .unwrap_or_else(|| json!({ "items": [] })),
            )
        };

        let mut events = Vec::with_capacity(19);
        if let Some(authored) = authored_layout {
            events.push((
                host_events::LAYOUT_CHANGED,
                json!({ "effective": view.effective_layout, "authored": authored }),
            ));
        }
        events.push((host_events::THEME_CHANGED, json!(view.theme)));
        events.push((host_events::SETTINGS_CHANGED, json!(settings)));
        events.push((host_events::KEYS_CHANGED, json!(keys)));
        events.push((host_events::STATE_CHANGED, json!(view.state_snapshot)));
        events.push((host_events::WORKSPACE_MODE_CHANGED, workspace_mode));
        events.push((
            host_events::WORKSPACE_PANELS_CHANGED,
            json!(view.workspace_panels),
        ));
        events.push((host_events::WINDOW_CHROME_CHANGED, json!(view.chrome)));
        events.push((host_events::AGENT_CHANGED, agent_state));
        events.push((host_events::PROJECTS_CHANGED, projects));
        events.push((host_events::BOTS_CHANGED, bots));
        events.push((host_events::TERMINALS_CHANGED, terminals));
        events.push((host_events::CONNECTION_CHANGED, connection));
        events.push((host_events::AGENT_PROFILES_CHANGED, agent_profiles));
        events.push((host_events::TASKS_CHANGED, tasks));
        events.push((host_events::MEMORY_CHANGED, memory));
        events.push((host_events::MODEL_FAMILIES_CHANGED, model_families));
        events.push((host_events::SKILLS_CHANGED, skills));
        events
    }

    /// Web 顶层 WS 增量脏事件计算：
    /// - 首次连接（`!cursor.initialized`）下发完整初始状态；
    /// - 后续每次唤醒仅检查 `LiveSnapshotStore` 版本号与视口变化，只产出真正发生变更的事件，
    ///   且直接复用 `LiveSnapshotStore` 中已序列化的快照值（避免流式输出时重复序列化全量会话与其他 16 个领域）。
    pub fn dirty_web_events(
        &self,
        cursor: &mut WebEventCursor,
        viewport_width_override: Option<f32>,
    ) -> Vec<(&'static str, Value)> {
        self.dirty_events_inner(cursor, true, viewport_width_override)
    }

    /// Desktop 端跨活跃子 Mod 共用的增量脏事件计算（不含顶层 `LAYOUT_CHANGED`）：
    /// 每轮合并广播只计算一次增量事件，再按各 Mod 脱敏策略分发，避免流式输出时向所有 Mod 重推全部 17 类状态。
    pub fn dirty_desktop_events(&self, cursor: &mut WebEventCursor) -> Vec<(&'static str, Value)> {
        self.dirty_events_inner(cursor, false, None)
    }

    /// 按单个 Mod 的 `approved_methods` 过滤/脱敏增量事件列表。
    pub fn project_events_for_mod(
        events: &[(&'static str, Value)],
        approved_methods: Option<&[String]>,
    ) -> Vec<(&'static str, Value)> {
        if !approved_methods.is_some_and(uses_redacted_agent_projection) {
            return events.to_vec();
        }
        let mut out = Vec::with_capacity(2);
        for (name, val) in events {
            match *name {
                host_events::THEME_CHANGED => out.push((*name, val.clone())),
                host_events::AGENT_CHANGED => {
                    out.push((*name, project_agent_session_count(val)));
                }
                _ => {}
            }
        }
        out
    }

    fn dirty_events_inner(
        &self,
        cursor: &mut WebEventCursor,
        include_layout: bool,
        viewport_width_override: Option<f32>,
    ) -> Vec<(&'static str, Value)> {
        let mut events = Vec::new();
        let viewport_changed = match (cursor.viewport_width, viewport_width_override) {
            (Some(a), Some(b)) => (a - b).abs() > 1.0,
            (None, None) => false,
            _ => true,
        };

        // 1. 仅一次性短持 `snapshots` 锁，收集所有主题当前版本号与已变动的快照值
        let (
            shell_dirty,
            agents_snap,
            projects_snap,
            bots_snap,
            terminals_snap,
            tasks_snap,
            memory_snap,
            model_families_snap,
            skills_snap,
            connection_snap,
            profiles_snap,
        ) = {
            let snaps = self.ctx.snapshots.lock().unwrap();

            let mut shell_changed = !cursor.initialized || viewport_changed;
            for &topic in SHELL_SNAPSHOT_TOPICS {
                let rev = snaps.revision(topic);
                if rev == 0 || cursor.seen_revs.get(topic) != Some(&rev) {
                    shell_changed = true;
                    if rev > 0 {
                        cursor.seen_revs.insert(topic, rev);
                    }
                }
            }

            let mut read_topic = |topic: &'static str| -> (u64, Option<Value>) {
                let rev = snaps.revision(topic);
                if rev > 0 {
                    if cursor.seen_revs.get(topic) == Some(&rev) {
                        return (rev, None);
                    }
                    cursor.seen_revs.insert(topic, rev);
                    return (rev, snaps.get(topic));
                }
                (0, None)
            };

            (
                shell_changed,
                read_topic(topics::AGENTS),
                read_topic(topics::PROJECTS),
                read_topic(topics::BOTS),
                read_topic(topics::TERMINALS),
                read_topic(topics::TASKS),
                read_topic(topics::MEMORY),
                read_topic(topics::MODEL_FAMILIES),
                read_topic(topics::SKILLS),
                read_topic(topics::CONNECTION),
                read_topic(topics::AGENT_PROFILES),
            )
        };

        // 2. Shell 壳层事件：仅在壳层主题版本号或视口变化时一次性派生并按值去重
        if shell_dirty {
            let (view, authored_layout, settings, keys, workspace_mode) = {
                let guard = self.ctx.shell.lock().unwrap();
                let view = guard.compute_view_for_viewport(viewport_width_override);
                let authored = include_layout.then(|| guard.active_layout().clone());
                (
                    view,
                    authored,
                    guard.settings.clone(),
                    guard.keys.clone(),
                    json!({ "mode": guard.workspace.mode() }),
                )
            };
            if let Some(authored) = authored_layout {
                push_if_changed(
                    &mut events,
                    &mut cursor.last_sent,
                    host_events::LAYOUT_CHANGED,
                    json!({ "effective": view.effective_layout, "authored": authored }),
                );
            }
            push_if_changed(
                &mut events,
                &mut cursor.last_sent,
                host_events::THEME_CHANGED,
                json!(view.theme),
            );
            push_if_changed(
                &mut events,
                &mut cursor.last_sent,
                host_events::SETTINGS_CHANGED,
                json!(settings),
            );
            push_if_changed(
                &mut events,
                &mut cursor.last_sent,
                host_events::KEYS_CHANGED,
                json!(keys),
            );
            push_if_changed(
                &mut events,
                &mut cursor.last_sent,
                host_events::STATE_CHANGED,
                json!(view.state_snapshot),
            );
            push_if_changed(
                &mut events,
                &mut cursor.last_sent,
                host_events::WORKSPACE_MODE_CHANGED,
                workspace_mode,
            );
            push_if_changed(
                &mut events,
                &mut cursor.last_sent,
                host_events::WORKSPACE_PANELS_CHANGED,
                json!(view.workspace_panels),
            );
            push_if_changed(
                &mut events,
                &mut cursor.last_sent,
                host_events::WINDOW_CHROME_CHANGED,
                json!(view.chrome),
            );
        }

        // 3. 快照驱动的核心业务主题：版本号 > 0 时直接复用已发布 JSON（零重复序列化、零多余副本内存）
        match agents_snap {
            (rev, Some(val)) if rev > 0 => {
                cursor.last_sent.remove(host_events::AGENT_CHANGED);
                events.push((host_events::AGENT_CHANGED, val));
            }
            (0, _) => {
                let val = self.ctx.agents.lock().unwrap().active_state_json();
                push_if_changed(
                    &mut events,
                    &mut cursor.last_sent,
                    host_events::AGENT_CHANGED,
                    val,
                );
            }
            _ => {}
        }

        match projects_snap {
            (rev, Some(val)) if rev > 0 => {
                cursor.last_sent.remove(host_events::PROJECTS_CHANGED);
                events.push((host_events::PROJECTS_CHANGED, val));
            }
            (0, _) => {
                let val = json!(self.ctx.projects.lock().unwrap().list());
                push_if_changed(
                    &mut events,
                    &mut cursor.last_sent,
                    host_events::PROJECTS_CHANGED,
                    val,
                );
            }
            _ => {}
        }

        match bots_snap {
            (rev, Some(val)) if rev > 0 => {
                cursor.last_sent.remove(host_events::BOTS_CHANGED);
                events.push((host_events::BOTS_CHANGED, val));
            }
            (0, _) => {
                let val = json!(self.ctx.bots.lock().unwrap().list());
                push_if_changed(
                    &mut events,
                    &mut cursor.last_sent,
                    host_events::BOTS_CHANGED,
                    val,
                );
            }
            _ => {}
        }

        match terminals_snap {
            (rev, Some(val)) if rev > 0 => {
                cursor.last_sent.remove(host_events::TERMINALS_CHANGED);
                events.push((host_events::TERMINALS_CHANGED, val));
            }
            (0, _) => {
                let val = json!(self.ctx.terminals.lock().unwrap().list());
                push_if_changed(
                    &mut events,
                    &mut cursor.last_sent,
                    host_events::TERMINALS_CHANGED,
                    val,
                );
            }
            _ => {}
        }

        match connection_snap {
            (rev, Some(val)) if rev > 0 => {
                cursor.last_sent.remove(host_events::CONNECTION_CHANGED);
                events.push((host_events::CONNECTION_CHANGED, val));
            }
            (0, _) => {
                let val = json!(self.ctx.connection.lock().unwrap().clone());
                push_if_changed(
                    &mut events,
                    &mut cursor.last_sent,
                    host_events::CONNECTION_CHANGED,
                    val,
                );
            }
            _ => {}
        }

        match profiles_snap {
            (rev, Some(val)) if rev > 0 => {
                cursor.last_sent.remove(host_events::AGENT_PROFILES_CHANGED);
                events.push((host_events::AGENT_PROFILES_CHANGED, val));
            }
            (0, _) => {
                let val = self.ctx.agent_profiles.lock().unwrap().clone();
                push_if_changed(
                    &mut events,
                    &mut cursor.last_sent,
                    host_events::AGENT_PROFILES_CHANGED,
                    val,
                );
            }
            _ => {}
        }

        match tasks_snap {
            (rev, Some(val)) if rev > 0 => {
                cursor.last_sent.remove(host_events::TASKS_CHANGED);
                events.push((host_events::TASKS_CHANGED, val));
            }
            (0, _) if !cursor.initialized => {
                push_if_changed(
                    &mut events,
                    &mut cursor.last_sent,
                    host_events::TASKS_CHANGED,
                    json!({ "items": [] }),
                );
            }
            _ => {}
        }

        match memory_snap {
            (rev, Some(val)) if rev > 0 => {
                cursor.last_sent.remove(host_events::MEMORY_CHANGED);
                events.push((host_events::MEMORY_CHANGED, val));
            }
            (0, _) if !cursor.initialized => {
                push_if_changed(
                    &mut events,
                    &mut cursor.last_sent,
                    host_events::MEMORY_CHANGED,
                    json!({ "projects": {} }),
                );
            }
            _ => {}
        }

        match model_families_snap {
            (rev, Some(val)) if rev > 0 => {
                cursor.last_sent.remove(host_events::MODEL_FAMILIES_CHANGED);
                events.push((host_events::MODEL_FAMILIES_CHANGED, val));
            }
            (0, _) if !cursor.initialized => {
                push_if_changed(
                    &mut events,
                    &mut cursor.last_sent,
                    host_events::MODEL_FAMILIES_CHANGED,
                    json!({ "items": [] }),
                );
            }
            _ => {}
        }

        match skills_snap {
            (rev, Some(val)) if rev > 0 => {
                cursor.last_sent.remove(host_events::SKILLS_CHANGED);
                events.push((host_events::SKILLS_CHANGED, val));
            }
            (0, _) if !cursor.initialized => {
                push_if_changed(
                    &mut events,
                    &mut cursor.last_sent,
                    host_events::SKILLS_CHANGED,
                    json!({ "items": [] }),
                );
            }
            _ => {}
        }

        cursor.initialized = true;
        cursor.viewport_width = viewport_width_override;
        events
    }

    /// 统一派发一次副本级 RPC 调用（含能力校验、脱敏投影、DevTools 面板回调、副本级快照/存储/命令及 HostRegistry 转发）。
    pub async fn dispatch_call(
        &self,
        req: GatewayCallRequest<'_>,
    ) -> (Result<Value, String>, HostCallOutcome) {
        // 1. 能力白名单校验
        if !is_host_method_allowed(req.method, req.allowed_methods) {
            let msg = match req.mod_key {
                Some(key) => {
                    format!(
                        "ERR_ACCESS_DENIED: `{}` is not allowed for mod `{}`",
                        req.method, key
                    )
                }
                None => format!("ERR_ACCESS_DENIED: `{}` requires a valid modKey", req.method),
            };
            return (Err(msg), HostCallOutcome::Denied);
        }

        // 2. 只读 DevTools Frame 专用面板总览（仅限内置 `frame/devtools`）
        if req.method == "v1.devtools.panel.get" {
            if req.mod_key != Some("frame/devtools") {
                return (
                    Err(
                        "ERR_ACCESS_DENIED: `v1.devtools.panel.get` is restricted to built-in frame/devtools"
                            .to_string(),
                    ),
                    HostCallOutcome::Denied,
                );
            }
            let data = match &self.devtools_panel_provider {
                Some(provider) => provider(),
                None => json!({ "enabled": false }),
            };
            return (Ok(data), HostCallOutcome::Ok);
        }

        // 3. 副本级：v1.snapshot.read
        if req.method == host_methods::SNAPSHOT_READ {
            let topic = req.data["topic"].as_str().unwrap_or("");
            if topic.is_empty() {
                return (Err("missing topic".to_string()), HostCallOutcome::Failed);
            }
            let raw = self.ctx.snapshots.lock().unwrap().read(req.copy_id, topic);
            return match authorize_snapshot_topic(topic, req.allowed_methods, raw) {
                Ok(val) => (Ok(val), HostCallOutcome::Ok),
                Err(err) => (Err(err.to_string()), HostCallOutcome::Denied),
            };
        }

        // 4. 副本级：v1.storage.{get,set,remove}
        if matches!(
            req.method,
            host_methods::STORAGE_GET
                | host_methods::STORAGE_SET
                | host_methods::STORAGE_REMOVE
        ) {
            let key = req.data["key"].as_str().unwrap_or("");
            if key.is_empty() && req.method != host_methods::STORAGE_GET {
                return (Err("missing key".to_string()), HostCallOutcome::Failed);
            }
            let storage = match req.copy_storage {
                Some(s) => s,
                None => {
                    let mod_name = req.mod_key.unwrap_or("shell");
                    match self.get_or_open_copy_storage(mod_name, req.copy_key) {
                        Ok(s) => s,
                        Err(err) => return (Err(err.to_string()), HostCallOutcome::Failed),
                    }
                }
            };
            let mut guard = storage.lock().unwrap();
            return match req.method {
                host_methods::STORAGE_GET => {
                    let val = if key.is_empty() {
                        Value::Null
                    } else {
                        guard.get(key).unwrap_or(Value::Null)
                    };
                    (Ok(val), HostCallOutcome::Ok)
                }
                host_methods::STORAGE_SET => {
                    let value = req.data.get("value").cloned().unwrap_or(Value::Null);
                    match guard.set(key.to_string(), value) {
                        Ok(()) => (Ok(json!({ "ok": true })), HostCallOutcome::Ok),
                        Err(err) => (Err(err.to_string()), HostCallOutcome::Failed),
                    }
                }
                host_methods::STORAGE_REMOVE => match guard.remove(key) {
                    Ok(prev) => (
                        Ok(json!({ "ok": true, "removed": prev.is_some() })),
                        HostCallOutcome::Ok,
                    ),
                    Err(err) => (Err(err.to_string()), HostCallOutcome::Failed),
                },
                _ => unreachable!(),
            };
        }

        // 5. 副本级：v1.command.next
        if req.method == host_methods::COMMAND_NEXT {
            let next = self
                .ctx
                .command_router
                .lock()
                .unwrap()
                .next_command(req.copy_id)
                .unwrap_or(Value::Null);
            return (Ok(next), HostCallOutcome::Ok);
        }

        // 6. 转发至共享 HostRegistry（必要时对 AGENT_ACTIVE_GET 应用脱敏投影）
        let redacted_agent = uses_redacted_agent_projection(req.allowed_methods);
        match self.ctx.registry.call(req.method, req.data).await {
            Ok(val) => {
                let out = if redacted_agent && req.method == host_methods::AGENT_ACTIVE_GET {
                    project_agent_session_count(&val)
                } else {
                    val
                };
                (Ok(out), HostCallOutcome::Ok)
            }
            Err(err) => (Err(err.to_string()), HostCallOutcome::Failed),
        }
    }

    fn get_or_open_copy_storage(
        &self,
        mod_key: &str,
        copy_key: &str,
    ) -> Result<Arc<Mutex<CopyStorage>>> {
        let cache_key = format!("{mod_key}::{copy_key}");
        let mut map = self.copy_storages.lock().unwrap();
        if let Some(existing) = map.get(&cache_key) {
            return Ok(Arc::clone(existing));
        }
        if map.len() >= MAX_COPY_STORAGES
            && let Some(evict_key) = map.keys().next().cloned()
        {
            map.remove(&evict_key);
        }
        let storage =
            CopyStorage::open(&self.ctx.data_dir, mod_key, &json!({ "copyId": copy_key }))?;
        let arc = Arc::new(Mutex::new(storage));
        map.insert(cache_key, Arc::clone(&arc));
        Ok(arc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ewe_core::agent::AgentModule;
    use ewe_core::bridge::BridgeMode;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestGatewayHarness {
        root: PathBuf,
        gw: ModSessionGateway,
        shell: Arc<Mutex<ShellEngine>>,
        snapshots: Arc<Mutex<LiveSnapshotStore>>,
        command_router: Arc<Mutex<CopyCommandRouter>>,
        agents: Arc<Mutex<AgentManager>>,
    }

    impl Drop for TestGatewayHarness {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn make_gateway(devtools_provider: Option<DevToolsPanelProvider>) -> TestGatewayHarness {
        let root = std::env::temp_dir().join(format!(
            "ewe-gw-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config_dir = root.join("config");
        let state_dir = root.join("state");
        let data_dir = root.join("data");
        let defaults_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../defaults");
        fs::create_dir_all(config_dir.join("layouts")).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(
            config_dir.join("layouts/main.json"),
            include_str!("../../../defaults/layouts/main.json"),
        )
        .unwrap();

        let snapshots = Arc::new(Mutex::new(LiveSnapshotStore::new()));
        let shell = Arc::new(Mutex::new(
            ShellEngine::load_from_paths(
                &config_dir,
                &state_dir,
                &defaults_dir.join("frame"),
                Arc::clone(&snapshots),
            )
            .unwrap(),
        ));
        let agents = Arc::new(Mutex::new(AgentManager::new()));
        let projects = Arc::new(Mutex::new(ProjectStore::new()));
        let bots = Arc::new(Mutex::new(BotStore::new()));
        let terminals = Arc::new(Mutex::new(TerminalManager::new()));
        let command_router = Arc::new(Mutex::new(CopyCommandRouter::new()));
        {
            let mut snap = snapshots.lock().unwrap();
            agents.lock().unwrap().sync_snapshot(&mut snap);
            projects.lock().unwrap().sync_snapshot(&mut snap);
            bots.lock().unwrap().sync_snapshot(&mut snap);
            terminals.lock().unwrap().sync_snapshot(&mut snap);
        }

        let mut registry = HostRegistry::new();
        let agent_module = AgentModule::new(
            Arc::clone(&agents),
            Arc::clone(&projects),
            Arc::clone(&bots),
            Arc::clone(&snapshots),
            None,
            Arc::new(|| {}),
        );
        registry.register_module(&agent_module);

        let gw = ModSessionGateway::new(
            GatewayContext {
                shell: Arc::clone(&shell),
                snapshots: Arc::clone(&snapshots),
                command_router: Arc::clone(&command_router),
                projects,
                bots,
                terminals,
                agents: Arc::clone(&agents),
                connection: Arc::new(Mutex::new(ConnectionSnapshot {
                    mode: BridgeMode::LocalOnly,
                    connection_mode: None,
                    cloud_url: None,
                    endpoint: String::new(),
                    machine_id: None,
                    worker_version: None,
                    worker_update_available: false,
                })),
                agent_profiles: Arc::new(Mutex::new(json!([]))),
                registry: Arc::new(registry),
                data_dir,
            },
            devtools_provider,
        );

        TestGatewayHarness {
            root,
            gw,
            shell,
            snapshots,
            command_router,
            agents,
        }
    }

    #[test]
    fn dirty_web_events_sends_all_initially_then_only_dirty_topics() {
        let h = make_gateway(None);
        let mut cursor = WebEventCursor::default();
        // 1. 首次握手下发全部 18 个事件
        let initial = h.gw.dirty_web_events(&mut cursor, Some(1440.0));
        assert_eq!(initial.len(), 18);

        // 2. 无变更时返回 0 帧
        let idle = h.gw.dirty_web_events(&mut cursor, Some(1440.0));
        assert!(
            idle.is_empty(),
            "expected 0 events when nothing changed: {idle:?}"
        );

        // 3. 仅更新 AGENTS 时，只下发 1 帧 v1.agent.changed，不重发 layout/theme/state 等其他 16 帧
        {
            let mut ag = h.agents.lock().unwrap();
            let (tid, _) = ag.record_user_turn("session-1", None, None, "hello".into());
            ag.append_assistant_delta("session-1", &tid, "chunk-1");
            ag.sync_snapshot(&mut h.snapshots.lock().unwrap());
        }
        let delta_events = h.gw.dirty_web_events(&mut cursor, Some(1440.0));
        assert_eq!(delta_events.len(), 1);
        assert_eq!(delta_events[0].0, host_events::AGENT_CHANGED);

        // 4. 仅变更视口宽度时，不下发未变的 v1.agent.changed
        let resize_events = h.gw.dirty_web_events(&mut cursor, Some(640.0));
        assert!(
            resize_events
                .iter()
                .all(|(name, _)| *name != host_events::AGENT_CHANGED),
            "viewport resize must not resend unchanged agent state"
        );
        assert!(
            resize_events
                .iter()
                .any(|(name, _)| *name == host_events::WINDOW_CHROME_CHANGED),
            "viewport resize should emit updated chrome"
        );
    }

    #[test]
    fn dirty_desktop_events_excludes_layout_and_projects_redacted_mods() {
        let h = make_gateway(None);
        let mut cursor = WebEventCursor::default();
        // 首次桌面基线共 17 项（不含顶层 LAYOUT_CHANGED）
        let initial = h.gw.dirty_desktop_events(&mut cursor);
        assert_eq!(initial.len(), 17);
        assert!(
            initial
                .iter()
                .all(|(name, _)| *name != host_events::LAYOUT_CHANGED)
        );
        assert!(h.gw.dirty_desktop_events(&mut cursor).is_empty());

        // 流式更新 AGENTS 后仅产出 1 条 AGENT_CHANGED
        {
            let mut ag = h.agents.lock().unwrap();
            let (tid, _) = ag.record_user_turn("session-1", None, None, "secret prompt".into());
            ag.append_assistant_delta("session-1", &tid, "token-1");
            ag.sync_snapshot(&mut h.snapshots.lock().unwrap());
        }
        let delta = h.gw.dirty_desktop_events(&mut cursor);
        assert_eq!(delta.len(), 1);
        assert_eq!(delta[0].0, host_events::AGENT_CHANGED);

        // 普通 Mod 直接收到该 1 条完整增量；仅允许脱敏统计的 Mod 收到脱敏投影
        let full = ModSessionGateway::project_events_for_mod(
            &delta,
            Some(&[host_methods::AGENT_HISTORY.into()]),
        );
        assert_eq!(full.len(), 1);
        assert!(full[0].1["conversation"].is_object());

        let redacted = ModSessionGateway::project_events_for_mod(
            &delta,
            Some(&[host_methods::AGENT_ACTIVE_GET.into()]),
        );
        assert_eq!(redacted.len(), 1);
        assert_eq!(redacted[0].0, host_events::AGENT_CHANGED);
        assert!(redacted[0].1["conversation"].is_null());
        assert_eq!(redacted[0].1["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(
            redacted[0].1["sessions"][0]["messages"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn dispatch_call_enforces_allowlist_and_devtools_panel_restriction() {
        let provider: DevToolsPanelProvider =
            Arc::new(|| json!({ "enabled": true, "views": 2 }));
        let h = make_gateway(Some(provider));

        // 1. 不在 allowed_methods 中的方法无论是否带 modKey 一律拒绝
        let (res, outcome) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::AGENT_SEND,
                data: json!({}),
                mod_key: Some("details"),
                copy_id: CopyId(1),
                copy_key: "copy-1",
                allowed_methods: &[host_methods::THEME_GET.to_string()],
                copy_storage: None,
            })
            .await;
        assert_eq!(outcome, HostCallOutcome::Denied);
        assert!(res.unwrap_err().contains("ERR_ACCESS_DENIED"));

        let (res_no_key, outcome_no_key) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::TERMINAL_RUN,
                data: json!({}),
                mod_key: None,
                copy_id: CopyId(1),
                copy_key: "copy-1",
                allowed_methods: &[],
                copy_storage: None,
            })
            .await;
        assert_eq!(outcome_no_key, HostCallOutcome::Denied);
        assert!(res_no_key.unwrap_err().contains("requires a valid modKey"));

        // 2. v1.devtools.panel.get 即使放进 allowed_methods，非内置 frame/devtools 也必须拒绝
        let allowed_devtools = vec!["v1.devtools.panel.get".to_string()];
        let (res_other, outcome_other) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: "v1.devtools.panel.get",
                data: json!({}),
                mod_key: Some("toolbox"),
                copy_id: CopyId(2),
                copy_key: "copy-2",
                allowed_methods: &allowed_devtools,
                copy_storage: None,
            })
            .await;
        assert_eq!(outcome_other, HostCallOutcome::Denied);
        assert!(res_other.unwrap_err().contains("frame/devtools"));

        // 3. 内置 frame/devtools 放行并调用 provider
        let (res_ok, outcome_ok) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: "v1.devtools.panel.get",
                data: json!({}),
                mod_key: Some("frame/devtools"),
                copy_id: CopyId(3),
                copy_key: "copy-3",
                allowed_methods: &allowed_devtools,
                copy_storage: None,
            })
            .await;
        assert_eq!(outcome_ok, HostCallOutcome::Ok);
        assert_eq!(res_ok.unwrap(), json!({ "enabled": true, "views": 2 }));

        // 4. 无 provider 时回退 { "enabled": false }
        let h_no_provider = make_gateway(None);
        let (res_disabled, outcome_disabled) = h_no_provider
            .gw
            .dispatch_call(GatewayCallRequest {
                method: "v1.devtools.panel.get",
                data: json!({}),
                mod_key: Some("frame/devtools"),
                copy_id: CopyId(4),
                copy_key: "copy-4",
                allowed_methods: &allowed_devtools,
                copy_storage: None,
            })
            .await;
        assert_eq!(outcome_disabled, HostCallOutcome::Ok);
        assert_eq!(res_disabled.unwrap(), json!({ "enabled": false }));
    }

    #[tokio::test]
    async fn dispatch_call_and_initial_events_enforce_redacted_vs_details_agent_projection() {
        let h = make_gateway(None);
        {
            let mut ag = h.agents.lock().unwrap();
            let (tid, _) = ag.record_user_turn("conv-1", None, None, "top secret prompt".into());
            ag.append_assistant_delta("conv-1", &tid, "top secret answer");
            ag.sync_snapshot(&mut h.snapshots.lock().unwrap());
        }

        let stats_only_caps = vec![
            host_methods::SNAPSHOT_READ.to_string(),
            host_methods::AGENT_ACTIVE_GET.to_string(),
        ];
        let details_caps = vec![
            host_methods::SNAPSHOT_READ.to_string(),
            host_methods::AGENT_ACTIVE_GET.to_string(),
            host_methods::AGENT_HISTORY.to_string(),
        ];

        // 1. 仅获批 v1.agent.active.get（无 v1.agent.history）的 Mod：
        //    RPC、snapshot.read 与 initial_events 均只返回脱敏计数，绝不泄漏消息内容
        let (rpc_redacted, outcome) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::AGENT_ACTIVE_GET,
                data: json!({}),
                mod_key: Some("session-stats"),
                copy_id: CopyId(10),
                copy_key: "stats-1",
                allowed_methods: &stats_only_caps,
                copy_storage: None,
            })
            .await;
        assert_eq!(outcome, HostCallOutcome::Ok);
        let rpc_redacted = rpc_redacted.unwrap();
        assert!(rpc_redacted["conversation"].is_null());
        assert!(!rpc_redacted.to_string().contains("top secret"));

        let (snap_redacted, snap_outcome) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::SNAPSHOT_READ,
                data: json!({ "topic": topics::AGENTS }),
                mod_key: Some("session-stats"),
                copy_id: CopyId(10),
                copy_key: "stats-1",
                allowed_methods: &stats_only_caps,
                copy_storage: None,
            })
            .await;
        assert_eq!(snap_outcome, HostCallOutcome::Ok);
        assert!(!snap_redacted.unwrap().to_string().contains("top secret"));

        let redacted_init = h.gw.initial_events(Some(&stats_only_caps), false);
        assert_eq!(redacted_init.len(), 2);
        assert_eq!(redacted_init[0].0, host_events::THEME_CHANGED);
        assert_eq!(redacted_init[1].0, host_events::AGENT_CHANGED);
        assert!(!redacted_init[1].1.to_string().contains("top secret"));

        // 2. 同时获批 v1.agent.active.get + v1.agent.history 的 Details Mod：
        //    RPC、snapshot.read 与 initial_events 均拿到完整非空活动会话
        let (rpc_full, full_outcome) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::AGENT_ACTIVE_GET,
                data: json!({}),
                mod_key: Some("details"),
                copy_id: CopyId(11),
                copy_key: "details-1",
                allowed_methods: &details_caps,
                copy_storage: None,
            })
            .await;
        assert_eq!(full_outcome, HostCallOutcome::Ok);
        let rpc_full = rpc_full.unwrap();
        assert_eq!(rpc_full["activeConversationId"], "conv-1");
        assert_eq!(rpc_full["conversation"]["id"], "conv-1");
        assert_eq!(
            rpc_full["conversation"]["messages"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let (snap_full, snap_full_outcome) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::SNAPSHOT_READ,
                data: json!({ "topic": topics::AGENTS }),
                mod_key: Some("details"),
                copy_id: CopyId(11),
                copy_key: "details-1",
                allowed_methods: &details_caps,
                copy_storage: None,
            })
            .await;
        assert_eq!(snap_full_outcome, HostCallOutcome::Ok);
        assert_eq!(snap_full.unwrap()["conversation"]["id"], "conv-1");

        // 3. 未授权的 snapshot topic 返回 Denied，缺少 topic 返回 Failed
        let (_, denied_topic_outcome) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::SNAPSHOT_READ,
                data: json!({ "topic": topics::TERMINALS }),
                mod_key: Some("details"),
                copy_id: CopyId(11),
                copy_key: "details-1",
                allowed_methods: &details_caps,
                copy_storage: None,
            })
            .await;
        assert_eq!(denied_topic_outcome, HostCallOutcome::Denied);

        let (_, missing_topic_outcome) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::SNAPSHOT_READ,
                data: json!({}),
                mod_key: Some("details"),
                copy_id: CopyId(11),
                copy_key: "details-1",
                allowed_methods: &details_caps,
                copy_storage: None,
            })
            .await;
        assert_eq!(missing_topic_outcome, HostCallOutcome::Failed);
    }

    #[tokio::test]
    async fn dispatch_call_handles_storage_isolation_commands_and_launch_params() {
        let h = make_gateway(None);
        let caps = vec![
            host_methods::STORAGE_GET.to_string(),
            host_methods::STORAGE_SET.to_string(),
            host_methods::STORAGE_REMOVE.to_string(),
            host_methods::COMMAND_NEXT.to_string(),
            host_methods::SNAPSHOT_READ.to_string(),
            host_methods::THEME_GET.to_string(),
        ];

        // 1. storage set/get/remove 按 (mod_key, copy_key) 隔离，缺失 key 返回 Failed
        let (_, missing_key_outcome) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::STORAGE_SET,
                data: json!({ "value": 1 }),
                mod_key: Some("notes"),
                copy_id: CopyId(20),
                copy_key: "pane-a",
                allowed_methods: &caps,
                copy_storage: None,
            })
            .await;
        assert_eq!(missing_key_outcome, HostCallOutcome::Failed);

        let (set_res, set_outcome) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::STORAGE_SET,
                data: json!({ "key": "draft", "value": "alpha" }),
                mod_key: Some("notes"),
                copy_id: CopyId(20),
                copy_key: "pane-a",
                allowed_methods: &caps,
                copy_storage: None,
            })
            .await;
        assert_eq!(set_outcome, HostCallOutcome::Ok);
        assert_eq!(set_res.unwrap()["ok"], true);

        let (get_a, _) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::STORAGE_GET,
                data: json!({ "key": "draft" }),
                mod_key: Some("notes"),
                copy_id: CopyId(20),
                copy_key: "pane-a",
                allowed_methods: &caps,
                copy_storage: None,
            })
            .await;
        assert_eq!(get_a.unwrap(), json!("alpha"));

        let (get_b, _) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::STORAGE_GET,
                data: json!({ "key": "draft" }),
                mod_key: Some("notes"),
                copy_id: CopyId(21),
                copy_key: "pane-b",
                allowed_methods: &caps,
                copy_storage: None,
            })
            .await;
        assert_eq!(get_b.unwrap(), Value::Null);

        let (rm_a, rm_outcome) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::STORAGE_REMOVE,
                data: json!({ "key": "draft" }),
                mod_key: Some("notes"),
                copy_id: CopyId(20),
                copy_key: "pane-a",
                allowed_methods: &caps,
                copy_storage: None,
            })
            .await;
        assert_eq!(rm_outcome, HostCallOutcome::Ok);
        assert_eq!(rm_a.unwrap()["removed"], true);

        // 2. command.next 仅投递给目标 copy_id，取完返回 Null
        {
            let mut router = h.command_router.lock().unwrap();
            router.set_shown(CopyId(20), true);
            assert!(router.send_to(CopyId(20), json!({ "cmd": "focus" })));
        }
        let (cmd1, cmd1_outcome) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::COMMAND_NEXT,
                data: json!({}),
                mod_key: Some("notes"),
                copy_id: CopyId(20),
                copy_key: "pane-a",
                allowed_methods: &caps,
                copy_storage: None,
            })
            .await;
        assert_eq!(cmd1_outcome, HostCallOutcome::Ok);
        assert_eq!(cmd1.unwrap(), json!({ "cmd": "focus" }));

        let (cmd2, _) = h
            .gw
            .dispatch_call(GatewayCallRequest {
                method: host_methods::COMMAND_NEXT,
                data: json!({}),
                mod_key: Some("notes"),
                copy_id: CopyId(20),
                copy_key: "pane-a",
                allowed_methods: &caps,
                copy_storage: None,
            })
            .await;
        assert_eq!(cmd2.unwrap(), Value::Null);

        // 3. build_launch_params 保留 block_props 并注入主题色表与元信息
        let params = {
            let shell = h.shell.lock().unwrap();
            ModSessionGateway::build_launch_params(&shell, &json!({ "slot": "workspace-side" }))
        };
        assert_eq!(params["slot"], json!("workspace-side"));
        assert!(params[PARAM_THEME_COLORS].is_object());
        assert!(params[PARAM_THEME_META]["name"].is_string());
    }
}
