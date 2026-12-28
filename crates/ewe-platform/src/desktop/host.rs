//! Default desktop workbench host: one signed extension set, one QuickJS VM, one HostChannel,
//! and on-demand `ewe _trusted-ui` subprocess for approvals and D1 isolated review windows.
use crate::{
    context::PlatformContext,
    desktop::{
        DesktopOptions,
        trusted_ui::{
            ReviewWindowSpec, TrustedUiEvent, TrustedUiSupervisor, capture_trusted_approvals,
        },
    },
    workbench::{
        METHODS, WatchUpdate, WorkbenchView, app_source_dir, extension_id, key_from_extension_id,
        make_slot_report_hook, resolve_authorized_extensions, resolve_single_extension,
        sync_panel_catalog_for_ctx, watch_ctx,
    },
};
use anyhow::{Result, ensure};
use ewe_core::{copy_store::write_atomic, host::host_events::WINDOW_CHROME_CHANGED};
use ewe_shell::{
    gateway::{DevToolsPanelProvider, WebEventCursor},
    mods::{
        builder::extension::{APP_ID, ExtensionBuilder, SignedExtension, Target},
        catalog::{BoxFuture, ModBuildHook},
        extensions::{AuthorizedExtension, ExtensionSnapshot, ExtensionSource},
        instances::{InstancePlatform, InstanceRouter},
        signer::LocalSigner,
    },
};
use nsh_engine::{Bundle, HostChannel, updates};
#[cfg(target_os = "macos")]
use nsh_platform_macos as platform;
#[cfg(target_os = "windows")]
use nsh_platform_windows as platform;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    runtime::Runtime,
    sync::{mpsc, watch as latest},
};

#[cfg(test)]
mod tests;

fn desktop_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "desktop"
    }
}

/// Legacy signature preserved for callers without `DesktopOptions`.
pub fn run(ctx: PlatformContext, devtools: bool, rt: Runtime) -> Result<()> {
    run_with_options(
        ctx,
        DesktopOptions {
            web_addr: None,
            web_dir: None,
            web_token: None,
            devtools,
            on_ready: None,
        },
        rt,
    )
}

