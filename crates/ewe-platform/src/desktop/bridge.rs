//! 桌面端 `HostChannel` 薄适配层：启动参数注入、全量/脱敏事件推送与副本级 RPC 鉴权/路由全部委派给
//! `ewe_shell::gateway::ModSessionGateway`。

use crate::context::PlatformContext;
use ewe_core::{
    copy_store::{CopyId, CopyStorage},
    host::{host_events, host_methods},
    snapshot::LiveSnapshotStore,
};
use ewe_shell::{
    devtools::{HostCallOutcome, Observations},
    engine::ShellEngine,
    gateway::{DevToolsPanelProvider, GatewayCallRequest, ModSessionGateway},
};
use nsh_engine::HostChannel;
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::runtime::Handle;

/// 桌面子 Mod 槽位观测上下文：记录 `host.call` 摘要并在收到真实 JS 调用时确认原生挂载。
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

pub fn build_mod_launch_params(shell: &ShellEngine, block_props: &Value) -> Map<String, Value> {
    ModSessionGateway::build_launch_params(shell, block_props)
}

pub fn apply_mod_launch_params(channel: &HostChannel, shell: &ShellEngine, block_props: &Value) {
    channel.set_params(build_mod_launch_params(shell, block_props));
}

pub fn push_state_and_theme(channel: &HostChannel, shell: &ShellEngine) {
    let snap = shell.snapshot();
    let resolved_theme = shell.resolve_theme();
    let _ = channel.send(host_events::STATE_CHANGED, json!(snap));
    let _ = channel.send(host_events::THEME_CHANGED, json!(resolved_theme));
    let _ = channel.send(host_events::SETTINGS_CHANGED, json!(shell.settings));
    let _ = channel.send(host_events::KEYS_CHANGED, json!(shell.keys));
}

pub fn push_full_state(channel: &HostChannel, ctx: &PlatformContext) {
    push_full_state_for_mod(channel, ctx, None);
}

pub fn push_full_state_for_mod(
    channel: &HostChannel,
    ctx: &PlatformContext,
    approved_methods: Option<&[String]>,
) {
    let gateway = ModSessionGateway::new(ctx.gateway_context(), None);
    for (name, payload) in gateway.initial_events(approved_methods, false) {
        let _ = channel.send(name, payload);
    }
}

pub fn push_dirty_topics(
    channel: &HostChannel,
    copy_id: CopyId,
    snapshots: &mut LiveSnapshotStore,
) -> bool {
    let dirty = snapshots.changed_topics(copy_id);
    if dirty.is_empty() {
        return false;
    }
    let mut payload = Map::new();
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
    let panel_provider: Option<DevToolsPanelProvider> = observer
        .as_ref()
        .filter(|o| o.mod_key == "frame/devtools")
        .map(|obs| {
            let ctx = ctx.clone();
            let obs_ref = Arc::clone(&obs.obs);
            Arc::new(move || desktop_devtools_panel_snapshot(&ctx, &obs_ref))
                as DevToolsPanelProvider
        });
    let gateway = Arc::new(ModSessionGateway::new(ctx.gateway_context(), panel_provider));

    let mut methods = ctx.registry.method_names();
    for local in [
        host_methods::SNAPSHOT_READ,
        host_methods::STORAGE_GET,
        host_methods::STORAGE_SET,
        host_methods::STORAGE_REMOVE,
        host_methods::COMMAND_NEXT,
    ] {
        if !methods.iter().any(|m| m == local) {
            methods.push(local.to_string());
        }
    }
    if observer
        .as_ref()
        .is_some_and(|o| o.mod_key == "frame/devtools")
    {
        methods.push("v1.devtools.panel.get".to_string());
    }

    let mod_key: Option<Arc<str>> = observer
        .as_ref()
        .map(|o| Arc::from(o.mod_key.as_str()));
    let copy_key: Arc<str> = observer
        .as_ref()
        .map(|o| Arc::from(o.block_id.as_str()))
        .unwrap_or_else(|| Arc::from("desktop"));

    for method in methods {
        let gateway = Arc::clone(&gateway);
        let allowed = Arc::clone(&approved_methods);
        let storage = Arc::clone(&storage);
        let rt = tokio_handle.clone();
        let method_name = method.clone();
        let obs = observer.clone();
        let mod_key = mod_key.clone();
        let copy_key = Arc::clone(&copy_key);

        channel.handle(&method, move |call| {
            let started = Instant::now();
            let gateway = Arc::clone(&gateway);
            let allowed = Arc::clone(&allowed);
            let storage = Arc::clone(&storage);
            let m = method_name.clone();
            let payload = call.data().clone();
            let obs = obs.clone();
            let mod_key = mod_key.clone();
            let copy_key = Arc::clone(&copy_key);

            rt.spawn(async move {
                let (res, outcome) = gateway
                    .dispatch_call(GatewayCallRequest {
                        method: &m,
                        data: payload,
                        mod_key: mod_key.as_deref(),
                        copy_id,
                        copy_key: &copy_key,
                        allowed_methods: &allowed,
                        copy_storage: Some(storage),
                    })
                    .await;
                if let Some(o) = &obs {
                    o.record_call(&m, outcome, started);
                }
                match res {
                    Ok(val) => call.resolve(val),
                    Err(err) => call.reject(err),
                }
            });
        });
    }
}

fn desktop_devtools_panel_snapshot(ctx: &PlatformContext, obs: &Mutex<Observations>) -> Value {
    let mut summary = obs.lock().unwrap().panel_summary(60);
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
    json!({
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
    })
}
