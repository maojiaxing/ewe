//! Windows 端 `host.mod_slot` 原生槽位（nsh-platform-windows 0.9.0，默认内联挂载）：
//! - 在宿主 `Components` 注册 `host.mod_slot` 与 `host.tab_pane_host`；
//! - 为每个槽位创建一个轻量 Win32 容器 `HWND`，通过 `WM_SIZE` 自动同步内部子 `AppView::hwnd()` 尺寸；
//! - 按 `instanceId` 通过 `ModInstancePool` 复用子 `AppView`（空 `Components` 隔离 + `Limits` + `Capabilities`），
//!   热重载采用候选先建后换，失败时保留旧实例并记录诊断；
//! - 卸载（布局切换 / 弹窗关闭）时将子 `AppView::hwnd()` 隐藏并转移至后台 `HWND_MESSAGE` 停放窗口，
//!   避免销毁容器 `HWND` 时连带销毁池化中的子 Mod 引擎。

#![cfg(target_os = "windows")]

use crate::context::PlatformContext;
use crate::desktop::bridge::{self, SlotObserver};
use crate::desktop::mod_registry::DesktopModRegistry;
use ewe_core::copy_store::CopyId;
use ewe_shell::devtools::{Observations, Slot, State};
use ewe_shell::mods::{builder::BuiltMod, pool::ModInstancePool};
use nsh_engine::{HostChannel, verify_package};
use nsh_package::TrustStore;
use nsh_platform_windows::{
    App, AppOptions, AppView, AssetBase, ComponentContext, Components, Limits, NativeComponent,
    windows::{
        Win32::{
            Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
            System::LibraryLoader::GetModuleHandleW,
            UI::WindowsAndMessaging::{
                CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, GW_CHILD, GWL_STYLE,
                GetClientRect, GetWindow, GetWindowLongPtrW, HWND_MESSAGE, IsWindowVisible,
                RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER,
                SetParent, SetWindowLongPtrW, SetWindowPos, ShowWindow, WINDOW_EX_STYLE, WM_SIZE,
                WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_POPUP,
            },
        },
        core::{PCWSTR, w},
    },
};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    Arc, Mutex, Once,
    atomic::{AtomicU64, Ordering},
};
use tokio::runtime::Handle;

/// 跨线程可读的活跃子 Mod `HostChannel` 注册表（供 Tokio 状态广播任务推送增量/全量事件）。
pub type ActiveModChannels = Arc<Mutex<HashMap<String, (CopyId, HostChannel, Arc<Vec<String>>)>>>;

const SLOT_CONTAINER_CLASS: PCWSTR = w!("EweWinModSlotContainer");
static REGISTER_SLOT_CLASS: Once = Once::new();

unsafe extern "system" fn slot_container_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_SIZE {
        let mut rect = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok() {
            let w = (rect.right - rect.left).max(0);
            let h = (rect.bottom - rect.top).max(0);
            if let Ok(child) = unsafe { GetWindow(hwnd, GW_CHILD) }
                && !child.is_invalid()
            {
                let _ =
                    unsafe { SetWindowPos(child, None, 0, 0, w, h, SWP_NOZORDER | SWP_NOACTIVATE) };
            }
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn ensure_slot_class_registered() {
    REGISTER_SLOT_CLASS.call_once(|| {
        let hinstance = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(slot_container_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: SLOT_CONTAINER_CLASS,
            ..Default::default()
        };
        let _ = unsafe { RegisterClassW(&wc) };
    });
}

fn create_message_parking_window() -> Option<HWND> {
    ensure_slot_class_registered();
    let hinstance = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            SLOT_CONTAINER_CLASS,
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            None,
        )
        .ok()
    }
}

fn create_slot_container(parking_hwnd: Option<HWND>) -> Option<HWND> {
    ensure_slot_class_registered();
    let hinstance = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    // 先创建为隐藏窗口，交由 `nsh-platform-windows` 的 `adopt` 转为宿主子窗口并同步布局与可见性。
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            SLOT_CONTAINER_CLASS,
            w!(""),
            WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1,
            1,
            parking_hwnd,
            None,
            Some(hinstance.into()),
            None,
        )
        .ok()
    }
}

