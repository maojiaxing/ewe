//! macOS 端 `host.mod_slot` 原生槽位（nsh-platform-macos 0.10.1，默认内联挂载）：
//! - 在宿主 `Components` 注册 `host.mod_slot` 与 `host.tab_pane_host`；
//! - 按 `instanceId` 通过 `ModInstancePool` 复用子 `AppView`（空 `Components` 隔离 + `Limits` + `Capabilities`）；
//! - 挂载时返回包装 `NSView`，收到 `instanceId` + `modName` 后将子 `AppView` 的 `NSView` 嵌入填满；
//! - 卸载（布局切换 / 弹窗关闭）时仅 `removeFromSuperview()` 不销毁引擎，保留 QuickJS 运行态。

#![cfg(target_os = "macos")]

use crate::context::PlatformContext;
use crate::desktop::bridge::{self, ActiveModChannel, ActiveModChannels, SlotObserver};
use crate::desktop::mod_registry::DesktopModRegistry;
use ewe_shell::devtools::{Observations, Slot, State};
use ewe_shell::mods::{
    builder::BuiltMod,
    pool::{ModInstancePool, ModViewBuild},
};
use nsh_engine::{HostChannel, verify_package};
use nsh_package::TrustStore;
use nsh_platform_macos::{
    App, AppOptions, AppView, AssetBase, ComponentContext, Components, Limits, NativeComponent,
    objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained},
    objc2_app_kit::{NSAutoresizingMaskOptions, NSView},
    objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize},
};
use serde_json::Value;
use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use tokio::runtime::Handle;

/// 池化保活的 macOS 子 Mod 运行实例句柄。
pub struct MacModView {
    pub app_view: Rc<AppView>,
    pub channel: HostChannel,
    pub approved_methods: Arc<Vec<String>>,
    pub build_number: u64,
    pub revision: Option<String>,
    pub load_id: u64,
}

impl ModViewBuild for MacModView {
    fn build_number(&self) -> u64 {
        self.build_number
    }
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
    pub obs: Option<(Arc<Mutex<Observations>>, String)>,
    next_load_id: AtomicU64,
    next_slot_token: AtomicU64,
}