pub fn run_with_options(
    ctx: PlatformContext,
    opts: DesktopOptions,
    rt: Runtime,
) -> Result<()> {
    let _enter = rt.enter();

    if opts.devtools
        && let Some(addr) = opts.web_addr
    {
        ensure!(
            addr.ip().is_loopback(),
            "开启 DevTools 时 --web-addr 仅支持 loopback 地址"
        );
    }

    let shared_devtools = if opts.devtools {
        Some(ewe_devtools::start_shared(
            ctx.dev_context(),
            desktop_platform(),
            opts.web_dir.clone(),
        )?)
    } else {
        None
    };

    #[cfg(feature = "web")]
    let bound_web = if let Some(addr) = opts.web_addr {
        Some(rt.block_on(crate::web::host::bind_with_shared_devtools(
            addr,
            ctx.clone(),
            opts.web_dir.clone(),
            opts.web_token.clone(),
            shared_devtools.clone(),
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

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let profile = {
        platform::set_ui_sets(vec![nsh_base::registry()]);
        platform::host_profile()
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let profile = nsh_engine::host_profile(&[nsh_base::registry()]);

    sync_panel_catalog_for_ctx(&ctx);
    let (_watcher, changes) = watch_ctx(&ctx)?;
    let (bundle, host, install, view_id) = rt.block_on(prepare_with_devtools(
        ctx.clone(),
        &profile,
        changes,
        shared_devtools.clone(),
    ))?;

    if let Some(cb) = opts.on_ready {
        cb();
    }

    // 按需拉起独立受信任审批与 D1 审阅弹窗子进程（ewe _trusted-ui）：绝不进入业务 QuickJS VM。
    let trusted_task = if let Some(shared) = shared_devtools.clone() {
        let ctx_t = ctx.clone();
        Some(rt.spawn(async move {
            let Ok(exe) = std::env::current_exe() else {
                return;
            };
            let mut supervisor = TrustedUiSupervisor::new(exe, Vec::new());
            loop {
                let snap = capture_trusted_approvals(&ctx_t, Some(&shared));
                let review = shared.desktop_review_window().map(|r| ReviewWindowSpec {
                    preview_id: r.preview_id,
                    title: r.title,
                    url: r.url,
                });
                if let Err(err) = supervisor.sync(snap, review) {
                    log::warn!("[trusted-ui] 同步受信任审批子进程失败: {err}");
                }
                while let Some(ev) = supervisor.try_recv_validated() {
                    match ev {
                        TrustedUiEvent::Ready { .. } => {}
                        TrustedUiEvent::PairDecision { code, allow } => {
                            shared.decide_pair_from_host(&code, allow);
                        }
                        TrustedUiEvent::ActivationDecision { code, allow, .. } => {
                            if allow {
                                if let Err(err) = shared.confirm_activation_from_host(&code).await {
                                    log::warn!("[trusted-ui] 确认启用失败: {err}");
                                }
                            } else {
                                shared.reject_activation_from_host(&code);
                            }
                        }
                        TrustedUiEvent::ProjectTrustDecision {
                            root,
                            digest,
                            allow,
                        } => {
                            if allow
                                && let Err(err) = ctx_t.trust.lock().unwrap().approve(
                                    &root,
                                    &digest,
                                    vec!["bots".into(), "extensions".into()],
                                )
                            {
                                log::warn!("[trusted-ui] 信任项目失败: {err}");
                            }
                            ctx_t.notify_state_changed();
                        }
                        TrustedUiEvent::RevokeAgentSession { session_id } => {
                            shared.revoke_agent_session_from_host(&session_id);
                        }
                        TrustedUiEvent::ReviewWindowClosed { .. } => {
                            shared.close_desktop_review_window();
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }))
    } else {
        None
    };

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        #[cfg(feature = "web")]
        let _web_watcher = if let Some((listener, _addr, app, web_watcher)) = bound_web {
            rt.spawn(async move {
                if let Err(err) = axum::serve(listener, app).await {
                    log::error!("内置单树 Web 服务异常退出: {err}");
                }
            });
            Some(web_watcher)
        } else {
            None
        };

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

        let options = platform::AppOptions {
            app_id: APP_ID.into(),
            title,
            size: (1280, 820),
            appearance: if is_dark {
                platform::Appearance::Dark
            } else {
                platform::Appearance::Light
            },
            host,
            data_dir: Some(install.support_dir().join(APP_ID)),
            limits: platform::Limits::standalone(),
            ..Default::default()
        };
        let exit = platform::run_app(platform::AppSource::Bundle(bundle), options);
        if let Some(task) = trusted_task {
            task.abort();
        }
        if let Some(shared) = &shared_devtools {
            shared.obs.lock().unwrap().disconnect(&view_id);
        }
        ensure!(
            exit == std::process::ExitCode::SUCCESS,
            "单树桌面宿主异常退出"
        );
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        #[cfg(feature = "web")]
        if let Some((listener, _addr, app, _web_watcher)) = bound_web {
            drop(_enter);
            let keep_devtools = shared_devtools.clone();
            let res = rt.block_on(async move {
                let _keep_devtools = keep_devtools;
                let _keep_install = install;
                let _keep_host = host;
                let _keep_bundle = bundle;
                tokio::select! {
                    res = axum::serve(listener, app) => res.map_err(anyhow::Error::from),
                    _ = super::wait_desktop_shutdown_signal() => Ok(()),
                }
            });
            if let Some(task) = trusted_task {
                task.abort();
            }
            if let Some(shared) = &shared_devtools {
                shared.obs.lock().unwrap().disconnect(&view_id);
            }
            return res;
        }

        if let Some(shared) = shared_devtools {
            log::info!(
                "单树桌面 DevTools 已就绪（按需预览子进程模式，当前未启动 Web 服务；按 Ctrl+C 退出）"
            );
            drop(_enter);
            rt.block_on(async move {
                let _keep_install = install;
                let _keep_host = host;
                let _keep_bundle = bundle;
                super::wait_desktop_shutdown_signal().await;
            });
            if let Some(task) = trusted_task {
                task.abort();
            }
            shared.obs.lock().unwrap().disconnect(&view_id);
            return Ok(());
        }

        if let Some(task) = trusted_task {
            task.abort();
        }
        drop((bundle, host, install, view_id));
        log::info!(
            "当前平台尚未接入原生窗口事件循环；可使用 `ewe web` 或 `--web-addr 127.0.0.1:8080` 打开单树 Web 界面。"
        );
    }
    Ok(())
}

/// Manages either a temporary install root (`--dev-defaults`, cleaned on Drop)
/// or the persistent `EwePaths.data_dir` support root (user mode, §3.6.2).
struct InstallRoot {
    support: PathBuf,
    cleanup_on_drop: bool,
}

impl InstallRoot {
    fn temporary(path: PathBuf) -> Self {
        Self {
            support: path,
            cleanup_on_drop: true,
        }
    }

    fn persistent(path: PathBuf) -> Self {
        Self {
            support: path,
            cleanup_on_drop: false,
        }
    }

    fn support_dir(&self) -> &PathBuf {
        &self.support
    }
}

impl Drop for InstallRoot {
    fn drop(&mut self) {
        if self.cleanup_on_drop
            && let Err(err) = fs::remove_dir_all(&self.support)
        {
            log::warn!("[desktop-host] 清理临时安装目录失败: {err}");
        }
    }
}

#[derive(Clone)]
struct Catalog {
    ctx: PlatformContext,
    updates: PathBuf,
    signer: Arc<LocalSigner>,
}

impl Catalog {
    async fn stage_authorized(&self, source: &AuthorizedExtension) -> Result<Option<u64>> {
        let signed = ExtensionBuilder::default()
            .build_extension(source, &self.updates, &self.signer)
            .await?;
        let SignedExtension::Candidate { build, bytes } = signed else {
            return Ok(None);
        };
        let next = self
            .updates
            .join(updates::EXTENSIONS)
            .join(&source.manifest().id)
            .join(updates::NEXT);
        write_atomic(&next, &bytes)?;
        Ok(Some(build))
    }

    async fn stage_key(&self, key: &str) -> Result<Option<(String, Option<u64>)>> {
        let Some(source) = resolve_single_extension(&self.ctx, key)? else {
            return Ok(None);
        };
        let ext_id = source.manifest().id.clone();
        let build = self.stage_authorized(&source).await?;
        ensure!(
            resolve_single_extension(&self.ctx, key)?
                .is_some_and(|fresh| fresh.approval() == source.approval()),
            "编译期间源码已变化"
        );
        Ok(Some((ext_id, build)))
    }

    async fn reload(
        self,
        host: HostChannel,
        mut changes: mpsc::Receiver<WatchUpdate>,
        mut applied: latest::Receiver<Option<u64>>,
    ) {
        let mut rev = 0u64;
        while let Some(item) = changes.recv().await {
            let mut items = BTreeSet::from([item]);
            while let Ok(more) = changes.try_recv() {
                items.insert(more);
            }
            for item in items {
                match item {
                    WatchUpdate::App => {
                        log::info!("[desktop-host] defaults/app 已修改，请重启桌面宿主");
                    }
                    WatchUpdate::Config(path) => {
                        let reloaded = self.ctx.shell.lock().unwrap().reload_config_path(&path);
                        if reloaded {
                            self.ctx.notify_state_changed();
                        }
                    }
                    WatchUpdate::Extension(key) => {
                        // Includes cold activation (rev 0). Never overwrite a pending next.nshpkg.
                        if applied.wait_for(|ack| *ack == Some(rev)).await.is_err() {
                            return;
                        }
                        match self.stage_key(&key).await {
                            Ok(Some((ext_id, Some(_)))) => {
                                sync_panel_catalog_for_ctx(&self.ctx);
                                rev += 1;
                                let _ = host.send(
                                    "v1.extension.hot_install",
                                    json!({"key": key, "id": ext_id, "rev": rev}),
                                );
                            }
                            Ok(Some((_, None))) => continue,
                            Ok(None) => {
                                sync_panel_catalog_for_ctx(&self.ctx);
                                rev += 1;
                                let _ = host.send(
                                    "v1.extension.hot_uninstall",
                                    json!({"key": key, "id": extension_id(&key), "rev": rev}),
                                );
                            }
                            Err(error) => {
                                report(&host, &key, &error);
                            }
                        }
                    }
                }
            }
        }
    }
}

struct DesktopExtensionHook {
    catalog: Catalog,
    host: HostChannel,
    obs: Option<Arc<Mutex<ewe_shell::devtools::Observations>>>,
    next_rev: std::sync::atomic::AtomicU64,
}

impl ModBuildHook for DesktopExtensionHook {
    fn compile_and_verify(
        &self,
        mod_key: &str,
        _expected_caps: &Value,
    ) -> BoxFuture<'_, Result<Option<String>>> {
        let key = mod_key.to_owned();
        let catalog = self.catalog.clone();
        let host = self.host.clone();
        let obs = self.obs.clone();
        let rev = self
            .next_rev
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            let ext_dir = catalog.ctx.user_extensions_dir.join(&key);
            let snapshot = ExtensionSnapshot::read(&ext_dir, ExtensionSource::User)?;
            let approval = snapshot.approval();
            let digest = snapshot.digest().to_owned();
            let version = snapshot.manifest().version.clone();
            catalog
                .ctx
                .extension_approvals
                .lock()
                .unwrap()
                .approve(approval)?;
            let Some((ext_id, _build)) = catalog.stage_key(&key).await? else {
                anyhow::bail!("无法解析已批准扩展: {key}");
            };
            sync_panel_catalog_for_ctx(&catalog.ctx);
            let obs_rev = obs.map(|obs| {
                let mut guard = obs.lock().unwrap();
                let r = guard.source(&key, &digest);
                guard.built(&key, &r, &version);
                r
            });
            let _ = host.send(
                "v1.extension.hot_install",
                json!({"key": key, "id": ext_id, "rev": rev}),
            );
            Ok(obs_rev)
        })
    }

    fn invalidate(&self, mod_key: &str) {
        let ext_dir = self.catalog.ctx.user_extensions_dir.join(mod_key);
        let _ = self
            .catalog
            .ctx
            .extension_approvals
            .lock()
            .unwrap()
            .revoke_directory(&ext_dir);
        let rev = self
            .next_rev
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = self.host.send(
            "v1.extension.hot_uninstall",
            json!({"key": mod_key, "id": extension_id(mod_key), "rev": rev}),
        );
    }
}

fn report(host: &HostChannel, key: &str, error: &anyhow::Error) {
    log::warn!("[desktop-host] {key}: {error:#}");
    let _ = host.send(
        "v1.extension.error",
        json!({"key":key,"error":format!("{error:#}")}),
    );
}

/// Removes or isolates residual on-disk packages under `updates/extensions/<ext_id>` whose ID is
/// no longer in the currently authorized extension set (§3.6.2 cold-start reconciliation).
fn reconcile_on_disk_packages(updates: &std::path::Path, allowed_ids: &BTreeSet<String>) {
    let ext_root = updates.join(updates::EXTENSIONS);
    let Ok(rd) = fs::read_dir(&ext_root) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !allowed_ids.contains(name) {
            log::info!("[desktop-host] 清理未核准或已移除的残留扩展包目录: {name}");
            let _ = fs::remove_dir_all(&path);
        }
    }
}

#[cfg(test)]
async fn prepare(
    ctx: PlatformContext,
    _root: PathBuf,
    profile: &nsh_package::HostProfile,
    changes: mpsc::Receiver<WatchUpdate>,
) -> Result<(Bundle, HostChannel, Arc<InstallRoot>)> {
    let (bundle, host, install, _view_id) =
        prepare_with_devtools(ctx, profile, changes, None).await?;
    Ok((bundle, host, install))
}

async fn prepare_with_devtools(
    ctx: PlatformContext,
    profile: &nsh_package::HostProfile,
    changes: mpsc::Receiver<WatchUpdate>,
    shared_devtools: Option<Arc<ewe_devtools::SharedDevTools>>,
) -> Result<(Bundle, HostChannel, Arc<InstallRoot>, String)> {
    sync_panel_catalog_for_ctx(&ctx);
    let router = Arc::new(Mutex::new(InstanceRouter::new(
        &ctx.paths,
        InstancePlatform::Desktop,
        ctx.command_router.clone(),
        ctx.snapshots.clone(),
    )));
    let panel_provider: Option<DevToolsPanelProvider> = shared_devtools.as_ref().map(|shared| {
        let shared = Arc::clone(shared);
        Arc::new(move || shared.panel_snapshot()) as DevToolsPanelProvider
    });
    let slot_hook = shared_devtools
        .as_ref()
        .map(|shared| make_slot_report_hook(Arc::clone(&shared.obs)));
    let view = Arc::new(WorkbenchView::open_with_hooks(
        &ctx,
        router,
        panel_provider,
        slot_hook,
    )?);
    let view_id = view.id().to_owned();
    if let Some(shared) = &shared_devtools {
        shared
            .obs
            .lock()
            .unwrap()
            .connect_with_platform(&view_id, desktop_platform());
    }

    let app = app_source_dir(&ctx);
    ensure!(
        app.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false),
        "无效的主应用目录: {}",
        app.display()
    );
    let module = ExtensionBuilder::default()
        .app(&app, Target::Desktop)
        .await?;

    let (install, signer) = if ctx.dev_defaults {
        let path = ctx
            .data_dir
            .join(format!("desktop-host-{}", ulid::Ulid::new()));
        fs::create_dir_all(&path)?;
        let signer = Arc::new(LocalSigner::load_or_init(&path.join("keys"))?);
        (Arc::new(InstallRoot::temporary(path)), signer)
    } else {
        fs::create_dir_all(&ctx.data_dir)?;
        let signer = Arc::new(LocalSigner::load_or_init(&ctx.paths.signer_keys_dir())?);
        (
            Arc::new(InstallRoot::persistent(ctx.data_dir.clone())),
            signer,
        )
    };

    let updates_root = updates::updates_dir(install.support_dir(), APP_ID);
    let catalog = Catalog {
        ctx: ctx.clone(),
        updates: updates_root.clone(),
        signer: Arc::clone(&signer),
    };

    let mut bundle = Bundle::source(module.code.clone())
        .with_app_id(Some(APP_ID))
        .with_main_window(Some(
            r#"{"title":"ewe","titleBar":{"style":"hidden","height":40,"controls":"system"}}"#,
        ))
        .with_application(Some(r#"{"quitMode":"lastWindowClosed"}"#))
        .with_capabilities_json(Some(
            r#"{"host":true,"picker":true,"application":true,"webview":["localhost","127.0.0.1","[::1]"],"windows":{"kinds":["normal","panel","popup"],"levels":["normal","floating"],"max":4}}"#,
        ))
        .map_err(anyhow::Error::msg)?;
    ensure!(
        bundle.main_window.is_some() && bundle.application.is_some(),
        "无效的主窗口配置"
    );
    bundle.source_map = module.source_map.clone().map(Into::into);
    bundle.updater_config = Some(
        serde_json::to_vec(&json!({
            "id":APP_ID, "version":env!("CARGO_PKG_VERSION"),
            "extensions":{"api":"1.0","roots":[signer.root_pub.to_base64()]}
        }))?
        .into(),
    );

    let host = HostChannel::new();
    let authorized = resolve_authorized_extensions(&ctx)?;
    let allowed_ids: BTreeSet<String> = authorized
        .values()
        .map(|ext| ext.manifest().id.clone())
        .collect();
    reconcile_on_disk_packages(&updates_root, &allowed_ids);

    let mut expected_builds: BTreeMap<String, Option<u64>> = BTreeMap::new();
    for (key, ext) in &authorized {
        match catalog.stage_authorized(ext).await {
            Ok(Some(build)) => {
                expected_builds.insert(ext.manifest().id.clone(), Some(build));
            }
            Ok(None) => {
                expected_builds.insert(ext.manifest().id.clone(), None);
            }
            Err(error) => report(&host, key, &error),
        }
    }

    updates::extensions_to_run(&mut bundle, None, Some(install.support_dir()), profile);
    for ext in &bundle.extensions {
        let Some(expected) = expected_builds.remove(&ext.id) else {
            anyhow::bail!("未核准的扩展: {}", ext.id);
        };
        if let Some(staged_build) = expected {
            ensure!(staged_build == ext.build, "扩展构建号不匹配: {}", ext.id);
        }
    }
    for id in expected_builds.keys() {
        let key = key_from_extension_id(id).unwrap_or_else(|| id.clone());
        report(&host, &key, &anyhow::anyhow!("NSH 未载入签包 {id}"));
    }

    if let Some(shared) = &shared_devtools {
        let hook: Arc<dyn ModBuildHook> = Arc::new(DesktopExtensionHook {
            catalog: catalog.clone(),
            host: host.clone(),
            obs: Some(Arc::clone(&shared.obs)),
            next_rev: std::sync::atomic::AtomicU64::new(100_000),
        });
        shared.attach_desktop(hook);
    }

    wire(ctx, view, &host);
    let (tx, applied) = latest::channel(None);
    host.handle("v1.extension.applied", move |call| {
        tx.send_replace(call.data()["rev"].as_u64());
    });
    let guard = install.clone();
    let channel = host.clone();
    tokio::spawn(async move {
        let _guard = guard;
        catalog.reload(channel, changes, applied).await;
    });
    Ok((bundle, host, install, view_id))
}

#[derive(Clone, Copy, Default, serde::Deserialize)]
struct Viewport {
    width: f32,
    left: f32,
    right: f32,
}

fn wire(ctx: PlatformContext, view: Arc<WorkbenchView>, host: &HostChannel) {
    host.set_params(view.params());
    let runtime = tokio::runtime::Handle::current();
    for &method in METHODS {
        let runtime = runtime.clone();
        let view = view.clone();
        host.handle(method, move |mut call| {
            let view = view.clone();
            runtime.spawn(async move {
                let result = view.call(method, call.take_data()).await;
                call.reply(result.map_err(|error| error.to_string()));
            });
        });
    }
    let (tx, mut viewport) = latest::channel(Viewport::default());
    host.handle("v1.desktop.viewport", move |mut call| {
        if let Ok(v) = serde_json::from_value::<Viewport>(call.take_data())
            && (1.0..=65536.0).contains(&v.width)
            && v.left >= 0.
            && v.right >= 0.
            && v.left + v.right <= v.width
        {
            tx.send_replace(v);
        }
    });
    let host = host.clone();
    let mut state = ctx.state_tx.subscribe();
    tokio::spawn(async move {
        let mut cursor = WebEventCursor::default();
        loop {
            let resized = tokio::select! {
                _ = state.recv() => false,
                _ = viewport.changed() => true,
            };
            while state.try_recv().is_ok() {}
            let v = *viewport.borrow();
            let width = (v.width > 0.).then_some(v.width);
            let mut chrome = resized;
            for (name, payload) in view.events(&mut cursor, width) {
                if name == WINDOW_CHROME_CHANGED {
                    chrome = true;
                } else {
                    let _ = host.send(name, payload);
                }
            }
            if chrome {
                let model = ctx.shell.lock().unwrap().chrome_view_model_for_viewport(
                    width,
                    Some(v.left),
                    Some(v.right),
                );
                let _ = host.send(WINDOW_CHROME_CHANGED, json!(model));
            }
            tokio::time::sleep(Duration::from_millis(16)).await;
        }
    });
}
