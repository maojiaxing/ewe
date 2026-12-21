//! 桌面原生宿主模块（macOS + Windows），支持同时挂载内置 Web 服务供外部访问。

pub mod bridge;
pub mod mod_registry;
pub mod renderer;
#[cfg(target_os = "macos")]
pub mod slot_macos;
#[cfg(target_os = "windows")]
pub mod slot_windows;

use crate::context::PlatformContext;
use crate::desktop::mod_registry::DesktopModRegistry;
use anyhow::Result;
use ewe_shell::mods::signer::LocalSigner;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

pub struct DesktopOptions {
    /// 若指定，则在桌面进程内同步拉起 Web 服务（共享同一份 PlatformContext / HostRegistry）
    pub web_addr: Option<SocketAddr>,
    /// 可选：覆盖内置 `assets/web/` 资源的磁盘静态目录（用于本地开发调试）
    pub web_dir: Option<PathBuf>,
    /// 可选：当 `--web-addr` 绑定非 loopback 地址时的鉴权 Token
    pub web_token: Option<String>,
    /// 是否显式开启本机 DevTools IPC 服务（默认关闭；与内置 Web 共享同一服务）
    pub devtools: bool,
    /// 可选：在 Mod 构建完成、可选 Web 监听绑定就绪后触发（供 P2 `_handoff` 延迟写入健康回执）
    pub on_ready: Option<Box<dyn FnOnce() + Send>>,
}

fn desktop_host_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "desktop"
    }
}

