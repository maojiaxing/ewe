//! Windows 端 `host.mod_slot` 原生槽位（nsh-platform-windows 0.10.1，默认内联挂载）：
//! - 在宿主 `Components` 注册 `host.mod_slot` 与 `host.tab_pane_host`；
//! - 为每个槽位创建一个轻量 Win32 容器 `HWND`，通过 `WM_SIZE` 自动同步内部子 `AppView::hwnd()` 尺寸；
//! - 按 `instanceId` 通过 `ModInstancePool` 复用子 `AppView`（空 `Components` 隔离 + `Limits` + `Capabilities`），
//!   热重载采用候选先建后换，失败时保留旧实例并记录诊断；
//! - 卸载（布局切换 / 弹窗关闭）时将子 `AppView::hwnd()` 隐藏并转移至后台 `HWND_MESSAGE` 停放窗口，
//!   避免销毁容器 `HWND` 时连带销毁池化中的子 Mod 引擎。

#![cfg(target_os = "windows")]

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
use nsh_platform_windows::{
    App, AppOptions, AppView, AssetBase, ComponentContext, Components, Limits, NativeComponent,
    windows::{
        Win32::{
            Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
            System::LibraryLoader::GetModuleHandleW,
            UI::WindowsAndMessaging::{
                CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, GW_CHILD, GWL_STYLE,
                GWLP_USERDATA, GetClientRect, GetWindow, GetWindowLongPtrW, HWND_MESSAGE,
                IsWindowVisible, PostMessageW, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE,
                SWP_NOACTIVATE, SWP_NOZORDER, SetParent, SetWindowLongPtrW, SetWindowPos,
                ShowWindow, WINDOW_EX_STYLE, WM_APP, WM_NCDESTROY, WM_SHOWWINDOW, WM_SIZE,
                WM_WINDOWPOSCHANGED, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
                WS_POPUP, WS_VISIBLE,
            },
        },
        core::{PCWSTR, w},
    },
};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    Arc, Mutex, Once,
    atomic::{AtomicU64, Ordering},
};
use tokio::runtime::Handle;

const SLOT_CONTAINER_CLASS: PCWSTR = w!("EweWinModSlotContainer");
/// 延迟补刷一次容器可见性：首帧 `mounter.apply()` 先 `adopt` 并布局子槽位，再 `ShowWindow` 顶层主窗口；
/// 顶层窗口首次显示不会再给已有 `WS_VISIBLE` 的子窗口重发 `WM_SHOWWINDOW`，通过投递此消息在下一拍读取真实可见性。
const WM_APP_REFRESH_GEOMETRY: u32 = WM_APP + 1;
static REGISTER_SLOT_CLASS: Once = Once::new();

/// 单个槽位当前上报依据（`set_prop` 与容器 `WndProc` 几何/可见性回调共享）。
#[derive(Default)]
struct SlotGeometryState {
    runtime: Option<Rc<WinSlotRuntime>>,
    instance_id: Option<String>,
    mod_name: Option<String>,
    load_id: u64,
    revision: Option<String>,
    pending_visible_recheck: Cell<bool>,
}

impl SlotGeometryState {
    /// 用容器当前真实客户区尺寸与可见性刷新观测回执。
    /// 原生挂载首次回调发生在 NSH `adopt` 布局前（1×1、隐藏），只有后续
    /// `WM_SIZE` / `WM_SHOWWINDOW` / `WM_WINDOWPOSCHANGED` / `WM_APP_REFRESH_GEOMETRY` 才能拿到真实几何与可见性。
    fn refresh(&self, hwnd: HWND, schedule_recheck: bool) {
        let (Some(runtime), Some(instance_id), Some(mod_name)) =
            (&self.runtime, &self.instance_id, &self.mod_name)
        else {
            return;
        };
        if self.load_id == 0 || hwnd.is_invalid() {
            return;
        }
        let (visible, width, height) = hwnd_geometry(hwnd);
        let state = runtime.observed_slot_state(instance_id, mod_name, self.load_id);
        runtime.report_slot(
            instance_id,
            mod_name,
            self.load_id,
            self.revision.clone(),
            state,
            visible,
            width,
            height,
        );
        if schedule_recheck && !visible && width > 0.0 && height > 0.0 {
            let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 };
            if (style & WS_VISIBLE.0) != 0 && !self.pending_visible_recheck.replace(true) {
                let _ = unsafe {
                    PostMessageW(Some(hwnd), WM_APP_REFRESH_GEOMETRY, WPARAM(0), LPARAM(0))
                };
            }
        }
    }
}

