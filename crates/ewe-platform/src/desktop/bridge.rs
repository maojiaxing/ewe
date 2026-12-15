//! 桌面端 `HostChannel` <-> `ewe-core::HostRegistry` 统一异步桥接：
//! - 所有共享 `v1.*` 方法自动从 `HostRegistry` 批量挂载到 `HostChannel`，与 Web 端保持 100% 一致；
//! - 副本级方法（`v1.snapshot.read`、`v1.storage.*`、`v1.command.next`）按 `CopyId` 与 `CopyStorage` 隔离绑定。

use crate::context::PlatformContext;
use ewe_core::{
    copy_store::{CopyId, CopyStorage},
    host::{host_events, host_methods, is_host_method_allowed},
    snapshot::LiveSnapshotStore,
};
use ewe_shell::{
    engine::ShellEngine,
    mods::sdk::{PARAM_THEME_COLORS, PARAM_THEME_META},
};
use nsh_engine::HostChannel;
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex};
use tokio::runtime::Handle;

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
    let (snap, resolved_theme, settings, keys) = {
        let guard = ctx.shell.lock().unwrap();
        (
            guard.snapshot(),
            guard.resolve_theme(),
            guard.settings.clone(),
            guard.keys.clone(),
        )
    };
    let agent_state = ctx.agents.lock().unwrap().active_state_json();
    let projects = json!(ctx.projects.lock().unwrap().list());
    let bots = json!(ctx.bots.lock().unwrap().list());
    let terminals = json!(ctx.terminals.lock().unwrap().list());
    let connection = json!(ctx.connection.lock().unwrap().clone());
    let agent_profiles = ctx.agent_profiles.lock().unwrap().clone();

    let _ = channel.send(host_events::THEME_CHANGED, json!(resolved_theme));
    let _ = channel.send(host_events::SETTINGS_CHANGED, json!(settings));
    let _ = channel.send(host_events::KEYS_CHANGED, json!(keys));
    let _ = channel.send(host_events::STATE_CHANGED, json!(snap));
    let _ = channel.send(host_events::AGENT_CHANGED, agent_state);
    let _ = channel.send(host_events::PROJECTS_CHANGED, projects);
    let _ = channel.send(host_events::BOTS_CHANGED, bots);
    let _ = channel.send(host_events::TERMINALS_CHANGED, terminals);
    let _ = channel.send(host_events::CONNECTION_CHANGED, connection);
    let _ = channel.send(host_events::AGENT_PROFILES_CHANGED, agent_profiles);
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
    // 1. 批量绑定所有注册到统一 HostRegistry 的共享 v1.* 方法
    for method in ctx.registry.method_names() {
        let registry = Arc::clone(&ctx.registry);
        let allowed = Arc::clone(&approved_methods);
        let rt = tokio_handle.clone();
        let method_name = method.clone();
        channel.handle(&method, move |call| {
            if !is_host_method_allowed(&method_name, &allowed) {
                call.reject("ERR_ACCESS_DENIED");
                return;
            }
            let registry = Arc::clone(&registry);
            let m = method_name.clone();
            let payload = call.data().clone();
            rt.spawn(async move {
                match registry.call(&m, payload).await {
                    Ok(val) => call.resolve(val),
                    Err(e) => call.reject(e.to_string()),
                }
            });
        });
    }

    // 2. 副本级：v1.snapshot.read（读取主题并自动记录到 copy_id 的 LiveReads）
    {
        let snapshots = Arc::clone(&ctx.snapshots);
        let allowed = Arc::clone(&approved_methods);
        let rt = tokio_handle.clone();
        channel.handle(host_methods::SNAPSHOT_READ, move |call| {
            if !is_host_method_allowed(host_methods::SNAPSHOT_READ, &allowed) {
                call.reject("ERR_ACCESS_DENIED");
                return;
            }
            let snapshots = Arc::clone(&snapshots);
            rt.spawn(async move {
                let topic = call.data()["topic"].as_str().unwrap_or("");
                if topic.is_empty() {
                    call.reject("missing topic");
                    return;
                }
                let val = snapshots.lock().unwrap().read(copy_id, topic);
                call.resolve(val);
            });
        });
    }

    // 3. 副本级：v1.storage.{get,set,remove}
    {
        let storage = Arc::clone(&storage);
        let allowed = Arc::clone(&approved_methods);
        let rt = tokio_handle.clone();
        channel.handle(host_methods::STORAGE_GET, move |call| {
            if !is_host_method_allowed(host_methods::STORAGE_GET, &allowed) {
                call.reject("ERR_ACCESS_DENIED");
                return;
            }
            let storage = Arc::clone(&storage);
            rt.spawn(async move {
                let key = call.data()["key"].as_str().unwrap_or("");
                let val = storage.lock().unwrap().get(key).unwrap_or(Value::Null);
                call.resolve(val);
            });
        });
    }
    {
        let storage = Arc::clone(&storage);
        let allowed = Arc::clone(&approved_methods);
        let rt = tokio_handle.clone();
        channel.handle(host_methods::STORAGE_SET, move |call| {
            if !is_host_method_allowed(host_methods::STORAGE_SET, &allowed) {
                call.reject("ERR_ACCESS_DENIED");
                return;
            }
            let storage = Arc::clone(&storage);
            rt.spawn(async move {
                let key = call.data()["key"].as_str().unwrap_or("").to_string();
                let value = call.data().get("value").cloned().unwrap_or(Value::Null);
                if key.is_empty() {
                    call.reject("missing key");
                    return;
                }
                match storage.lock().unwrap().set(key, value) {
                    Ok(()) => call.resolve(json!({ "ok": true })),
                    Err(e) => call.reject(e.to_string()),
                }
            });
        });
    }
    {
        let storage = Arc::clone(&storage);
        let allowed = Arc::clone(&approved_methods);
        let rt = tokio_handle.clone();
        channel.handle(host_methods::STORAGE_REMOVE, move |call| {
            if !is_host_method_allowed(host_methods::STORAGE_REMOVE, &allowed) {
                call.reject("ERR_ACCESS_DENIED");
                return;
            }
            let storage = Arc::clone(&storage);
            rt.spawn(async move {
                let key = call.data()["key"].as_str().unwrap_or("");
                match storage.lock().unwrap().remove(key) {
                    Ok(prev) => call.resolve(json!({ "removed": prev.is_some() })),
                    Err(e) => call.reject(e.to_string()),
                }
            });
        });
    }

    // 4. 副本级：v1.command.next
    {
        let router = Arc::clone(&ctx.command_router);
        let allowed = approved_methods;
        let rt = tokio_handle;
        channel.handle(host_methods::COMMAND_NEXT, move |call| {
            if !is_host_method_allowed(host_methods::COMMAND_NEXT, &allowed) {
                call.reject("ERR_ACCESS_DENIED");
                return;
            }
            let router = Arc::clone(&router);
            rt.spawn(async move {
                let next = router
                    .lock()
                    .unwrap()
                    .next_command(copy_id)
                    .unwrap_or(Value::Null);
                call.resolve(next);
            });
        });
    }
}
