//! 桌面端 `HostChannel` 薄适配层：启动参数注入、全量/脱敏事件推送与副本级 RPC 鉴权/路由全部委派给
//! `ewe_shell::gateway::ModSessionGateway`。

use crate::context::PlatformContext;
use crate::desktop::renderer;
use ewe_core::{
    copy_store::{CopyId, CopyStorage},
    host::{host_events, host_methods, uses_redacted_agent_projection},
    snapshot::LiveSnapshotStore,
};
use ewe_shell::{
    devtools::{HostCallOutcome, Observations},
    engine::ShellEngine,
    gateway::{DevToolsPanelProvider, GatewayCallRequest, ModSessionGateway, WebEventCursor},
};
use nsh_engine::HostChannel;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::runtime::Handle;

/// 当前挂载在桌面视图树中的单个活跃子 Mod 通道登记项。
/// 通过 `slot_token` 区分同一 `instance_id` 的不同槽位生命周期，避免布局切换时的析构乱序误删新槽位。
#[derive(Clone)]
pub struct ActiveModChannel {
    pub slot_token: u64,
    pub copy_id: CopyId,
    pub channel: HostChannel,
    pub approved_methods: Arc<Vec<String>>,
}

/// 跨线程可读的活跃子 Mod `HostChannel` 注册表（停靠/关闭弹窗时会移出，避免向隐藏视图空转广播）。
pub type ActiveModChannels = Arc<Mutex<HashMap<String, ActiveModChannel>>>;

/// 登记活跃子 Mod 通道；返回 `true` 表示该 `instance_id` 此前未处于活跃广播集（例如从停靠态重新打开）。
pub fn register_active_channel(
    channels: &ActiveModChannels,
    instance_id: &str,
    entry: ActiveModChannel,
) -> bool {
    channels
        .lock()
        .unwrap()
        .insert(instance_id.to_owned(), entry)
        .is_none()
}

/// 槽位卸载/停靠时仅移除匹配自身 `slot_token` 的活跃登记项，防止布局切换期间旧槽位误删新槽位。
pub fn unregister_active_channel(
    channels: &ActiveModChannels,
    instance_id: &str,
    slot_token: u64,
) -> bool {
    let mut map = channels.lock().unwrap();
    if map
        .get(instance_id)
        .is_some_and(|cur| cur.slot_token == slot_token)
    {
        map.remove(instance_id);
        true
    } else {
        false
    }
}