fn hwnd_geometry(hwnd: HWND) -> (bool, f64, f64) {
    if hwnd.is_invalid() {
        return (false, 0.0, 0.0);
    }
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
    if msg == WM_NCDESTROY {
        let raw = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) }
            as *const RefCell<SlotGeometryState>;
        if !raw.is_null() {
            // SAFETY: 由 `create_slot_container` 通过 `Rc::into_raw` 移交并在销毁时释放一次。
            unsafe { drop(Rc::from_raw(raw)) };
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    if msg == WM_APP_REFRESH_GEOMETRY {
        let raw =
            unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<SlotGeometryState>;
        if !raw.is_null() {
            // SAFETY: 句柄尚未收到 `WM_NCDESTROY`，`Rc` 仍存活。
            let cell = unsafe { &*raw };
            if let Ok(state) = cell.try_borrow() {
                state.pending_visible_recheck.set(false);
                state.refresh(hwnd, false);
            }
        }
        return LRESULT(0);
    }
    let result = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    if matches!(msg, WM_SIZE | WM_SHOWWINDOW | WM_WINDOWPOSCHANGED) {
        let raw =
            unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<SlotGeometryState>;
        if !raw.is_null() {
            // SAFETY: 句柄尚未收到 `WM_NCDESTROY`，`Rc` 仍存活。
            let cell = unsafe { &*raw };
            if let Ok(state) = cell.try_borrow() {
                state.refresh(hwnd, true);
            }
        }
    }
    result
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

fn create_slot_container(
    parking_hwnd: Option<HWND>,
    geometry: Option<Rc<RefCell<SlotGeometryState>>>,
) -> Option<HWND> {
    ensure_slot_class_registered();
    let hinstance = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    // 先创建为隐藏窗口，交由 `nsh-platform-windows` 的 `adopt` 转为宿主子窗口并同步布局与可见性。
    let hwnd = unsafe {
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
    }?;
    if let Some(state) = geometry {
        let raw = Rc::into_raw(state) as isize;
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw) };
    }
    Some(hwnd)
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
    pub approved_methods: Arc<Vec<String>>,
    pub build_number: u64,
    pub revision: Option<String>,
    pub load_id: u64,
}

impl ModViewBuild for WinModView {
    fn build_number(&self) -> u64 {
        self.build_number
    }
}

/// 延迟在 `nsh-ui` 线程创建的 `HWND_MESSAGE` 后台停放窗口。
/// `nsh_platform_windows::run_app` 会在独立 `nsh-ui` 线程运行消息循环而让主线程阻塞等待；
/// 绝不能在主线程提前创建此窗口，否则 `nsh-ui` 以该跨线程 HWND 为父窗口调用
/// `CreateWindowExW` / `SetParent` 时会触发 Win32 跨线程消息死锁。
struct ParkingWindow(Cell<Option<HWND>>);

impl ParkingWindow {
    fn new() -> Self {
        Self(Cell::new(None))
    }

    fn get_or_init(&self) -> Option<HWND> {
        if let Some(hwnd) = self.0.get()
            && !hwnd.is_invalid()
        {
            return Some(hwnd);
        }
        let hwnd = create_message_parking_window();
        self.0.set(hwnd);
        hwnd
    }

    fn destroy(&self) {
        if let Some(parking) = self.0.take()
            && !parking.is_invalid()
        {
            let _ = unsafe { DestroyWindow(parking) };
        }
    }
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
    parking: ParkingWindow,
    next_load_id: AtomicU64,
    next_slot_token: AtomicU64,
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
            parking: ParkingWindow::new(),
            next_load_id: AtomicU64::new(1),
            next_slot_token: AtomicU64::new(1),
        }
    }

    fn parking_hwnd(&self) -> Option<HWND> {
        self.parking.get_or_init()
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

    /// 退出宿主时停止所有保活中的子 Mod 引擎并销毁停放窗口。
    pub fn stop_all(&self) {
        self.pool.for_each(|inst| {
            inst.view.app_view.stop();
        });
        if let Ok(mut map) = self.active_channels.lock() {
            map.clear();
        }
        self.parking.destroy();
    }
}

fn approved_host_methods(built: &BuiltMod) -> Vec<String> {
    ewe_core::host::approved_host_methods(&built.declared_caps)
}

struct WinModSlot {
    slot_token: u64,
    runtime: Rc<WinSlotRuntime>,
    geometry: Rc<RefCell<SlotGeometryState>>,
    container: Option<HWND>,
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
    attached_child: Option<HWND>,
}

impl WinModSlot {
    fn new(runtime: Rc<WinSlotRuntime>) -> Self {
        let geometry = Rc::new(RefCell::new(SlotGeometryState {
            runtime: Some(Rc::clone(&runtime)),
            ..SlotGeometryState::default()
        }));
        let container = create_slot_container(runtime.parking_hwnd(), Some(Rc::clone(&geometry)));
        let slot_token = runtime.alloc_slot_token();
        Self {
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
            attached_child: None,
        }
    }

    fn container_geometry(&self) -> (bool, f64, f64) {
        self.container
            .map(hwnd_geometry)
            .unwrap_or((false, 0.0, 0.0))
    }