fn attach_child_hwnd(parent: HWND, child: HWND) {
    unsafe {
        let style = GetWindowLongPtrW(child, GWL_STYLE) as u32;
        let style = (style & !WS_POPUP.0) | WS_CHILD.0 | WS_CLIPSIBLINGS.0;
        SetWindowLongPtrW(child, GWL_STYLE, style as isize);
        let _ = SetParent(child, Some(parent));
        let mut rect = RECT::default();
        let (w, h) = if GetClientRect(parent, &mut rect).is_ok() {
            (
                (rect.right - rect.left).max(1),
                (rect.bottom - rect.top).max(1),
            )
        } else {
            (1, 1)
        };
        let _ = SetWindowPos(child, None, 0, 0, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        let _ = ShowWindow(child, SW_SHOWNOACTIVATE);
    }
}

fn park_child_hwnd(parking_hwnd: Option<HWND>, child: HWND) {
    unsafe {
        let _ = ShowWindow(child, SW_HIDE);
        if let Some(parking) = parking_hwnd
            && !parking.is_invalid()
        {
            let _ = SetParent(child, Some(parking));
        }
    }
}

/// 池化保活的 Windows 子 Mod 运行实例句柄。
pub struct WinModView {
    pub app_view: Rc<AppView>,
    pub channel: HostChannel,
    pub build_number: u64,
    pub revision: Option<String>,
    pub load_id: u64,
}

/// UI 线程共享的 Windows Mod 槽位运行时上下文。
pub struct WinSlotRuntime {
    pub ctx: PlatformContext,
    pub mods: Arc<DesktopModRegistry>,
    pub trust_store: TrustStore,
    pub assets_root: PathBuf,
    pub tokio_handle: Handle,
    pub pool: ModInstancePool<WinModView>,
    pub active_channels: ActiveModChannels,
    pub obs: Option<(Arc<Mutex<Observations>>, String)>,
    parking_hwnd: Option<HWND>,
    next_load_id: AtomicU64,
}

impl WinSlotRuntime {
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
            parking_hwnd: create_message_parking_window(),
            next_load_id: AtomicU64::new(1),
        }
    }

    fn alloc_load_id(&self) -> u64 {
        self.next_load_id.fetch_add(1, Ordering::Relaxed)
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

    /// 退出宿主时停止所有保活中的子 Mod 引擎并销毁停放窗口。
    pub fn stop_all(&self) {
        self.pool.for_each(|inst| {
            inst.view.app_view.stop();
        });
        if let Ok(mut map) = self.active_channels.lock() {
            map.clear();
        }
        if let Some(parking) = self.parking_hwnd
            && !parking.is_invalid()
        {
            let _ = unsafe { DestroyWindow(parking) };
        }
    }
}

fn approved_host_methods(built: &BuiltMod) -> Vec<String> {
    ewe_core::host::approved_host_methods(&built.declared_caps)
}

struct WinModSlot {
    runtime: Rc<WinSlotRuntime>,
    container: Option<HWND>,
    instance_id: Option<String>,
    mod_name: Option<String>,
    mod_build: u64,
    props: Value,
    mounted_key: Option<(String, String, u64)>,
    mounted_load_id: u64,
    mounted_revision: Option<String>,
    attached_child: Option<HWND>,
}

impl WinModSlot {
    fn new(runtime: Rc<WinSlotRuntime>) -> Self {
        let container = create_slot_container(runtime.parking_hwnd);
        Self {
            runtime,
            container,
            instance_id: None,
            mod_name: None,
            mod_build: 0,
            props: Value::Object(Default::default()),
            mounted_key: None,
            mounted_load_id: 0,
            mounted_revision: None,
            attached_child: None,
        }
    }

    fn container_geometry(&self) -> (bool, f64, f64) {
        let Some(hwnd) = self.container else {
            return (false, 0.0, 0.0);
        };
        let mut rect = RECT::default();
        let (w, h) = if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok() {
            (
                (rect.right - rect.left).max(0) as f64,
                (rect.bottom - rect.top).max(0) as f64,
            )
        } else {
            (0.0, 0.0)
        };
        let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
        (visible, w, h)
    }