/// 每轮合并广播仅计算一次增量脏事件，并按各活跃子 Mod 的脱敏策略分发（已停靠/关闭弹窗不接收广播）。
pub fn push_dirty_desktop_state(
    gateway: &ModSessionGateway,
    cursor: &mut WebEventCursor,
    ctx: &PlatformContext,
    active_channels: &ActiveModChannels,
) -> usize {
    let dirty_events = gateway.dirty_desktop_events(cursor);
    let channels: Vec<ActiveModChannel> = active_channels
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();
    if channels.is_empty() {
        return 0;
    }

    let mut sent_events = 0usize;
    if !dirty_events.is_empty() {
        let mut redacted_cache: Option<Vec<(&'static str, Value)>> = None;
        for entry in &channels {
            let is_redacted = uses_redacted_agent_projection(&entry.approved_methods);
            let slice: &[(&'static str, Value)] = if is_redacted {
                redacted_cache.get_or_insert_with(|| {
                    ModSessionGateway::project_events_for_mod(
                        &dirty_events,
                        Some(entry.approved_methods.as_slice()),
                    )
                })
            } else {
                &dirty_events
            };
            for (name, payload) in slice {
                let _ = entry.channel.send(*name, payload.clone());
                sent_events += 1;
            }
        }
    }

    let mut snaps = ctx.snapshots.lock().unwrap();
    for entry in &channels {
        if push_dirty_topics(&entry.channel, entry.copy_id, &mut snaps) {
            sent_events += 1;
        }
    }
    sent_events
}

/// 启动桌面端状态同步后台任务：使用 `try_recv()` 合并突发通知，并向宿主与全部活跃子 Mod 增量推送脏事件。
pub fn spawn_desktop_state_sync(
    ctx: PlatformContext,
    active_channels: ActiveModChannels,
    host_channel: HostChannel,
    tokio_handle: &Handle,
) -> tokio::task::JoinHandle<()> {
    let mut rx = ctx.state_tx.subscribe();
    let gateway = ModSessionGateway::new(ctx.gateway_context(), None);
    let mut cursor = WebEventCursor::default();
    // 预热游标版本号基线：各子 Mod 挂载/复挂时会自行全量同步，后续首批流式通知即可直接走单主题增量推送。
    let _ = gateway.dirty_desktop_events(&mut cursor);

    tokio_handle.spawn(async move {
        loop {
            match rx.recv().await {
                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    loop {
                        match rx.try_recv() {
                            Ok(()) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                                continue;
                            }
                            Err(
                                tokio::sync::broadcast::error::TryRecvError::Empty
                                | tokio::sync::broadcast::error::TryRecvError::Closed,
                            ) => break,
                        }
                    }
                    let _ = host_channel.send(renderer::HOST_REFRESH_EVENT, json!(null));
                    let _ = push_dirty_desktop_state(&gateway, &mut cursor, &ctx, &active_channels);
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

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
                let res = dispatch_desktop_call(
                    &gateway,
                    &m,
                    payload,
                    mod_key.as_deref(),
                    copy_id,
                    &copy_key,
                    &allowed,
                    storage,
                    obs.as_ref(),
                    started,
                )
                .await;
                match res {
                    Ok(val) => call.resolve(val),
                    Err(err) => call.reject(err),
                }
            });
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_desktop_call(
    gateway: &ModSessionGateway,
    method: &str,
    data: Value,
    mod_key: Option<&str>,
    copy_id: CopyId,
    copy_key: &str,
    allowed_methods: &[String],
    copy_storage: Arc<Mutex<CopyStorage>>,
    observer: Option<&SlotObserver>,
    started: Instant,
) -> Result<Value, String> {
    let (res, outcome) = gateway
        .dispatch_call(GatewayCallRequest {
            method,
            data,
            mod_key,
            copy_id,
            copy_key,
            allowed_methods,
            copy_storage: Some(copy_storage),
        })
        .await;
    if let Some(o) = observer {
        o.record_call(method, outcome, started);
    }
    res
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

#[cfg(test)]
mod tests {
    use super::*;
    use ewe_core::snapshot::topics;
    use ewe_shell::devtools::{Slot, State};
    use std::path::Path;

    fn test_ctx(root: &Path) -> PlatformContext {
        PlatformContext::test_fixture(root)
    }

    #[test]
    fn build_and_apply_mod_launch_params_inject_theme_and_props() {
        let root = std::env::temp_dir().join(format!("ewe-desk-bridge-params-{}", ulid::Ulid::new()));
        let ctx = test_ctx(&root);
        let shell = ctx.shell.lock().unwrap();
        let channel = HostChannel::new();

        apply_mod_launch_params(&channel, &shell, &json!({ "tab": "keys", "count": 3 }));
        let params = channel.params();
        assert!(params.contains_key(ewe_shell::mods::sdk::PARAM_THEME_COLORS));
        assert!(params.contains_key(ewe_shell::mods::sdk::PARAM_THEME_META));
        assert_eq!(params.get("tab"), Some(&json!("keys")));
        assert_eq!(params.get("count"), Some(&json!(3)));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn push_dirty_topics_tracks_incremental_changes_per_copy() {
        let channel = HostChannel::new();
        let mut snapshots = LiveSnapshotStore::new();
        let copy_a = CopyId(1);
        let copy_b = CopyId(2);

        // 两个副本先通过 read 订阅 TERMINALS 主题，未变更前不推送
        let _ = snapshots.read(copy_a, topics::TERMINALS);
        let _ = snapshots.read(copy_b, topics::TERMINALS);
        assert!(!push_dirty_topics(&channel, copy_a, &mut snapshots));

        snapshots.publish(topics::TERMINALS, json!({ "items": ["t1"] }));
        assert!(push_dirty_topics(&channel, copy_a, &mut snapshots));
        // 再次拉取无新变化时返回 false，同时另一个副本 copy_b 仍应收到脏主题
        assert!(!push_dirty_topics(&channel, copy_a, &mut snapshots));
        assert!(push_dirty_topics(&channel, copy_b, &mut snapshots));
        assert!(!push_dirty_topics(&channel, copy_b, &mut snapshots));
    }

    #[test]
    fn slot_observer_confirms_mount_and_records_allowed_and_denied_calls() {
        let obs = Arc::new(Mutex::new(Observations::new(
            "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
            vec![host_methods::AGENT_ACTIVE_GET.into()],
        )));
        {
            let mut g = obs.lock().unwrap();
            g.connect_with_platform("desk-1", "macos");
            let rev = g.source("toolbox", "fp-1");
            assert!(g.built("toolbox", &rev, "0.1.0"));
            g.receive(
                "desk-1",
                Slot::new(
                    "desk-1".into(),
                    "panel-toolbox".into(),
                    "toolbox".into(),
                    1,
                    Some(rev),
                    State::Loading,
                    true,
                    300.0,
                    500.0,
                ),
            );
        }
        let rev = obs
            .lock()
            .unwrap()
            .inspect("desk-1", "panel-toolbox", "toolbox")["builtRevision"]
            .as_str()
            .map(str::to_string);
        let observer = SlotObserver {
            obs: Arc::clone(&obs),
            view_id: "desk-1".into(),
            block_id: "panel-toolbox".into(),
            mod_key: "toolbox".into(),
            load_id: 1,
            revision: rev,
        };

        observer.record_call(
            host_methods::AGENT_ACTIVE_GET,
            HostCallOutcome::Ok,
            Instant::now(),
        );
        observer.record_call(
            host_methods::AGENT_SEND,
            HostCallOutcome::Denied,
            Instant::now(),
        );

        let g = obs.lock().unwrap();
        let inspected = g.inspect("desk-1", "panel-toolbox", "toolbox");
        assert_eq!(inspected["instance"]["state"], "mounted");

        let events = g.events("desk-1", "panel-toolbox", "toolbox", 0);
        let items = events["items"].as_array().unwrap();
        assert!(items.iter().any(|e| {
            e["kind"] == "host.call"
                && e["method"] == host_methods::AGENT_ACTIVE_GET
                && e["allowed"] == true
                && e["status"] == "ok"
        }));
        assert!(items.iter().any(|e| {
            e["kind"] == "host.call" && e["allowed"] == false && e["status"] == "denied"
        }));
    }

    #[tokio::test]
    async fn desktop_dispatch_enforces_allowlist_and_devtools_panel_boundary() {
        let root = std::env::temp_dir().join(format!("ewe-desk-bridge-gw-{}", ulid::Ulid::new()));
        let ctx = test_ctx(&root);
        let obs = Arc::new(Mutex::new(Observations::new(
            "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
            vec![],
        )));
        obs.lock().unwrap().connect_with_platform("desk-1", "macos");

        let panel_ctx = ctx.clone();
        let panel_obs = Arc::clone(&obs);
        let panel_provider: DevToolsPanelProvider =
            Arc::new(move || desktop_devtools_panel_snapshot(&panel_ctx, &panel_obs));
        let gateway = ModSessionGateway::new(ctx.gateway_context(), Some(panel_provider));
        let storage = Arc::new(Mutex::new(
            CopyStorage::open(&ctx.data_dir, "toolbox", &json!({})).unwrap(),
        ));

        // 1. 普通 Mod 调用未在白名单中的方法必须被拒绝
        let denied = dispatch_desktop_call(
            &gateway,
            host_methods::AGENT_SEND,
            json!({ "text": "sneaky" }),
            Some("toolbox"),
            CopyId(1),
            "panel-toolbox",
            &[host_methods::STORAGE_GET.into()],
            Arc::clone(&storage),
            None,
            Instant::now(),
        )
        .await;
        assert!(denied.is_err(), "unapproved host method must be rejected");

        // 2. 普通 Mod 即使声明也不得调用 v1.devtools.panel.get；仅 frame/devtools 可读取
        let denied_panel = dispatch_desktop_call(
            &gateway,
            "v1.devtools.panel.get",
            json!({}),
            Some("toolbox"),
            CopyId(1),
            "panel-toolbox",
            &["v1.devtools.panel.get".into()],
            Arc::clone(&storage),
            None,
            Instant::now(),
        )
        .await;
        assert!(denied_panel.is_err(), "non-devtools mod must not read devtools panel");

        let allowed_panel = dispatch_desktop_call(
            &gateway,
            "v1.devtools.panel.get",
            json!({}),
            Some("frame/devtools"),
            CopyId(2),
            "frame-devtools",
            &["v1.devtools.panel.get".into()],
            Arc::clone(&storage),
            None,
            Instant::now(),
        )
        .await
        .expect("frame/devtools should read panel snapshot");
        assert_eq!(allowed_panel["enabled"], true);
        assert_eq!(allowed_panel["layout"]["active"], "main");

        // 3. 验证 wire_mod_channel_with_observer 可正常绑定到 HostChannel 且不 panic
        let channel = HostChannel::new();
        wire_mod_channel_with_observer(
            &channel,
            CopyId(3),
            storage,
            Arc::new(vec![host_methods::STORAGE_GET.into()]),
            &ctx,
            tokio::runtime::Handle::current(),
            None,
        );
        push_full_state_for_mod(&channel, &ctx, Some(&[host_methods::AGENT_HISTORY.into()]));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn active_channels_unregister_parked_popups_and_guard_slot_token() {
        let root = std::env::temp_dir().join(format!("ewe-desk-active-ch-{}", ulid::Ulid::new()));
        let ctx = test_ctx(&root);
        let gateway = ModSessionGateway::new(ctx.gateway_context(), None);
        let mut cursor = WebEventCursor::default();
        let _ = gateway.dirty_desktop_events(&mut cursor);

        let channels: ActiveModChannels = Arc::new(Mutex::new(HashMap::new()));
        let ch_conv = HostChannel::new();
        let ch_modal = HostChannel::new();

        // 首次注册返回 true（此前未在活跃集合）
        assert!(register_active_channel(
            &channels,
            "conversation",
            ActiveModChannel {
                slot_token: 1,
                copy_id: CopyId(10),
                channel: ch_conv.clone(),
                approved_methods: Arc::new(vec![host_methods::AGENT_HISTORY.into()]),
            },
        ));
        assert!(register_active_channel(
            &channels,
            "frame-settings",
            ActiveModChannel {
                slot_token: 2,
                copy_id: CopyId(11),
                channel: ch_modal.clone(),
                approved_methods: Arc::new(vec![host_methods::SETTINGS_GET.into()]),
            },
        ));

        // 布局切换新槽位（token=3）先挂载，再析构旧槽位（token=1）不得误删新槽位
        assert!(!register_active_channel(
            &channels,
            "conversation",
            ActiveModChannel {
                slot_token: 3,
                copy_id: CopyId(10),
                channel: ch_conv.clone(),
                approved_methods: Arc::new(vec![host_methods::AGENT_HISTORY.into()]),
            },
        ));
        assert!(!unregister_active_channel(&channels, "conversation", 1));
        assert!(channels.lock().unwrap().contains_key("conversation"));

        // 关闭弹窗（token=2 析构）后应从活跃集合移除，流式更新仅向活跃的 1 个 Mod 发送 1 条增量事件
        assert!(unregister_active_channel(&channels, "frame-settings", 2));
        assert!(!channels.lock().unwrap().contains_key("frame-settings"));

        {
            let mut ag = ctx.agents.lock().unwrap();
            let (tid, _) = ag.record_user_turn("s1", None, None, "hi".into());
            ag.append_assistant_delta("s1", &tid, "chunk");
            ag.sync_snapshot(&mut ctx.snapshots.lock().unwrap());
        }
        let sent = push_dirty_desktop_state(&gateway, &mut cursor, &ctx, &channels);
        assert_eq!(
            sent, 1,
            "only the single active mod should receive the single AGENT_CHANGED delta"
        );

        // 无新变更时零发送
        assert_eq!(
            push_dirty_desktop_state(&gateway, &mut cursor, &ctx, &channels),
            0
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn spawn_desktop_state_sync_coalesces_burst_notifications() {
        let root = std::env::temp_dir().join(format!("ewe-desk-burst-{}", ulid::Ulid::new()));
        let ctx = test_ctx(&root);
        let channels: ActiveModChannels = Arc::new(Mutex::new(HashMap::new()));
        let host_channel = HostChannel::new();
        let mod_channel = HostChannel::new();
        register_active_channel(
            &channels,
            "conversation",
            ActiveModChannel {
                slot_token: 1,
                copy_id: CopyId(20),
                channel: mod_channel,
                approved_methods: Arc::new(vec![host_methods::AGENT_HISTORY.into()]),
            },
        );

        let handle = spawn_desktop_state_sync(
            ctx.clone(),
            Arc::clone(&channels),
            host_channel,
            &tokio::runtime::Handle::current(),
        );

        // 连续突发 20 次流式更新与通知，任务不应崩溃或卡死
        for idx in 0..20 {
            {
                let mut ag = ctx.agents.lock().unwrap();
                let (tid, _) = ag.record_user_turn("burst-1", None, None, format!("msg-{idx}"));
                ag.append_assistant_delta("burst-1", &tid, "delta");
                ag.sync_snapshot(&mut ctx.snapshots.lock().unwrap());
            }
            let _ = ctx.state_tx.send(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        handle.abort();

        let _ = std::fs::remove_dir_all(&root);
    }
}