impl MacSlotRuntime {
    pub fn new(
        ctx: PlatformContext,
        mods: Arc<DesktopModRegistry>,
        trust_store: TrustStore,
        tokio_handle: Handle,
        active_channels: ActiveModChannels,
        obs: Option<(Arc<Mutex<Observations>>, String)>,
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
            obs,
            next_load_id: AtomicU64::new(1),
            next_slot_token: AtomicU64::new(1),
        }
    }

    fn alloc_load_id(&self) -> u64 {
        self.next_load_id.fetch_add(1, Ordering::Relaxed)
    }

    fn alloc_slot_token(&self) -> u64 {
        self.next_slot_token.fetch_add(1, Ordering::Relaxed)
    }

    fn report_slot(
        &self,
        block_id: &str,
        mod_key: &str,
        load_id: u64,
        revision: Option<String>,
        state: State,
        visible: bool,
        width: f64,
        height: f64,
    ) {
        if let Some((obs, view_id)) = &self.obs {
            obs.lock().unwrap().receive(
                view_id,
                Slot::new(
                    view_id.clone(),
                    block_id.to_owned(),
                    mod_key.to_owned(),
                    load_id,
                    revision,
                    state,
                    visible,
                    width.max(0.0),
                    height.max(0.0),
                ),
            );
        }
    }

    fn report_mount_error(
        &self,
        block_id: &str,
        mod_key: &str,
        load_id: u64,
        revision: Option<&str>,
        message: &str,
    ) {
        if let Some((obs, view_id)) = &self.obs {
            obs.lock()
                .unwrap()
                .record_mount_error(view_id, block_id, mod_key, load_id, revision, message);
        }
    }

    /// 读取当前观测里该槽位已确认的状态，避免几何回执把 `Mounted` 降级回 `Loading`。
    fn observed_slot_state(&self, block_id: &str, mod_key: &str, load_id: u64) -> State {
        let Some((obs, view_id)) = &self.obs else {
            return State::Loading;
        };
        let info = obs.lock().unwrap().inspect(view_id, block_id, mod_key);
        let inst = &info["instance"];
        if inst["loadId"].as_u64() != Some(load_id) {
            return State::Loading;
        }
        match inst["state"].as_str() {
            Some("mounted") => State::Mounted,
            Some("runtime_error") => State::RuntimeError,
            _ => State::Loading,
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

/// 单个槽位当前上报依据（`set_prop` 与容器几何回调共享）。
#[derive(Default)]
struct SlotGeometryState {
    runtime: Option<Rc<MacSlotRuntime>>,
    instance_id: Option<String>,
    mod_name: Option<String>,
    load_id: u64,
    revision: Option<String>,
}

impl SlotGeometryState {
    /// 用容器当前真实 bounds 与窗口/隐藏状态刷新观测回执。
    /// 原生挂载第一次回调发生在布局前（baseline 0×0、未入窗口），只有后续
    /// `viewDidMoveToWindow` / `setFrameSize:` 才能拿到真实几何与可见性。
    fn refresh(&self, container: &NSView) {
        let (Some(runtime), Some(instance_id), Some(mod_name)) =
            (&self.runtime, &self.instance_id, &self.mod_name)
        else {
            return;
        };
        if self.load_id == 0 {
            return;
        }
        let bounds = container.bounds();
        let visible = container.window().is_some() && !container.isHiddenOrHasHiddenAncestor();
        let state = runtime.observed_slot_state(instance_id, mod_name, self.load_id);
        runtime.report_slot(
            instance_id,
            mod_name,
            self.load_id,
            self.revision.clone(),
            state,
            visible,
            bounds.size.width,
            bounds.size.height,
        );
    }
}

define_class!(
    /// 带几何/窗口回调的槽位容器视图。
    /// 仅覆写 AppKit 通知方法，不改变 NSH 自身的布局与事件处理。
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Rc<RefCell<SlotGeometryState>>]
    #[name = "EweModSlotContainerView"]
    struct SlotContainerView;

    unsafe impl NSObjectProtocol for SlotContainerView {}

    impl SlotContainerView {
        #[unsafe(method(viewDidMoveToWindow))]
        fn view_did_move_to_window(&self) {
            // SAFETY: NSView 自身的窗口变更通知，仅在主线程调用。
            unsafe { let _: () = msg_send![super(self), viewDidMoveToWindow]; }
            self.ivars().borrow().refresh(self);
        }

        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            // SAFETY: NSView 自身的尺寸设置，仅在主线程调用。
            unsafe { let _: () = msg_send![super(self), setFrameSize: size]; }
            self.ivars().borrow().refresh(self);
        }
    }
);

fn make_slot_container_view(
    mtm: MainThreadMarker,
    state: Rc<RefCell<SlotGeometryState>>,
) -> Retained<SlotContainerView> {
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0));
    let this = mtm.alloc::<SlotContainerView>().set_ivars(state);
    // SAFETY: NSView 的 designated initializer。
    let view: Retained<SlotContainerView> = unsafe { msg_send![super(this), initWithFrame: frame] };
    view.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    view.setWantsLayer(true);
    view
}

struct MacModSlot {
    mtm: MainThreadMarker,
    slot_token: u64,
    runtime: Rc<MacSlotRuntime>,
    geometry: Rc<RefCell<SlotGeometryState>>,
    container: Retained<NSView>,
    instance_id: Option<String>,
    mod_name: Option<String>,
    mod_build: u64,
    props: Value,
    // 已挂载实例的身份三元组：props 变化时的重挂判定以池中实例 `matches()` 为准，
    // 因为桌面端子 Mod 的布局 props 仅在首帧启动时经 `apply_mod_launch_params` 注入，
    // 无法对已挂载实例原地更新（与 Web 宿主结构变化重建对齐）。
    mounted_key: Option<(String, String, u64)>,
    mounted_load_id: u64,
    mounted_revision: Option<String>,
    attached_view: Option<Retained<NSView>>,
}

impl MacModSlot {
    fn new(mtm: MainThreadMarker, runtime: Rc<MacSlotRuntime>) -> Self {
        let geometry = Rc::new(RefCell::new(SlotGeometryState {
            runtime: Some(Rc::clone(&runtime)),
            ..SlotGeometryState::default()
        }));
        let slot_view = make_slot_container_view(mtm, Rc::clone(&geometry));
        let container: Retained<NSView> = slot_view.into_super();
        let slot_token = runtime.alloc_slot_token();
        Self {
            mtm,
            slot_token,
            runtime,
            geometry,
            container,
            instance_id: None,
            mod_name: None,
            mod_build: 0,
            props: Value::Object(Default::default()),
            mounted_key: None,
            mounted_load_id: 0,
            mounted_revision: None,
            attached_view: None,
        }
    }

