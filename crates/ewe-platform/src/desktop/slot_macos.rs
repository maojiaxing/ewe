//! macOS 端 `host.mod_slot` 原生槽位（nsh-platform-macos 0.9.0，默认内联挂载）：
//! - 在宿主 `Components` 注册 `host.mod_slot` 与 `host.tab_pane_host`；
//! - 按 `instanceId` 通过 `ModInstancePool` 复用子 `AppView`（空 `Components` 隔离 + `Limits` + `Capabilities`）；
//! - 挂载时返回包装 `NSView`，收到 `instanceId` + `modName` 后将子 `AppView` 的 `NSView` 嵌入填满；
//! - 卸载（布局切换 / 弹窗关闭）时仅 `removeFromSuperview()` 不销毁引擎，保留 QuickJS 运行态。

#![cfg(target_os = "macos")]

use crate::context::PlatformContext;
use crate::desktop::bridge;
use crate::desktop::mod_registry::DesktopModRegistry;
use ewe_core::copy_store::CopyId;
use ewe_shell::mods::{builder::BuiltMod, pool::ModInstancePool};
use nsh_engine::{HostChannel, verify_package};
use nsh_package::TrustStore;
use nsh_platform_macos::{
    App, AppOptions, AppView, AssetBase, ComponentContext, Components, Limits, NativeComponent,
    objc2::{MainThreadMarker, MainThreadOnly, rc::Retained},
    objc2_app_kit::{NSAutoresizingMaskOptions, NSView},
    objc2_foundation::{NSPoint, NSRect, NSSize},
};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use tokio::runtime::Handle;

/// 跨线程可读的活跃子 Mod `HostChannel` 注册表（供 Tokio 状态广播任务推送增量/全量事件）。
pub type ActiveModChannels = Arc<Mutex<HashMap<String, (CopyId, HostChannel)>>>;

/// 池化保活的 macOS 子 Mod 运行实例句柄。
pub struct MacModView {
    pub app_view: Rc<AppView>,
    pub channel: HostChannel,
    pub build_number: u64,
}

/// 主线程共享的 Mod 槽位运行时上下文。
pub struct MacSlotRuntime {
    pub ctx: PlatformContext,
    pub mods: Arc<DesktopModRegistry>,
    pub trust_store: TrustStore,
    pub assets_root: PathBuf,
    pub tokio_handle: Handle,
    pub pool: ModInstancePool<MacModView>,
    pub active_channels: ActiveModChannels,
}

impl MacSlotRuntime {
    pub fn new(
        ctx: PlatformContext,
        mods: Arc<DesktopModRegistry>,
        trust_store: TrustStore,
        tokio_handle: Handle,
        active_channels: ActiveModChannels,
    ) -> Self {
        let assets_root = ctx.paths.packages_cache_dir().join("assets");
        let pool = ModInstancePool::new(ctx.paths.mods_data_dir());
        Self {
            ctx,
            mods,
            trust_store,
            assets_root,
            tokio_handle,
            pool,
            active_channels,
        }
    }

    /// 退出宿主时停止所有保活中的子 Mod 引擎。
    pub fn stop_all(&self) {
        self.pool.for_each(|inst| {
            inst.view.app_view.stop();
        });
        if let Ok(mut map) = self.active_channels.lock() {
            map.clear();
        }
    }
}

fn approved_host_methods(built: &BuiltMod) -> Vec<String> {
    ewe_core::host::approved_host_methods(&built.declared_caps)
}

fn make_container_view(mtm: MainThreadMarker) -> Retained<NSView> {
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0));
    let view = NSView::initWithFrame(NSView::alloc(mtm), frame);
    view.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    view.setWantsLayer(true);
    view
}

struct MacModSlot {
    mtm: MainThreadMarker,
    runtime: Rc<MacSlotRuntime>,
    container: Retained<NSView>,
    instance_id: Option<String>,
    mod_name: Option<String>,
    mod_build: u64,
    props: Value,
    mounted_key: Option<(String, String, u64)>,
    attached_view: Option<Retained<NSView>>,
}

impl MacModSlot {
    fn new(mtm: MainThreadMarker, runtime: Rc<MacSlotRuntime>) -> Self {
        Self {
            mtm,
            runtime,
            container: make_container_view(mtm),
            instance_id: None,
            mod_name: None,
            mod_build: 0,
            props: Value::Object(Default::default()),
            mounted_key: None,
            attached_view: None,
        }
    }