pub fn run(ctx: PlatformContext, opts: DesktopOptions, rt: tokio::runtime::Runtime) -> Result<()> {
    let _enter = rt.enter();

    if opts.devtools
        && let Some(addr) = opts.web_addr
    {
        anyhow::ensure!(
            addr.ip().is_loopback(),
            "开启 DevTools 时 --web-addr 仅支持 loopback 地址"
        );
    }

    let shared_devtools = if opts.devtools {
        Some(ewe_devtools::start_shared(
            ctx.dev_context(),
            desktop_host_platform(),
            opts.web_dir.clone(),
        )?)
    } else {
        None
    };

    // 1. 初始化本机密钥（XDG data）、编译初始 `mods/*` 与 `frame/*` 为 `.nshpkg`，并启动 `notify` 动态发现/热重编
    let signer = Arc::new(LocalSigner::load_or_init(&ctx.paths.signer_keys_dir())?);
    let obs = shared_devtools.as_ref().map(|d| d.obs.clone());
    let mods = DesktopModRegistry::with_observations(
        ctx.user_mods_dir.clone(),
        ctx.user_frame_dir.clone(),
        ctx.paths.packages_cache_dir(),
        Arc::clone(&signer),
        obs.clone(),
    );
    for extra_root in ctx.trust.lock().unwrap().trusted_mod_roots() {
        mods.add_extra_mod_root(extra_root);
    }
    if let Some(shared) = &shared_devtools {
        shared.attach_desktop(mods.clone());
    }
    let built_count = rt.block_on(mods.build_all())?;
    mods.start_watcher(ctx.state_tx.clone());

    log::info!(
        "桌面宿主就绪：共构建 {} 个 Mod（已接入 HostRegistry、LiveReads 脏检测、COPY_SEQ 隔离与 notify 动态 .nshpkg 热重编）",
        built_count
    );

    // 1.5 若显式指定 --web-addr 则在桌面进程内挂载共享 Web 服务；
    // 否则若开启 --devtools，只挂载按需预览子进程（`ewe _dev-preview`），平时不启动 Web 服务、不占端口。
    #[cfg(feature = "web")]
    let bound_web = if let Some(addr) = opts.web_addr {
        Some(rt.block_on(crate::web::bind_with_shared_devtools(
            addr,
            ctx.clone(),
            opts.web_dir.clone(),
            opts.web_token.clone(),
            shared_devtools.clone(),
            false,
        ))?)
    } else {
        None
    };

    if opts.web_addr.is_none()
        && let Some(shared) = &shared_devtools
        && let Ok(exe) = std::env::current_exe()
    {
        shared.attach_preview_worker(
            Arc::new(ewe_devtools::preview_worker::DiskWebRuntimeProbe),
            exe,
            opts.web_dir.clone(),
        );
    }

    if let Some(cb) = opts.on_ready {
        cb();
    }

    // 2. macOS 端启动原生 AppKit 窗口与主事件循环，同时支持后台挂载内置 Web 服务
    #[cfg(target_os = "macos")]
    {
        #[cfg(feature = "web")]
        if let Some((listener, _addr, app)) = bound_web {
            rt.spawn(async move {
                if let Err(err) = axum::serve(listener, app).await {
                    log::error!("内置 Web 服务异常退出: {err}");
                }
            });
        }

        #[cfg(not(feature = "web"))]
        if opts.web_addr.is_some() {
            log::warn!("当前构建未启用 `web` feature，已忽略 --web-addr");
        }

        let view_obs = obs.map(|o| {
            let view_id = ulid::Ulid::new().to_string();
            o.lock().unwrap().connect_with_platform(&view_id, "macos");
            (o, view_id)
        });
        let res = run_macos_window(
            ctx,
            mods,
            signer,
            rt.handle().clone(),
            view_obs.clone(),
            shared_devtools.clone(),
        );
        if let Some((o, view_id)) = view_obs {
            o.lock().unwrap().disconnect(&view_id);
        }
        return res;
    }

    // 3. Windows 端启动原生 Win32 窗口与消息循环，同时支持后台挂载内置 Web 服务
    #[cfg(target_os = "windows")]
    {
        #[cfg(feature = "web")]
        if let Some((listener, _addr, app)) = bound_web {
            rt.spawn(async move {
                if let Err(err) = axum::serve(listener, app).await {
                    log::error!("内置 Web 服务异常退出: {err}");
                }
            });
        }

        #[cfg(not(feature = "web"))]
        if opts.web_addr.is_some() {
            log::warn!("当前构建未启用 `web` feature，已忽略 --web-addr");
        }

        let view_obs = obs.map(|o| {
            let view_id = ulid::Ulid::new().to_string();
            o.lock().unwrap().connect_with_platform(&view_id, "windows");
            (o, view_id)
        });
        let res = run_windows_window(
            ctx,
            mods,
            signer,
            rt.handle().clone(),
            view_obs.clone(),
            shared_devtools.clone(),
        );
        if let Some((o, view_id)) = view_obs {
            o.lock().unwrap().disconnect(&view_id);
        }
        return res;
    }

    // 4. 其他平台（如 Linux）：若配置了 --web-addr 或开启 --devtools 则托管运行，否则提示当前尚未接入该平台原生窗口
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        #[cfg(feature = "web")]
        if let Some((listener, _addr, app)) = bound_web {
            let view_obs = obs.map(|o| {
                let view_id = ulid::Ulid::new().to_string();
                o.lock().unwrap().connect_with_platform(&view_id, "desktop");
                (o, view_id)
            });
            drop(_enter);
            let res = rt.block_on(async move {
                let _keep_devtools = shared_devtools;
                tokio::select! {
                    res = axum::serve(listener, app) => res.map_err(anyhow::Error::from),
                    _ = wait_desktop_shutdown_signal() => Ok(()),
                }
            });
            if let Some((o, view_id)) = view_obs {
                o.lock().unwrap().disconnect(&view_id);
            }
            return res;
        }

        if let Some(shared) = shared_devtools {
            let view_obs = obs.map(|o| {
                let view_id = ulid::Ulid::new().to_string();
                o.lock().unwrap().connect_with_platform(&view_id, "desktop");
                (o, view_id)
            });
            log::info!(
                "桌面 DevTools 已就绪（按需预览子进程模式，当前未启动 Web 服务；按 Ctrl+C 退出）"
            );
            drop(_enter);
            rt.block_on(async move {
                let _keep_devtools = shared;
                wait_desktop_shutdown_signal().await;
            });
            if let Some((o, view_id)) = view_obs {
                o.lock().unwrap().disconnect(&view_id);
            }
            return Ok(());
        }

        #[cfg(not(feature = "web"))]
        if opts.web_addr.is_some() {
            log::warn!("当前构建未启用 `web` feature，已忽略 --web-addr");
        }

        log::info!(
            "当前平台尚未接入原生窗口事件循环；可使用 `ewe web` 或 `--web-addr 127.0.0.1:8080` 打开 Web 界面。"
        );
        Ok(())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
async fn wait_desktop_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(target_os = "macos")]
fn run_macos_window(
    ctx: PlatformContext,
    mods: Arc<DesktopModRegistry>,
    signer: Arc<LocalSigner>,
    tokio_handle: tokio::runtime::Handle,
    obs: Option<(
        Arc<std::sync::Mutex<ewe_shell::devtools::Observations>>,
        String,
    )>,
    devtools: Option<Arc<ewe_devtools::SharedDevTools>>,
) -> Result<()> {
    use nsh_engine::HostChannel;
    use nsh_platform_macos::{
        AppOptions, AppSource, Appearance, Components, Limits, run_app, set_ui_sets,
    };
    use serde_json::json;
    use slot_macos::{ActiveModChannels, MacSlotRuntime, register_mod_slot_macos};
    use std::collections::HashMap;
    use std::rc::Rc;
    use std::sync::Mutex;

    // 让每个子 Mod 的 QuickJS 引擎都具备完整 `nsh/base` 组件集
    set_ui_sets(vec![nsh_base::registry()]);

    let trust_store = signer.open_trust_store(&ctx.state_dir.join("trust"))?;
    let active_channels: ActiveModChannels = Arc::new(Mutex::new(HashMap::new()));
    let host_channel = HostChannel::default();

    // 后台状态广播任务：将 PlatformContext::state_tx 同步到宿主布局 Root 与全部活跃子 Mod
    {
        let mut rx = ctx.state_tx.subscribe();
        let sync_ctx = ctx.clone();
        let sync_channels = Arc::clone(&active_channels);
        let sync_host = host_channel.clone();
        tokio_handle.spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let _ = sync_host.send(renderer::HOST_REFRESH_EVENT, json!(null));
                        let channels: Vec<(
                            ewe_core::copy_store::CopyId,
                            HostChannel,
                            Arc<Vec<String>>,
                        )> = sync_channels.lock().unwrap().values().cloned().collect();
                        for (copy_id, ch, allowed) in channels {
                            bridge::push_full_state_for_mod(&ch, &sync_ctx, Some(&allowed));
                            let mut snaps = sync_ctx.snapshots.lock().unwrap();
                            let _ = bridge::push_dirty_topics(&ch, copy_id, &mut snaps);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    let slot_runtime = Rc::new(MacSlotRuntime::new(
        ctx.clone(),
        Arc::clone(&mods),
        trust_store,
        tokio_handle.clone(),
        active_channels,
        obs,
    ));

    let host_components = Components::default();
    register_mod_slot_macos(&host_components, Rc::clone(&slot_runtime));

    let (title, is_dark) = {
        let guard = ctx.shell.lock().unwrap();
        let layout_title = guard.active_layout().title.trim().to_string();
        let title = if layout_title.is_empty() {
            "ewe".to_string()
        } else {
            layout_title
        };
        let is_dark = guard.resolve_theme().is_dark;
        (title, is_dark)
    };

    let root = renderer::build_host_root(ctx.clone(), mods, tokio_handle, devtools);
    let options = AppOptions {
        app_id: "dev.ewe.desktop".to_string(),
        title,
        size: (1280, 820),
        components: host_components,
        appearance: if is_dark {
            Appearance::Dark
        } else {
            Appearance::Light
        },
        limits: Limits::standalone(),
        data_dir: Some(ctx.data_dir.clone()),
        host: host_channel,
        ..AppOptions::default()
    };

    log::info!("正在启动 macOS 原生窗口（AppKit + NSH 0.10.1）...");
    let _exit = run_app(AppSource::Rust(root), options);
    slot_runtime.stop_all();
    log::info!("macOS 原生窗口已关闭");
    Ok(())
}

#[cfg(target_os = "windows")]
fn run_windows_window(
    ctx: PlatformContext,
    mods: Arc<DesktopModRegistry>,
    signer: Arc<LocalSigner>,
    tokio_handle: tokio::runtime::Handle,
    obs: Option<(
        Arc<std::sync::Mutex<ewe_shell::devtools::Observations>>,
        String,
    )>,
    devtools: Option<Arc<ewe_devtools::SharedDevTools>>,
) -> Result<()> {
    use nsh_engine::HostChannel;
    use nsh_platform_windows::{
        AppOptions, AppSource, Appearance, Components, Limits, run_app, set_ui_sets,
    };
    use serde_json::json;
    use slot_windows::{ActiveModChannels, WinSlotRuntime, register_mod_slot_windows};
    use std::collections::HashMap;
    use std::rc::Rc;
    use std::sync::Mutex;

    set_ui_sets(vec![nsh_base::registry()]);

    let trust_store = signer.open_trust_store(&ctx.state_dir.join("trust"))?;
    let active_channels: ActiveModChannels = Arc::new(Mutex::new(HashMap::new()));
    let host_channel = HostChannel::default();

    {
        let mut rx = ctx.state_tx.subscribe();
        let sync_ctx = ctx.clone();
        let sync_channels = Arc::clone(&active_channels);
        let sync_host = host_channel.clone();
        tokio_handle.spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let _ = sync_host.send(renderer::HOST_REFRESH_EVENT, json!(null));
                        let channels: Vec<(
                            ewe_core::copy_store::CopyId,
                            HostChannel,
                            Arc<Vec<String>>,
                        )> = sync_channels.lock().unwrap().values().cloned().collect();
                        for (copy_id, ch, allowed) in channels {
                            bridge::push_full_state_for_mod(&ch, &sync_ctx, Some(&allowed));
                            let mut snaps = sync_ctx.snapshots.lock().unwrap();
                            let _ = bridge::push_dirty_topics(&ch, copy_id, &mut snaps);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    let slot_runtime = Rc::new(WinSlotRuntime::new(
        ctx.clone(),
        Arc::clone(&mods),
        trust_store,
        tokio_handle.clone(),
        active_channels,
        obs,
    ));

    let host_components = Components::default();
    register_mod_slot_windows(&host_components, Rc::clone(&slot_runtime));

    let (title, is_dark) = {
        let guard = ctx.shell.lock().unwrap();
        let layout_title = guard.active_layout().title.trim().to_string();
        let title = if layout_title.is_empty() {
            "ewe".to_string()
        } else {
            layout_title
        };
        let is_dark = guard.resolve_theme().is_dark;
        (title, is_dark)
    };

    let root = renderer::build_host_root(ctx.clone(), mods, tokio_handle, devtools);
    let options = AppOptions {
        app_id: "dev.ewe.desktop".to_string(),
        title,
        size: (1280, 820),
        components: host_components,
        appearance: if is_dark {
            Appearance::Dark
        } else {
            Appearance::Light
        },
        limits: Limits::standalone(),
        data_dir: Some(ctx.data_dir.clone()),
        host: host_channel,
        ..AppOptions::default()
    };

    log::info!("正在启动 Windows 原生窗口（Win32 + Direct2D + NSH 0.10.1）...");
    let _exit = run_app(AppSource::Rust(root), options);
    slot_runtime.stop_all();
    log::info!("Windows 原生窗口已关闭");
    Ok(())
}