    fn ensure_mounted(&mut self) {
        let (Some(container), Some(instance_id), Some(mod_name)) = (
            self.container,
            self.instance_id.clone(),
            self.mod_name.clone(),
        ) else {
            return;
        };

        let latest_build = self
            .runtime
            .mods
            .build_number(&mod_name)
            .max(self.mod_build);
        let target_key = (instance_id.clone(), mod_name.clone(), latest_build);
        if self.mounted_key.as_ref() == Some(&target_key) {
            return;
        }

        // 同槽位热重编或切换为不同 Mod（如正式启用/回退）均走候选先建后换，不复用旧池化实例。
        let needs_replace = self.runtime.pool.get(&instance_id).is_some_and(|inst| {
            inst.mod_name != mod_name || inst.view.build_number != latest_build
        });
        let candidate_revision = self
            .runtime
            .mods
            .get(&mod_name)
            .and_then(|entry| entry.revision);
        let load_id = self.runtime.alloc_load_id();
        let (_, init_w_f, init_h_f) = self.container_geometry();
        let init_w = init_w_f.max(1.0) as i32;
        let init_h = init_h_f.max(1.0) as i32;
        let runtime = Rc::clone(&self.runtime);
        let props = self.props.clone();

        let spawn_candidate = |copy_id, storage| -> anyhow::Result<WinModView> {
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

            let parent = runtime.parking_hwnd.or(Some(container));
            let app_view = AppView::new(parent, child_opts)
                .map_err(|e| anyhow::anyhow!("创建 Windows 子 AppView 失败: {e}"))?;
            app_view.load(App::Js(loaded.bundle));
            bridge::push_full_state_for_mod(&channel, &runtime.ctx, Some(&approved));

            runtime
                .active_channels
                .lock()
                .unwrap()
                .insert(instance_id.clone(), (copy_id, channel.clone(), approved));

            log::info!(
                "[mod-slot] Windows 已请求加载 `{mod_name}` (instanceId={instance_id}, copyId={}, loadId={load_id})",
                copy_id.0
            );

            Ok(WinModView {
                app_view,
                channel,
                build_number: entry.build_number,
                revision: entry.revision,
                load_id,
            })
        };

        // 候选先建后换：校验并构造新实例成功后再替换旧 HWND 并停止旧引擎
        let (inst, replaced_old) = if needs_replace {
            let mut snaps = self.runtime.ctx.snapshots.lock().unwrap();
            let mut router = self.runtime.ctx.command_router.lock().unwrap();
            match self.runtime.pool.replace(
                &instance_id,
                &mod_name,
                props.clone(),
                &mut snaps,
                &mut router,
                spawn_candidate,
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    log::error!(
                        "[mod-slot] Windows 热重载候选 `{mod_name}` ({instance_id}) 失败，保留旧实例: {err}"
                    );
                    self.runtime.report_mount_error(
                        &instance_id,
                        &mod_name,
                        load_id,
                        candidate_revision.as_deref(),
                        "Windows 槽位热重载候选包失败，已保留旧实例",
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
                    log::error!(
                        "[mod-slot] Windows 启动 Mod `{mod_name}` ({instance_id}) 失败: {err}"
                    );
                    self.runtime.report_mount_error(
                        &instance_id,
                        &mod_name,
                        load_id,
                        candidate_revision.as_deref(),
                        "Windows 槽位加载候选包失败",
                    );
                    return;
                }
            }
        };

        let child_hwnd = inst.view.app_view.hwnd();
        attach_child_hwnd(container, child_hwnd);
        if let Some(prev_hwnd) = self.attached_child.replace(child_hwnd)
            && prev_hwnd != child_hwnd
        {
            park_child_hwnd(self.runtime.parking_hwnd, prev_hwnd);
        }
        if let Some(old) = replaced_old {
            old.view.app_view.stop();
            log::info!(
                "[mod-slot] Windows 已完成热重载切换 `{mod_name}` (instanceId={instance_id}, build {} -> {})",
                old.view.build_number,
                latest_build
            );
        }

        self.mounted_key = Some(target_key);
        self.mounted_load_id = inst.view.load_id;
        self.mounted_revision = inst.view.revision.clone();
        let (visible, width, height) = self.container_geometry();
        self.runtime.report_slot(
            &instance_id,
            &mod_name,
            inst.view.load_id,
            inst.view.revision.clone(),
            State::Loading,
            visible,
            width,
            height,
        );
    }
}

impl NativeComponent for WinModSlot {
    fn window(&self) -> Option<HWND> {
        self.container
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

impl Drop for WinModSlot {
    fn drop(&mut self) {
        // 先将池化子 AppView 的 HWND 隐藏并转移至停放窗口，避免 DestroyWindow(container) 连带销毁子引擎。
        if let Some(child_hwnd) = self.attached_child.take() {
            park_child_hwnd(self.runtime.parking_hwnd, child_hwnd);
        }
        if let Some(container) = self.container.take()
            && !container.is_invalid()
        {
            let _ = unsafe { DestroyWindow(container) };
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
    }
}

/// `host.tab_pane_host` 占位原生组件（避免含 Tab 块的布局触发未知组件告警）。
struct WinTabPanePlaceholder;

impl NativeComponent for WinTabPanePlaceholder {
    fn set_prop(&mut self, _name: &str, _value: Option<&Value>) {}
}

/// 在宿主 `Components` 上注册 `host.mod_slot` 与 `host.tab_pane_host`。
/// 只注册在宿主窗口的 `AppOptions.components` 上，保持子 Mod `AppView` 默认空 `Components` 隔离。
pub fn register_mod_slot_windows(components: &Components, runtime: Rc<WinSlotRuntime>) {
    let slot_rt = Rc::clone(&runtime);
    components.register(
        "host.mod_slot",
        Rc::new(move |_ctx: ComponentContext| Box::new(WinModSlot::new(Rc::clone(&slot_rt)))),
    );

    components.register(
        "host.tab_pane_host",
        Rc::new(move |_ctx: ComponentContext| Box::new(WinTabPanePlaceholder)),
    );
}