    fn refresh_geometry(&self) {
        if let Some(hwnd) = self.container {
            self.geometry.borrow().refresh(hwnd, true);
        }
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
        let (init_visible, init_w_f, init_h_f) = self.container_geometry();
        let init_w = init_w_f.max(1.0) as i32;
        let init_h = init_h_f.max(1.0) as i32;
        let runtime = Rc::clone(&self.runtime);
        let props = self.props.clone();

        let mut freshly_spawned = false;
        let spawn_candidate = |copy_id, storage| -> anyhow::Result<WinModView> {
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
                &nsh_platform_windows::host_profile(),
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

            let parent = runtime.parking_hwnd().or(Some(container));
            let app_view = AppView::new(parent, child_opts)
                .map_err(|e| anyhow::anyhow!("创建 Windows 子 AppView 失败: {e}"))?;
            // 先登记 Loading 槽位再触发引擎加载：部分 Mod 在首帧渲染即发起 host.call，
            // 若真实调用早于槽位登记，`SlotObserver` 会因找不到 Loading 槽位而无法确认挂载。
            runtime.report_slot(
                &instance_id,
                &mod_name,
                load_id,
                entry.revision.clone(),
                State::Loading,
                init_visible,
                init_w_f,
                init_h_f,
            );
            app_view.load(App::Js(loaded.bundle));
            bridge::push_full_state_for_mod(&channel, &runtime.ctx, Some(&approved));

            log::info!(
                "[mod-slot] Windows 已请求加载 `{mod_name}` (instanceId={instance_id}, copyId={}, loadId={load_id})",
                copy_id.0
            );

            Ok(WinModView {
                app_view,
                channel,
                approved_methods: approved,
                build_number: entry.build_number,
                revision: entry.revision,
                load_id,
            })
        };

        // 候选先建后换：校验并构造新实例成功后再替换旧 HWND 并停止旧引擎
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
            park_child_hwnd(self.runtime.parking_hwnd(), prev_hwnd);
        }
        if let Some(old) = replaced_old {
            old.view.app_view.stop();
            log::info!(
                "[mod-slot] Windows 已完成热重载切换 `{mod_name}` (instanceId={instance_id}, build {} -> {})",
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
        // 此时容器可能尚未被 NSH `adopt` 或完成布局，后续由容器 `WndProc` 以真实几何刷新。
        self.refresh_geometry();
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

impl Drop for WinModSlot {
    fn drop(&mut self) {
        if let Some(instance_id) = &self.instance_id {
            bridge::unregister_active_channel(
                &self.runtime.active_channels,
                instance_id,
                self.slot_token,
            );
        }
        // 先清空几何回调身份，避免 DestroyWindow 过程中最后的消息把 Parked 覆盖回去。
        *self.geometry.borrow_mut() = SlotGeometryState::default();
        // 先将池化子 AppView 的 HWND 隐藏并转移至停放窗口，避免 DestroyWindow(container) 连带销毁子引擎。
        if let Some(child_hwnd) = self.attached_child.take() {
            park_child_hwnd(self.runtime.parking_hwnd(), child_hwnd);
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

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_platform_windows::windows::Win32::{
        System::Threading::GetCurrentThreadId, UI::WindowsAndMessaging::GetWindowThreadProcessId,
    };

    #[test]
    fn parking_window_initializes_lazily_on_ui_thread_without_cross_thread_deadlock() {
        // 模拟 `run_windows_window` 在主线程构造运行态后，由 `run_app` 移交给独立 `nsh-ui` 线程；
        // 主线程在 `join()` 上阻塞、不泵消息，此时子线程懒创建停放窗口与槽位容器必须同线程且不死锁。
        struct MoveParking(ParkingWindow);
        // SAFETY: `ParkingWindow::new()` 尚未创建任何 HWND，整体移交到单一 UI 线程使用。
        unsafe impl Send for MoveParking {}

        let parking = MoveParking(ParkingWindow::new());
        assert!(parking.0.0.get().is_none(), "主线程构造时不应提前创建 HWND");

        let handle = std::thread::spawn(move || {
            let parking = parking;
            let ui_tid = unsafe { GetCurrentThreadId() };
            let p_hwnd = parking.0.get_or_init().expect("应能在 UI 线程创建停放窗口");
            let p_tid = unsafe { GetWindowThreadProcessId(p_hwnd, None) };
            assert_eq!(p_tid, ui_tid, "停放窗口必须归属 UI 线程");

            let container =
                create_slot_container(Some(p_hwnd), None).expect("应能在 UI 线程创建槽位容器窗口");
            let c_tid = unsafe { GetWindowThreadProcessId(container, None) };
            assert_eq!(c_tid, ui_tid, "槽位容器必须归属 UI 线程");

            let _ = unsafe { DestroyWindow(container) };
            parking.0.destroy();
        });
        handle
            .join()
            .expect("UI 线程创建/销毁槽位窗口不应 panic 或死锁");
    }
}