    fn ensure_mounted(&mut self) {
        let (Some(instance_id), Some(mod_name)) =
            (self.instance_id.clone(), self.mod_name.clone())
        else {
            return;
        };

        let latest_build = self.runtime.mods.build_number(&mod_name).max(self.mod_build);
        let target_key = (instance_id.clone(), mod_name.clone(), latest_build);
        if self.mounted_key.as_ref() == Some(&target_key) {
            return;
        }

        // 若该 Mod 已热重编出新 build_number，先停止并驱逐旧池化实例再加载新 .nshpkg
        if let Some((_, _, prev_build)) = &self.mounted_key
            && *prev_build != latest_build
        {
            let mut snaps = self.runtime.ctx.snapshots.lock().unwrap();
            let mut router = self.runtime.ctx.command_router.lock().unwrap();
            if let Some(old) = self.runtime.pool.remove(&instance_id, &mut snaps, &mut router) {
                old.view.app_view.stop();
                self.runtime.active_channels.lock().unwrap().remove(&instance_id);
                log::info!(
                    "[mod-slot] 热重载 `{mod_name}` (instanceId={instance_id}, build {} -> {})",
                    prev_build,
                    latest_build
                );
            }
        }

        // 若旧槽位挂载了其他视图，先 detach
        if let Some(prev) = self.attached_view.take() {
            prev.removeFromSuperview();
        }

        let mtm = self.mtm;
        let runtime = Rc::clone(&self.runtime);
        let bounds = self.container.bounds();
        let props = self.props.clone();

        let inst = match runtime.pool.get_or_spawn(
            &instance_id,
            &mod_name,
            props.clone(),
            |copy_id, storage| {
                let entry = runtime
                    .mods
                    .get(&mod_name)
                    .ok_or_else(|| anyhow::anyhow!("未找到已构建 Mod `{mod_name}`"))?;
                let built = &entry.built;
                let pkg_bytes = fs::read(&built.pkg_path)?;
                let loaded = verify_package(&runtime.trust_store, &pkg_bytes, &runtime.assets_root)
                    .map_err(|e| anyhow::anyhow!("校验 Mod 包 `{mod_name}` 失败: {e}"))?;

                let channel = HostChannel::default();
                {
                    let shell = runtime.ctx.shell.lock().unwrap();
                    bridge::apply_mod_launch_params(&channel, &shell, &props);
                }

                let approved = Arc::new(approved_host_methods(built));
                bridge::wire_mod_channel(
                    &channel,
                    copy_id,
                    storage,
                    approved,
                    &runtime.ctx,
                    runtime.tokio_handle.clone(),
                );

                let init_w = bounds.size.width.max(1.0) as i32;
                let init_h = bounds.size.height.max(1.0) as i32;
                let child_opts = AppOptions {
                    app_id: built.mod_id.clone(),
                    title: built.folder_name.clone(),
                    size: (init_w, init_h),
                    asset_base: Some(AssetBase::Directory(loaded.assets)),
                    // 空 Components 隔离：子 Mod 无法递归挂载宿主 native 组件
                    components: Components::default(),
                    limits: Limits::default(),
                    data_dir: Some(runtime.ctx.data_dir.join("mods").join(&built.folder_name)),
                    host: channel.clone(),
                    ..AppOptions::default()
                };

                let app_view = AppView::new(mtm, child_opts);
                app_view.load(App::Js(loaded.bundle));
                bridge::push_full_state(&channel, &runtime.ctx);

                runtime
                    .active_channels
                    .lock()
                    .unwrap()
                    .insert(instance_id.clone(), (copy_id, channel.clone()));

                log::info!(
                    "[mod-slot] 已挂载 `{mod_name}` (instanceId={instance_id}, copyId={})",
                    copy_id.0
                );

                Ok(MacModView {
                    app_view,
                    channel,
                    build_number: entry.build_number,
                })
            },
        ) {
            Ok(inst) => inst,
            Err(err) => {
                log::error!("[mod-slot] 启动 Mod `{mod_name}` ({instance_id}) 失败: {err}");
                return;
            }
        };

        let child_ns = inst.view.app_view.view();
        child_ns.removeFromSuperview();
        child_ns.setFrame(self.container.bounds());
        child_ns.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        self.container.addSubview(&child_ns);
        self.attached_view = Some(child_ns);
        self.mounted_key = Some(target_key);
    }
}

impl NativeComponent for MacModSlot {
    fn view(&self) -> Retained<NSView> {
        self.container.clone()
    }

    fn set_prop(&mut self, name: &str, value: Option<&Value>) {
        match name {
            "instanceId" => {
                self.instance_id = value.and_then(|v| v.as_str()).map(str::to_owned);
                self.ensure_mounted();
            }
            "modName" => {
                self.mod_name = value.and_then(|v| v.as_str()).map(str::to_owned);
                self.ensure_mounted();
            }
            "modBuild" => {
                self.mod_build = value.and_then(|v| v.as_u64()).unwrap_or(0);
                self.ensure_mounted();
            }
            "propsJson" => {
                if let Some(raw) = value.and_then(|v| v.as_str())
                    && let Ok(parsed) = serde_json::from_str::<Value>(raw)
                {
                    self.props = parsed;
                }
            }
            _ => {}
        }
    }
}

impl Drop for MacModSlot {
    fn drop(&mut self) {
        if let Some(child_ns) = self.attached_view.take() {
            // 卸载时仅 detach 不 destroy，保活子 Mod 引擎实例
            child_ns.removeFromSuperview();
        }
    }
}

/// `host.tab_pane_host` 占位原生视图（避免含 Tab 块的布局触发未知组件告警）。
struct MacTabPanePlaceholder {
    container: Retained<NSView>,
}

impl NativeComponent for MacTabPanePlaceholder {
    fn view(&self) -> Retained<NSView> {
        self.container.clone()
    }

    fn set_prop(&mut self, _name: &str, _value: Option<&Value>) {}
}

/// 在宿主 `Components` 上注册 `host.mod_slot` 与 `host.tab_pane_host`。
/// 注意：只注册在宿主窗口的 `AppOptions.components` 上，不调用全局 `set_components`，
/// 从而保持子 Mod `AppView` 默认空 `Components` 隔离。
pub fn register_mod_slot_macos(components: &Components, runtime: Rc<MacSlotRuntime>) {
    let slot_rt = Rc::clone(&runtime);
    components.register(
        "host.mod_slot",
        Rc::new(move |_ctx: ComponentContext| {
            let mtm = MainThreadMarker::new().expect("host.mod_slot must run on macOS main thread");
            Box::new(MacModSlot::new(mtm, Rc::clone(&slot_rt)))
        }),
    );

    components.register(
        "host.tab_pane_host",
        Rc::new(move |_ctx: ComponentContext| {
            let mtm =
                MainThreadMarker::new().expect("host.tab_pane_host must run on macOS main thread");
            Box::new(MacTabPanePlaceholder {
                container: make_container_view(mtm),
            })
        }),
    );
}
