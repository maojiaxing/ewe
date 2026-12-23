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
        let (snap, resolved_theme, settings, keys, workspace_mode, workspace_panels, window_chrome, layout_pair) = {
            let guard = self.ctx.shell.lock().unwrap();
            let layout_pair = if include_layout {
                Some((
                    guard.effective_layout_for_viewport(viewport_width_override),
                    guard.active_layout().clone(),
                ))
            } else {
                None
            };
            (
                guard.snapshot(),
                guard.resolve_theme(),
                guard.settings.clone(),
                guard.keys.clone(),
                json!({ "mode": guard.workspace.mode() }),
                json!(guard.workspace_panels_snapshot(None)),
                json!(guard.chrome_view_model_for_viewport(viewport_width_override, None, None)),
                layout_pair,
            )
        };
        let raw_agent = self.ctx.agents.lock().unwrap().active_state_json();
        let agent_state = if redacted {
            project_agent_session_count(&raw_agent)
        } else {
            raw_agent
        };

        if redacted {
            return vec![
                (host_events::THEME_CHANGED, json!(resolved_theme)),
                (host_events::AGENT_CHANGED, agent_state),
            ];
        }

        let projects = json!(self.ctx.projects.lock().unwrap().list());
        let bots = json!(self.ctx.bots.lock().unwrap().list());
        let terminals = json!(self.ctx.terminals.lock().unwrap().list());
        let connection = json!(self.ctx.connection.lock().unwrap().clone());
        let agent_profiles = self.ctx.agent_profiles.lock().unwrap().clone();
        let (tasks, memory, model_families) = {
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
            )
        };

        let mut events = Vec::with_capacity(18);
        if let Some((effective, authored)) = layout_pair {
            events.push((
                host_events::LAYOUT_CHANGED,
                json!({ "effective": effective, "authored": authored }),
            ));
        }
        events.push((host_events::THEME_CHANGED, json!(resolved_theme)));
        events.push((host_events::SETTINGS_CHANGED, json!(settings)));
        events.push((host_events::KEYS_CHANGED, json!(keys)));
        events.push((host_events::STATE_CHANGED, json!(snap)));
        events.push((host_events::WORKSPACE_MODE_CHANGED, workspace_mode));
        events.push((host_events::WORKSPACE_PANELS_CHANGED, workspace_panels));
        events.push((host_events::WINDOW_CHROME_CHANGED, window_chrome));
        events.push((host_events::AGENT_CHANGED, agent_state));
        events.push((host_events::PROJECTS_CHANGED, projects));
        events.push((host_events::BOTS_CHANGED, bots));
        events.push((host_events::TERMINALS_CHANGED, terminals));
        events.push((host_events::CONNECTION_CHANGED, connection));
        events.push((host_events::AGENT_PROFILES_CHANGED, agent_profiles));
        events.push((host_events::TASKS_CHANGED, tasks));
        events.push((host_events::MEMORY_CHANGED, memory));
        events.push((host_events::MODEL_FAMILIES_CHANGED, model_families));
        events
    }

    /// 增量精准推送：仅当该副本 `LiveReads` 里读过的主题发生变更时返回 `v1.topics.changed`。
    pub fn dirty_topics_event(&self, copy_id: CopyId) -> Option<(&'static str, Value)> {
        let mut snaps = self.ctx.snapshots.lock().unwrap();
        let dirty = snaps.changed_topics(copy_id);
        if dirty.is_empty() {
            return None;
        }
        let mut payload = Map::new();
        for topic in &dirty {
            let value = snaps.read(copy_id, topic);
            payload.insert(topic.clone(), value);
        }
        Some((
            host_events::TOPICS_CHANGED,
            json!({
                "copyId": copy_id.0,
                "topics": dirty,
                "values": Value::Object(payload),
            }),
        ))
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
