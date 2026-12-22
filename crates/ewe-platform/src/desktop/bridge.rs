//! 桌面端 `HostChannel` <-> `ewe-core::HostRegistry` 统一异步桥接：
//! - 所有共享 `v1.*` 方法自动从 `HostRegistry` 批量挂载到 `HostChannel`，与 Web 端保持 100% 一致；
//! - 副本级方法（`v1.snapshot.read`、`v1.storage.*`、`v1.command.next`）按 `CopyId` 与 `CopyStorage` 隔离绑定。

use crate::context::PlatformContext;
use ewe_core::{
    copy_store::{CopyId, CopyStorage},
    host::{
        authorize_snapshot_topic, host_events, host_methods, is_host_method_allowed,
        project_agent_session_count, uses_redacted_agent_projection,
    },
    snapshot::LiveSnapshotStore,
};
use ewe_shell::{
    devtools::{HostCallOutcome, Observations},
    engine::ShellEngine,
    mods::sdk::{PARAM_THEME_COLORS, PARAM_THEME_META},
};
use nsh_engine::HostChannel;
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::runtime::Handle;

/// 桌面子 Mod 槽位观测上下文：用于记录 `host.call` 摘要并在收到真实 JS 调用时确认原生挂载。
#[derive(Clone)]
pub struct SlotObserver {
    pub obs: Arc<Mutex<Observations>>,
    pub view_id: String,
    pub block_id: String,
    pub mod_key: String,
    pub load_id: u64,
    pub revision: Option<String>,
}

impl SlotObserver {
    fn record_call(&self, method: &str, outcome: HostCallOutcome, started: Instant) {
        let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let mut obs = self.obs.lock().unwrap();
        if obs.confirm_mounted(
            &self.view_id,
            &self.block_id,
            &self.mod_key,
            self.load_id,
            self.revision.as_deref(),
        ) {
            log::info!(
                "[desktop-slot] 已确认原生槽位挂载 `{}` (block={}, loadId={})",
                self.mod_key,
                self.block_id,
                self.load_id
            );
        }
        let _ = obs.host_call(
            &self.view_id,
            &self.block_id,
            &self.mod_key,
            method,
            outcome,
            elapsed_ms,
        );
    }
}