    fn refresh_geometry(&self) {
        self.geometry.borrow().refresh(&self.container);
    }

    fn ensure_mounted(&mut self) {
        let (Some(instance_id), Some(mod_name)) = (self.instance_id.clone(), self.mod_name.clone())
        else {
            return;
        };

        let latest_build = self
            .runtime
            .mods
            .build_number(&mod_name)
            .max(self.mod_build);
        let target_key = (instance_id.clone(), mod_name.clone(), latest_build);
        // 布局切换时 renderer 会重建整个布局树：旧 Slot 被 Drop（仅 detach，池化实例保留），
        // 新 Slot 从零初始化（mounted_key=None）。因此复用判定必须以池中实例状态为准，
        // 池中实例的 mod 名、构建号或布局 props 任一不匹配都需走候选先建后换；
        // 布局 props 仅在子 Mod 首帧启动时注入，无法对已挂载实例原地更新。
        let pool_mismatch = self
            .runtime
            .pool
            .get(&instance_id)
            .is_some_and(|inst| !inst.matches(&mod_name, latest_build, &self.props));
        if !pool_mismatch && self.mounted_key.as_ref() == Some(&target_key) {
            return;
        }
        let needs_replace = pool_mismatch;
        let candidate_revision = self
            .runtime
            .mods
            .get(&mod_name)
            .and_then(|entry| entry.revision);
        let load_id = self.runtime.alloc_load_id();

        let mtm = self.mtm;
        let runtime = Rc::clone(&self.runtime);
        let bounds = self.container.bounds();
        let container_visible =
            self.container.window().is_some() && !self.container.isHiddenOrHasHiddenAncestor();
        let props = self.props.clone();

        let mut freshly_spawned = false;
        let spawn_candidate = |copy_id, storage| -> anyhow::Result<MacModView> {
            freshly_spawned = true;
            let entry = runtime
                .mods
                .get(&mod_name)
                .ok_or_else(|| anyhow::anyhow!("未找到已构建 Mod `{mod_name}`"))?;
            let built = &entry.built;
            let pkg_bytes = fs::read(&built.pkg_path)?;
            let loaded = verify_package(
                &runtime.trust_store,
                &pkg_bytes,
                &runtime.assets_root,
                &nsh_platform_macos::host_profile(),
            )
            .map_err(|e| anyhow::anyhow!("校验 Mod 包 `{mod_name}` 失败: {e}"))?;

            let channel = HostChannel::default();
            {
                let shell = runtime.ctx.shell.lock().unwrap();
                bridge::apply_mod_launch_params(&channel, &shell, &props);
            }

            let approved = Arc::new(approved_host_methods(built));
            let observer = runtime.obs.as_ref().map(|(obs, view_id)| SlotObserver {
                obs: Arc::clone(obs),
                view_id: view_id.clone(),
                block_id: instance_id.clone(),
                mod_key: mod_name.clone(),
                load_id,
                revision: entry.revision.clone(),
            });
            bridge::wire_mod_channel_with_observer(
                &channel,
                copy_id,
                storage,
                Arc::clone(&approved),
                &runtime.ctx,
                runtime.tokio_handle.clone(),
                observer,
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
            // 先登记 Loading 槽位再触发引擎加载：部分 Mod（如 navigator）在首帧渲染即发起 host.call，
            // 若真实调用早于槽位登记，`SlotObserver` 会因找不到 Loading 槽位而无法确认挂载。
            runtime.report_slot(
                &instance_id,
                &mod_name,
                load_id,
                entry.revision.clone(),
                State::Loading,
                container_visible,
                bounds.size.width,
                bounds.size.height,
            );
            app_view.load(App::Js(loaded.bundle));
            bridge::push_full_state_for_mod(&channel, &runtime.ctx, Some(&approved));

            log::info!(
                "[mod-slot] 已请求加载 `{mod_name}` (instanceId={instance_id}, copyId={}, loadId={load_id})",
                copy_id.0
            );

            Ok(MacModView {
                app_view,
                channel,
                approved_methods: approved,
                build_number: entry.build_number,
                revision: entry.revision,
                load_id,
            })
        };

        // 候选先建后换：先验证并构造新实例，成功后再切换视图并停止旧实例；失败时保留旧实例不变。
        let (inst, replaced_old) = if needs_replace {
            match self.runtime.pool.replace(
                &instance_id,
                &mod_name,
                props.clone(),
                &self.runtime.ctx.snapshots,
                &self.runtime.ctx.command_router,
                spawn_candidate,
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    log::error!(
                        "[mod-slot] 热重载候选 `{mod_name}` ({instance_id}) 失败，保留旧实例: {err}"
                    );
                    self.runtime.report_mount_error(
                        &instance_id,
                        &mod_name,
                        load_id,
                        candidate_revision.as_deref(),
                        "macOS 槽位热重载候选包失败，已保留旧实例",
                    );
                    return;
                }
            }
        } else {
            match self.runtime.pool.get_or_spawn(
                &instance_id,
                &mod_name,
                props.clone(),
                spawn_candidate,
            ) {
                Ok(inst) => (inst, None),
                Err(err) => {
                    log::error!("[mod-slot] 启动 Mod `{mod_name}` ({instance_id}) 失败: {err}");
                    self.runtime.report_mount_error(
                        &instance_id,
                        &mod_name,
                        load_id,
                        candidate_revision.as_deref(),
                        "macOS 槽位加载候选包失败",
                    );
                    return;
                }
            }
        };

        // 先挂载新视图，再移除旧视图并停止旧引擎
        let child_ns = inst.view.app_view.view();
        child_ns.removeFromSuperview();
        child_ns.setFrame(self.container.bounds());
        child_ns.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        self.container.addSubview(&child_ns);
        if let Some(prev) = self.attached_view.replace(child_ns) {
            prev.removeFromSuperview();
        }
        if let Some(old) = replaced_old {
            old.view.app_view.stop();
            log::info!(
                "[mod-slot] 已完成热重载切换 `{mod_name}` (instanceId={instance_id}, build {} -> {})",
                old.view.build_number,
                latest_build
            );
        }

        let was_inactive = bridge::register_active_channel(
            &self.runtime.active_channels,
            &instance_id,
            ActiveModChannel {
                slot_token: self.slot_token,
                copy_id: inst.copy_id,
                channel: inst.view.channel.clone(),
                approved_methods: Arc::clone(&inst.view.approved_methods),
            },
        );
        if !freshly_spawned && was_inactive {
            // 从停靠态（如重新打开关闭过的弹窗/面板）恢复时补推一次最新全量状态。
            bridge::push_full_state_for_mod(
                &inst.view.channel,
                &self.runtime.ctx,
                Some(&inst.view.approved_methods),
            );
        }

        self.mounted_key = Some(target_key);
        self.mounted_load_id = inst.view.load_id;
        self.mounted_revision = inst.view.revision.clone();
        {
            let mut geometry = self.geometry.borrow_mut();
            geometry.runtime = Some(Rc::clone(&self.runtime));
            geometry.instance_id = Some(instance_id.clone());
            geometry.mod_name = Some(mod_name.clone());
            geometry.load_id = inst.view.load_id;
            geometry.revision = inst.view.revision.clone();
        }
        // `AppView::load` 仅表示已请求加载；后续由 `SlotObserver` 在观察到子 Mod 真实调用后确认 `Mounted`。
        // 此时容器可能尚未进入窗口/完成布局，后续由 `SlotContainerView` 回调以真实几何刷新。
        self.refresh_geometry();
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
                    let changed = self.props != parsed;
                    self.props = parsed;
                    // 布局 props 仅在子 Mod 首帧启动时注入；值变化（含首次收到与布局切换）
                    // 都交由 ensure_mounted 幂等判定：未挂载或池实例不匹配时才重挂。
                    if changed {
                        self.ensure_mounted();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Drop for MacModSlot {
    fn drop(&mut self) {
        if let Some(instance_id) = &self.instance_id {
            bridge::unregister_active_channel(
                &self.runtime.active_channels,
                instance_id,
                self.slot_token,
            );
        }
        if let Some(child_ns) = self.attached_view.take() {
            // 卸载时仅 detach 不 destroy，保活子 Mod 引擎实例
            child_ns.removeFromSuperview();
        }
        if let (Some(instance_id), Some(mod_name)) = (&self.instance_id, &self.mod_name)
            && self.mounted_load_id > 0
        {
            self.runtime.report_slot(
                instance_id,
                mod_name,
                self.mounted_load_id,
                self.mounted_revision.clone(),
                State::Parked,
                false,
                0.0,
                0.0,
            );
        }
        // 卸载后容器可能仍被 AppKit 回调，清空身份避免对已 Parked 槽位继续上报。
        *self.geometry.borrow_mut() = SlotGeometryState::default();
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