/// 构造子 Mod 启动参数（`host.params`）：
/// - 保留布局节点透传的 `block_props` 顶层字段（如 `conversationId`、`projectId`）；
/// - 同步注入当前解析好的主题色表（`__ewe_theme`）与元信息（`__ewe_theme_meta`），
///   让 Mod 通过 `import { theme } from "ewe"` 首次调用 `const colors = theme()` 时即可同步读到完整颜色。
pub fn build_mod_launch_params(shell: &ShellEngine, block_props: &Value) -> Map<String, Value> {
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

/// 在子 Mod 启动前通过 `HostChannel::set_params` 写入首帧启动参数与初始主题。
pub fn apply_mod_launch_params(channel: &HostChannel, shell: &ShellEngine, block_props: &Value) {
    channel.set_params(build_mod_launch_params(shell, block_props));
}

/// 首次挂载时推送全量基础状态、主题、设置与快捷键配置。
pub fn push_state_and_theme(channel: &HostChannel, shell: &ShellEngine) {
    let snap = shell.snapshot();
    let resolved_theme = shell.resolve_theme();
    let _ = channel.send(host_events::STATE_CHANGED, json!(snap));
    let _ = channel.send(host_events::THEME_CHANGED, json!(resolved_theme));
    let _ = channel.send(host_events::SETTINGS_CHANGED, json!(shell.settings));
    let _ = channel.send(host_events::KEYS_CHANGED, json!(shell.keys));
}

/// 推送与 Web 端完全一致的全量壳层与领域状态事件（含 Agent / Projects / Bots）。
pub fn push_full_state(channel: &HostChannel, ctx: &PlatformContext) {
    push_full_state_for_mod(channel, ctx, None);
}

/// 按 Mod 获准方法范围推送状态：仅允许会话统计脱敏投影的 Mod 只接收脱敏会话数组与主题，不广播正文/项目/终端。
pub fn push_full_state_for_mod(
    channel: &HostChannel,
    ctx: &PlatformContext,
    approved_methods: Option<&[String]>,
) {
    let redacted = approved_methods.is_some_and(uses_redacted_agent_projection);
    let (snap, resolved_theme, settings, keys) = {
        let guard = ctx.shell.lock().unwrap();
        (
            guard.snapshot(),
            guard.resolve_theme(),
            guard.settings.clone(),
            guard.keys.clone(),
        )
    };
    let raw_agent = ctx.agents.lock().unwrap().active_state_json();
    let agent_state = if redacted {
        project_agent_session_count(&raw_agent)
    } else {
        raw_agent
    };

    let _ = channel.send(host_events::THEME_CHANGED, json!(resolved_theme));
    let _ = channel.send(host_events::AGENT_CHANGED, agent_state);
    if redacted {
        return;
    }

    let projects = json!(ctx.projects.lock().unwrap().list());
    let bots = json!(ctx.bots.lock().unwrap().list());
    let terminals = json!(ctx.terminals.lock().unwrap().list());
    let connection = json!(ctx.connection.lock().unwrap().clone());
    let agent_profiles = ctx.agent_profiles.lock().unwrap().clone();
    let tasks = ctx
        .snapshots
        .lock()
        .unwrap()
        .get(ewe_core::snapshot::topics::TASKS)
        .unwrap_or_else(|| json!({ "items": [] }));
    let memory = ctx
        .snapshots
        .lock()
        .unwrap()
        .get(ewe_core::snapshot::topics::MEMORY)
        .unwrap_or_else(|| json!({ "projects": {} }));
    let model_families = ctx
        .snapshots
        .lock()
        .unwrap()
        .get(ewe_core::snapshot::topics::MODEL_FAMILIES)
        .unwrap_or_else(|| json!({ "items": [] }));

    let _ = channel.send(host_events::SETTINGS_CHANGED, json!(settings));
    let _ = channel.send(host_events::KEYS_CHANGED, json!(keys));
    let _ = channel.send(host_events::STATE_CHANGED, json!(snap));
    let _ = channel.send(host_events::PROJECTS_CHANGED, projects);
    let _ = channel.send(host_events::BOTS_CHANGED, bots);
    let _ = channel.send(host_events::TERMINALS_CHANGED, terminals);
    let _ = channel.send(host_events::CONNECTION_CHANGED, connection);
    let _ = channel.send(host_events::AGENT_PROFILES_CHANGED, agent_profiles);
    let _ = channel.send(host_events::TASKS_CHANGED, tasks);
    let _ = channel.send(host_events::MEMORY_CHANGED, memory);
    let _ = channel.send(host_events::MODEL_FAMILIES_CHANGED, model_families);
}

/// 增量精准推送：仅当该副本 `LiveReads` 里读过的主题发生变更时才发送 `v1.topics.changed`。
pub fn push_dirty_topics(
    channel: &HostChannel,
    copy_id: CopyId,
    snapshots: &mut LiveSnapshotStore,
) -> bool {
    let dirty = snapshots.changed_topics(copy_id);
    if dirty.is_empty() {
        return false;
    }
    let mut payload = serde_json::Map::new();
    for topic in &dirty {
        let value = snapshots.read(copy_id, topic);
        payload.insert(topic.clone(), value);
    }
    let _ = channel.send(
        host_events::TOPICS_CHANGED,
        json!({
            "copyId": copy_id.0,
            "topics": dirty,
            "values": Value::Object(payload),
        }),
    );
    true
}

pub fn wire_mod_channel(
    channel: &HostChannel,
    copy_id: CopyId,
    storage: Arc<Mutex<CopyStorage>>,
    approved_methods: Arc<Vec<String>>,
    ctx: &PlatformContext,
    tokio_handle: Handle,
) {
    wire_mod_channel_with_observer(
        channel,
        copy_id,
        storage,
        approved_methods,
        ctx,
        tokio_handle,
        None,
    );
}

pub fn wire_mod_channel_with_observer(
    channel: &HostChannel,
    copy_id: CopyId,
    storage: Arc<Mutex<CopyStorage>>,
    approved_methods: Arc<Vec<String>>,
    ctx: &PlatformContext,
    tokio_handle: Handle,
    observer: Option<SlotObserver>,
) {
    let redacted_agent = uses_redacted_agent_projection(&approved_methods);
    // 1. 批量绑定所有注册到统一 HostRegistry 的共享 v1.* 方法
    for method in ctx.registry.method_names() {
        let registry = Arc::clone(&ctx.registry);
        let allowed = Arc::clone(&approved_methods);
        let rt = tokio_handle.clone();
        let method_name = method.clone();
        let obs = observer.clone();
        channel.handle(&method, move |call| {
            let started = Instant::now();
            if !is_host_method_allowed(&method_name, &allowed) {
                if let Some(o) = &obs {
                    o.record_call(&method_name, HostCallOutcome::Denied, started);
                }
                call.reject("ERR_ACCESS_DENIED");
                return;
            }
            let registry = Arc::clone(&registry);
            let m = method_name.clone();
            let payload = call.data().clone();
            let obs = obs.clone();
            rt.spawn(async move {
                match registry.call(&m, payload).await {
                    Ok(val) => {
                        let out = if redacted_agent && m == host_methods::AGENT_ACTIVE_GET {
                            project_agent_session_count(&val)
                        } else {
                            val
                        };
                        if let Some(o) = &obs {
                            o.record_call(&m, HostCallOutcome::Ok, started);
                        }
                        call.resolve(out);
                    }
                    Err(e) => {
                        if let Some(o) = &obs {
                            o.record_call(&m, HostCallOutcome::Failed, started);
                        }
                        call.reject(e.to_string());
                    }
                }
            });
        });
    }

    // 2. 副本级：v1.snapshot.read（读取主题并自动记录到 copy_id 的 LiveReads）
    {
        let snapshots = Arc::clone(&ctx.snapshots);
        let allowed = Arc::clone(&approved_methods);
        let rt = tokio_handle.clone();
        let obs = observer.clone();
        channel.handle(host_methods::SNAPSHOT_READ, move |call| {
            let started = Instant::now();
            if !is_host_method_allowed(host_methods::SNAPSHOT_READ, &allowed) {
                if let Some(o) = &obs {
                    o.record_call(
                        host_methods::SNAPSHOT_READ,
                        HostCallOutcome::Denied,
                        started,
                    );
                }
                call.reject("ERR_ACCESS_DENIED");
                return;
            }
            let snapshots = Arc::clone(&snapshots);
            let allowed = Arc::clone(&allowed);
            let obs = obs.clone();
            rt.spawn(async move {
                let topic = call.data()["topic"].as_str().unwrap_or("");
                if topic.is_empty() {
                    if let Some(o) = &obs {
                        o.record_call(
                            host_methods::SNAPSHOT_READ,
                            HostCallOutcome::Failed,
                            started,
                        );
                    }
                    call.reject("missing topic");
                    return;
                }
                let raw = snapshots.lock().unwrap().read(copy_id, topic);
                match authorize_snapshot_topic(topic, &allowed, raw) {
                    Ok(val) => {
                        if let Some(o) = &obs {
                            o.record_call(
                                host_methods::SNAPSHOT_READ,
                                HostCallOutcome::Ok,
                                started,
                            );
                        }
                        call.resolve(val);
                    }
                    Err(err) => {
                        if let Some(o) = &obs {
                            o.record_call(
                                host_methods::SNAPSHOT_READ,
                                HostCallOutcome::Denied,
                                started,
                            );
                        }
                        call.reject(err.to_string());
                    }
                }
            });
        });
    }

    // 3. 副本级：v1.storage.{get,set,remove}
    {
        let storage = Arc::clone(&storage);
        let allowed = Arc::clone(&approved_methods);
        let rt = tokio_handle.clone();
        let obs = observer.clone();
        channel.handle(host_methods::STORAGE_GET, move |call| {
            let started = Instant::now();
            if !is_host_method_allowed(host_methods::STORAGE_GET, &allowed) {
                if let Some(o) = &obs {
                    o.record_call(host_methods::STORAGE_GET, HostCallOutcome::Denied, started);
                }
                call.reject("ERR_ACCESS_DENIED");
                return;
            }
            let storage = Arc::clone(&storage);
            let obs = obs.clone();
            rt.spawn(async move {
                let key = call.data()["key"].as_str().unwrap_or("");
                let val = storage.lock().unwrap().get(key).unwrap_or(Value::Null);
                if let Some(o) = &obs {
                    o.record_call(host_methods::STORAGE_GET, HostCallOutcome::Ok, started);
                }
                call.resolve(val);
            });
        });
    }
    {
        let storage = Arc::clone(&storage);
        let allowed = Arc::clone(&approved_methods);
        let rt = tokio_handle.clone();
        let obs = observer.clone();
        channel.handle(host_methods::STORAGE_SET, move |call| {
            let started = Instant::now();
            if !is_host_method_allowed(host_methods::STORAGE_SET, &allowed) {
                if let Some(o) = &obs {
                    o.record_call(host_methods::STORAGE_SET, HostCallOutcome::Denied, started);
                }
                call.reject("ERR_ACCESS_DENIED");
                return;
            }
            let storage = Arc::clone(&storage);
            let obs = obs.clone();
            rt.spawn(async move {
                let key = call.data()["key"].as_str().unwrap_or("").to_string();
                let value = call.data().get("value").cloned().unwrap_or(Value::Null);
                if key.is_empty() {
                    if let Some(o) = &obs {
                        o.record_call(host_methods::STORAGE_SET, HostCallOutcome::Failed, started);
                    }
                    call.reject("missing key");
                    return;
                }
                match storage.lock().unwrap().set(key, value) {
                    Ok(()) => {
                        if let Some(o) = &obs {
                            o.record_call(host_methods::STORAGE_SET, HostCallOutcome::Ok, started);
                        }
                        call.resolve(json!({ "ok": true }));
                    }
                    Err(e) => {
                        if let Some(o) = &obs {
                            o.record_call(
                                host_methods::STORAGE_SET,
                                HostCallOutcome::Failed,
                                started,
                            );
                        }
                        call.reject(e.to_string());
                    }
                }
            });
        });
    }
    {
        let storage = Arc::clone(&storage);
        let allowed = Arc::clone(&approved_methods);
        let rt = tokio_handle.clone();
        let obs = observer.clone();
        channel.handle(host_methods::STORAGE_REMOVE, move |call| {
            let started = Instant::now();
            if !is_host_method_allowed(host_methods::STORAGE_REMOVE, &allowed) {
                if let Some(o) = &obs {
                    o.record_call(
                        host_methods::STORAGE_REMOVE,
                        HostCallOutcome::Denied,
                        started,
                    );
                }
                call.reject("ERR_ACCESS_DENIED");
                return;
            }
            let storage = Arc::clone(&storage);
            let obs = obs.clone();
            rt.spawn(async move {
                let key = call.data()["key"].as_str().unwrap_or("");
                match storage.lock().unwrap().remove(key) {
                    Ok(prev) => {
                        if let Some(o) = &obs {
                            o.record_call(
                                host_methods::STORAGE_REMOVE,
                                HostCallOutcome::Ok,
                                started,
                            );
                        }
                        call.resolve(json!({ "removed": prev.is_some() }));
                    }
                    Err(e) => {
                        if let Some(o) = &obs {
                            o.record_call(
                                host_methods::STORAGE_REMOVE,
                                HostCallOutcome::Failed,
                                started,
                            );
                        }
                        call.reject(e.to_string());
                    }
                }
            });
        });
    }

    // 4. 副本级：v1.command.next
    {
        let router = Arc::clone(&ctx.command_router);
        let allowed = Arc::clone(&approved_methods);
        let rt = tokio_handle;
        let obs = observer.clone();
        channel.handle(host_methods::COMMAND_NEXT, move |call| {
            let started = Instant::now();
            if !is_host_method_allowed(host_methods::COMMAND_NEXT, &allowed) {
                if let Some(o) = &obs {
                    o.record_call(host_methods::COMMAND_NEXT, HostCallOutcome::Denied, started);
                }
                call.reject("ERR_ACCESS_DENIED");
                return;
            }
            let router = Arc::clone(&router);
            let obs = obs.clone();
            rt.spawn(async move {
                let next = router
                    .lock()
                    .unwrap()
                    .next_command(copy_id)
                    .unwrap_or(Value::Null);
                if let Some(o) = &obs {
                    o.record_call(host_methods::COMMAND_NEXT, HostCallOutcome::Ok, started);
                }
                call.resolve(next);
            });
        });
    }

    // 5. 只读 DevTools Frame 专用面板总览（不注册到 HostRegistry，仅限内置 `frame/devtools` 槽位）
    if let Some(obs) = observer.filter(|o| o.mod_key == "frame/devtools") {
        let ctx = ctx.clone();
        let allowed = approved_methods;
        channel.handle("v1.devtools.panel.get", move |call| {
            let started = Instant::now();
            if !is_host_method_allowed("v1.devtools.panel.get", &allowed) {
                obs.record_call("v1.devtools.panel.get", HostCallOutcome::Denied, started);
                call.reject("ERR_ACCESS_DENIED");
                return;
            }
            let mut summary = obs.obs.lock().unwrap().panel_summary(60);
            let (active, available, has_error, last_error, authored, effective) = {
                let shell = ctx.shell.lock().unwrap();
                let mut names: Vec<String> = shell.layouts.keys().cloned().collect();
                names.sort();
                (
                    shell.active_layout_name.clone(),
                    names,
                    shell.last_error.is_some(),
                    shell.last_error.clone(),
                    shell.active_layout().root.clone(),
                    shell.effective_layout().root.clone(),
                )
            };
            let absolute = |path: &std::path::Path| std::path::absolute(path).ok();
            let host_platform = if cfg!(target_os = "macos") {
                "macos"
            } else if cfg!(target_os = "windows") {
                "windows"
            } else {
                "desktop"
            };
            let data = json!({
                "enabled": true,
                "runtime": {
                    "instanceId": summary["instanceId"].take(),
                    "hostPlatform": host_platform,
                    "mode": if ctx.dev_defaults { "defaults" } else { "user" },
                    "version": env!("CARGO_PKG_VERSION"),
                    "views": summary["views"].take(),
                    "modules": ctx.registry.module_names(),
                    "registeredHostMethodsCount": ctx.registry.method_names().len(),
                    "paths": {
                        "config": absolute(&ctx.config_dir),
                        "mods": absolute(&ctx.user_mods_dir),
                        "frame": absolute(&ctx.user_frame_dir),
                        "sdk": absolute(&ctx.config_dir.join("ewe.d.ts")),
                    },
                },
                "mods": summary["mods"].take(),
                "layout": {
                    "active": active,
                    "available": available,
                    "hasError": has_error,
                    "lastError": last_error,
                    "authored": authored,
                    "effective": effective,
                },
                "console": {
                    "diagnostics": summary["diagnostics"].take(),
                    "events": summary["events"].take(),
                    "totalDiagnostics": summary["totalDiagnostics"].take(),
                    "totalEvents": summary["totalEvents"].take(),
                },
                "previews": [],
                "tests": [],
            });
            obs.record_call("v1.devtools.panel.get", HostCallOutcome::Ok, started);
            call.resolve(data);
        });
    }
}
